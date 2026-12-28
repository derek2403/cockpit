//! The branches of a repository: which there are, going to another one, and getting what the
//! remote has. What is not committed stays as it is, or git refuses.

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
};
use protocol::{Branch, BranchRequest, Branches, Changes, DashboardEvent};
use sha2::{Digest, Sha256};
use tokio::process::Command;

use super::{
    COMMIT_LIMIT, PUSH_LIMIT, READERS, body, changes, finish,
    git::{failure, run},
    git_in, no_repository, push_state,
    snapshot::{Place, Repo},
    stale, upstream,
};
use crate::{
    routes::{ApiFailure, Reply, bad_request},
    state::Shared,
};

const MAX_BRANCHES: &str = "--count=500";
const PLACES: [&str; 2] = ["refs/heads", "refs/remotes"];

/// Of where all branches are.
pub async fn digest(repo: &Repo) -> Result<String, ApiFailure> {
    let args = ["for-each-ref", "--format=%(objectname) %(refname)"];
    let out = repo.git.read(None, args.iter().chain(&PLACES), Vec::new());
    let digest = Sha256::digest(out.await?);
    Ok(digest[..8].iter().map(|b| format!("{b:02x}")).collect())
}

/// `GET /api/folders/{name}/changes/branches`
pub async fn list(State(state): State<Shared>, Path(name): Path<String>) -> Reply<Branches> {
    let git = git_in(&state, name).await?;
    let _slot = READERS.acquire().await.map_err(|_| no_repository())?;
    let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
    let args = [
        "for-each-ref",
        "--sort=-committerdate",
        MAX_BRANCHES,
        "--format=%(refname)%00%(HEAD)%00%(symref)%00%(worktreepath)%00%(committerdate:unix)\
         %00%(contents:subject)",
    ];
    let args = args.iter().chain(&PLACES);
    let out = repo.git.read(None, args, Vec::new()).await?;
    let out = String::from_utf8_lossy(&out);
    Ok(Json(Branches {
        list: out.lines().filter_map(branch).collect(),
    }))
}

fn branch(line: &str) -> Option<Branch> {
    let mut parts = line.splitn(6, '\0');
    let (name, head, symref) = (parts.next()?, parts.next()?, parts.next()?);
    let (worktree, time, subject) = (parts.next()?, parts.next()?, parts.next()?);
    // Such as `origin/HEAD`, another name for one of the others.
    if !symref.is_empty() {
        return None;
    }
    let (remote, name) = match name.strip_prefix("refs/heads/") {
        Some(name) => (None, name),
        None => {
            let (remote, name) = name.strip_prefix("refs/remotes/")?.split_once('/')?;
            (Some(remote.to_owned()), name)
        }
    };
    Some(Branch {
        name: name.to_owned(),
        elsewhere: remote.is_none() && head != "*" && !worktree.is_empty(),
        remote,
        time_ms: time.parse::<u64>().unwrap_or(0) * 1000,
        subject: subject.to_owned(),
    })
}

#[derive(Clone, Copy)]
enum Act {
    Switch,
    Create,
    Fetch,
    Pull,
}

type Wanted = Result<Json<BranchRequest>, JsonRejection>;

pub async fn switch(state: State<Shared>, name: Path<String>, wanted: Wanted) -> Reply<Changes> {
    act(state, name, wanted, Act::Switch).await
}

pub async fn create(state: State<Shared>, name: Path<String>, wanted: Wanted) -> Reply<Changes> {
    act(state, name, wanted, Act::Create).await
}

pub async fn fetch(state: State<Shared>, name: Path<String>, wanted: Wanted) -> Reply<Changes> {
    act(state, name, wanted, Act::Fetch).await
}

pub async fn pull(state: State<Shared>, name: Path<String>, wanted: Wanted) -> Reply<Changes> {
    act(state, name, wanted, Act::Pull).await
}

async fn act(
    State(state): State<Shared>,
    Path(name): Path<String>,
    wanted: Wanted,
    act: Act,
) -> Reply<Changes> {
    let wanted = body(wanted)?;
    let git = git_in(&state, name).await?;
    let shared = Shared::clone(&state);
    let work = async move {
        let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
        let place = repo.place().await?;
        // Claude may well have committed since, which does no harm here.
        if place.branch != wanted.branch {
            return Err(stale());
        }
        if !matches!(act, Act::Fetch)
            && let Some(what) = repo.unfinished()
        {
            return Err(bad_request(&format!("{what} is in progress")));
        }
        match act {
            Act::Switch => go(&repo, &wanted).await?,
            Act::Create => start(&repo, &wanted.name).await?,
            Act::Fetch => get(&repo, wanted.branch.as_deref()).await?,
            Act::Pull => catch_up(&repo, &place).await?,
        }
        // The folders are listed with their branch.
        shared.notify(DashboardEvent::FoldersChanged);
        changes(&repo).await
    };
    finish(&state, work).await.map(Json)
}

pub(crate) async fn must(command: Command) -> Result<(), ApiFailure> {
    let ran = run(command, Vec::new(), COMMIT_LIMIT, 0).await?;
    if !ran.is_ok() {
        return Err(failure(ran.words()));
    }
    Ok(())
}

/// Whether there is a reference with this full name.
async fn exists(repo: &Repo, name: &str) -> Result<bool, ApiFailure> {
    let args = ["show-ref", "--verify", "--", name];
    Ok(repo.git.line(&args).await?.is_some())
}

/// So that it can be neither an option nor another way to name something, such as `@{-1}`.
pub(super) async fn check(repo: &Repo, name: &str) -> Result<(), ApiFailure> {
    let args = ["check-ref-format", "--branch", name];
    let known = repo.git.line(&args).await?;
    if name.is_empty() || name.starts_with('-') || known.as_deref() != Some(name) {
        return Err(bad_request("A branch cannot have this name"));
    }
    Ok(())
}

async fn go(repo: &Repo, wanted: &BranchRequest) -> Result<(), ApiFailure> {
    let name = wanted.name.as_str();
    check(repo, name).await?;
    let is_here = exists(repo, &format!("refs/heads/{name}")).await?;
    let mut command = repo.git.plain();
    match &wanted.remote {
        None if !is_here => return Err(failure("This branch is not here any more")),
        None => command.args(["switch", "--no-guess", name]),
        Some(_) if is_here => {
            return Err(bad_request("There already is a branch with this name here"));
        }
        Some(remote) => {
            let there = format!("refs/remotes/{remote}/{name}");
            if !exists(repo, &there).await? {
                return Err(failure("This branch is not there any more"));
            }
            command.args(["switch", "-c", name, "--track", &there])
        }
    };
    must(command).await
}

async fn start(repo: &Repo, name: &str) -> Result<(), ApiFailure> {
    check(repo, name).await?;
    let mut command = repo.git.plain();
    command.args(["switch", "--no-track", "-c", name]);
    must(command).await
}

/// From the remote of the branch, or else from `origin`.
async fn get(repo: &Repo, branch: Option<&str>) -> Result<(), ApiFailure> {
    let upstream = match branch {
        Some(branch) => upstream(repo, branch).await?,
        None => None,
    };
    let remote = upstream.map_or_else(|| "origin".into(), |upstream| upstream.target.remote);
    if remote == "." {
        return Ok(());
    }
    let mut command = repo.git.remote().await?;
    command.args(["fetch", "--", &remote]);
    let ran = run(command, Vec::new(), PUSH_LIMIT, 0).await?;
    if !ran.is_ok() {
        return Err(failure(ran.words()));
    }
    Ok(())
}

/// Fetches, and moves the branch on to where its upstream is. It never merges or rebases.
async fn catch_up(repo: &Repo, place: &Place) -> Result<(), ApiFailure> {
    let (Some(branch), Some(head)) = (&place.branch, &place.head) else {
        return Err(bad_request("There is no branch to pull into"));
    };
    if upstream(repo, branch).await?.is_none() {
        return Err(bad_request("This branch has no upstream yet"));
    }
    get(repo, Some(branch)).await?;
    let push = push_state(repo, Some(branch), Some(head)).await?;
    let Some(upstream) = upstream(repo, branch).await? else {
        return Err(stale());
    };
    let short = upstream.short;
    let Some(there) = upstream.known else {
        return Err(failure(format!("{short} is not there any more")));
    };
    match (push.ahead, push.behind) {
        (_, 0) => return Ok(()),
        (0, _) => {}
        _ => {
            return Err(failure(format!(
                "Both this branch and {short} have new commits. Choose Merge to bring them \
                 together, or ask Claude to merge them."
            )));
        }
    }
    let mut command = repo.git.plain();
    command.args(["merge", "--ff-only", "--no-autostash", &there]);
    must(command).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branches() {
        let of = |line: &str| branch(&line.replace('|', "\0"));
        let here = of("refs/heads/fix/a|*||/w|12|Say | this").unwrap();
        assert_eq!((here.name.as_str(), &here.remote), ("fix/a", &None));
        assert_eq!((here.time_ms, here.elsewhere), (12_000, false));
        assert_eq!(here.subject, "Say \0 this");
        assert!(of("refs/heads/b| ||/other|1|x").unwrap().elsewhere);
        let there = of("refs/remotes/origin/fix/a| |||1|x").unwrap();
        assert_eq!(there.remote.as_deref(), Some("origin"));
        assert_eq!(there.name, "fix/a");
        assert_eq!(
            of("refs/remotes/origin/HEAD| |refs/remotes/origin/main||1|x"),
            None
        );
    }
}
