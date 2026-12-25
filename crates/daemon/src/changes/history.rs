//! The commits of all branches, and what each has changed. All of it only reads.

use std::ffi::OsStr;

use axum::{
    Json,
    extract::{Path, Query, State, rejection::JsonRejection},
};
use protocol::{DiffRequest, FileDiff, History, PastCommit, PastFiles};
use serde::Deserialize;

use super::{
    READERS, body, diff,
    git::failure,
    git_in, no_repository, os,
    snapshot::{DIFF, Repo, parse},
};
use crate::{
    routes::{ApiFailure, Reply, bad_request},
    state::Shared,
};

/// Commits per answer.
const PAGE: usize = 50;
const MAX_FILES: usize = 500;
const MAX_MESSAGE: usize = 16 << 10;

#[derive(Deserialize)]
pub struct From {
    #[serde(default)]
    skip: u32,
}

/// `GET /api/folders/{name}/changes/history?skip=`
pub async fn list(
    State(state): State<Shared>,
    Path(name): Path<String>,
    Query(from): Query<From>,
) -> Reply<History> {
    let git = git_in(&state, name).await?;
    let _slot = READERS.acquire().await.map_err(|_| no_repository())?;
    let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
    if repo.place().await?.head.is_none() {
        return Ok(Json(History::default()));
    }
    let count = format!("--max-count={}", PAGE + 1);
    let skip = format!("--skip={}", from.skip);
    let within = repo.within();
    let mut args = vec![
        "log",
        "-z",
        "--no-color",
        "--no-show-signature",
        "--decorate=short",
        // So that no line has to go up again in the tree.
        "--date-order",
        "--format=%H%x1f%h%x1f%an%x1f%at%x1f%D%x1f%P%x1f%s",
        &count,
        &skip,
        "HEAD",
        "--branches",
        "--remotes",
    ];
    if !within.is_empty() {
        // The parents then are commits of the list too.
        args.extend(["--parents", "--", &within]);
    } else {
        args.push("--");
    }
    let out = repo.git.read(None, args, Vec::new()).await?;
    let lines = out.split(|&b| b == 0).filter(|line| !line.is_empty());
    let mut commits: Vec<PastCommit> = lines.filter_map(commit).collect();
    let more = commits.len() > PAGE;
    commits.truncate(PAGE);
    Ok(Json(History { commits, more }))
}

fn commit(line: &[u8]) -> Option<PastCommit> {
    let line = String::from_utf8_lossy(line);
    let mut parts = line.splitn(7, '\u{1f}');
    let mut next = || parts.next().map(str::to_owned);
    let (id, short, author) = (next()?, next()?, next()?);
    let time: u64 = next()?.parse().unwrap_or(0);
    let refs = next()?;
    let refs = refs.split(", ").filter(|name| !name.is_empty());
    // The branch itself is `HEAD -> main`.
    let refs = refs.map(|name| name.strip_prefix("HEAD -> ").unwrap_or(name));
    let refs = refs.filter(|name| *name != "HEAD" && !name.ends_with("/HEAD"));
    let parents = next()?;
    Some(PastCommit {
        id,
        short,
        author,
        time_ms: time * 1000,
        refs: refs.map(str::to_owned).collect(),
        parents: parents.split_whitespace().map(str::to_owned).collect(),
        subject: next()?,
    })
}

/// `GET /api/folders/{name}/changes/history/{id}`
pub async fn files(
    State(state): State<Shared>,
    Path((name, id)): Path<(String, String)>,
) -> Reply<PastFiles> {
    let git = git_in(&state, name).await?;
    let _slot = READERS.acquire().await.map_err(|_| no_repository())?;
    let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
    let (base, id) = pair(&repo, &id).await?;
    let mut args = DIFF.to_vec();
    args.extend(["--raw", "--no-abbrev", "-z", "--numstat", &base, &id, "--"]);
    let within = repo.within();
    if !within.is_empty() {
        args.push(&within);
    }
    let message = [
        "log",
        "-1",
        "--no-color",
        "--no-show-signature",
        "--format=%b",
        &id,
        "--",
    ];
    let (raw, message) = tokio::try_join!(
        repo.git.read(None, args, Vec::new()),
        repo.git.read(None, message, Vec::new())
    )?;
    let mut files: Vec<_> = parse(&raw)?.into_iter().map(|entry| entry.file).collect();
    let total = files.len() as u32;
    files.truncate(MAX_FILES);
    for file in &mut files {
        // It is a warning before a commit, and this is one already.
        file.secret = false;
    }
    let message = &message[..message.len().min(MAX_MESSAGE)];
    Ok(Json(PastFiles {
        message: String::from_utf8_lossy(message).trim().to_owned(),
        files,
        total,
    }))
}

/// `POST /api/folders/{name}/changes/history/{id}/diff`
pub async fn file_diff(
    State(state): State<Shared>,
    Path((name, id)): Path<(String, String)>,
    wanted: Result<Json<DiffRequest>, JsonRejection>,
) -> Reply<FileDiff> {
    let wanted = body(wanted)?;
    let git = git_in(&state, name).await?;
    let _slot = READERS.acquire().await.map_err(|_| no_repository())?;
    let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
    let (base, id) = pair(&repo, &id).await?;
    let paths = wanted.from.iter().chain([&wanted.path]);
    let paths: Vec<&OsStr> = paths.map(|path| os(path.as_bytes())).collect();
    diff::read(&repo, None, &[&base, &id], &paths)
        .await
        .map(Json)
}

/// A commit and what it is compared with: its first parent, or nothing at all.
async fn pair(repo: &Repo, id: &str) -> Result<(String, String), ApiFailure> {
    // So that it can be neither an option nor another way to name something.
    if !(7..=64).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad_request("This is not the id of a commit"));
    }
    let find = async |name: String| {
        let args = ["rev-parse", "-q", "--verify", "--end-of-options", &name];
        repo.git.line(&args).await
    };
    let commit = find(format!("{id}^{{commit}}")).await?;
    let commit = commit.ok_or_else(|| failure("This commit is not here any more"))?;
    let base = match find(format!("{commit}^1")).await? {
        Some(parent) => parent,
        None => repo.nothing().await?,
    };
    Ok((base, commit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commits() {
        let line = "aa\u{1f}a\u{1f}Ann\u{1f}12\u{1f}HEAD -> main, tag: v1, origin/main, \
                    origin/HEAD\u{1f}bb cc\u{1f}Say \u{1f} this";
        let commit = commit(line.as_bytes()).unwrap();
        assert_eq!(commit.refs, ["main", "tag: v1", "origin/main"]);
        assert_eq!((commit.time_ms, commit.author.as_str()), (12_000, "Ann"));
        assert_eq!(commit.parents, ["bb", "cc"]);
        assert_eq!(commit.subject, "Say \u{1f} this");
    }
}
