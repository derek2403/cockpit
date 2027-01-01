//! What differs from the last commit in a folder, committing and pushing it, and its branches.
//!
//! Nothing here amends, forces, resets or stashes. The comparison uses
//! an index of our own, with the files of the last commit, so that it does not matter what is
//! staged. A commit is made from such an index as well, which leaves the user's alone.
//!
//! What replaces files of the user, which are discarding, solving a conflict and stopping a merge,
//! first keeps them in the repository (`keep.rs`), so that they can be brought back.

mod branches;
mod clone;
mod conflicts;
mod diff;
mod discard;
pub(crate) mod git;
mod history;
mod keep;
mod parts;
mod pulls;
pub(crate) mod rewind;
mod snapshot;
pub(crate) mod worktrees;

use std::{ffi::OsStr, os::unix::ffi::OsStrExt, time::Duration};

use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use protocol::{
    Changes, Commit, CommitRequest, CommitStopped, Committed, DiffRequest, FileDiff, PushRequest,
    PushState, SecretFinding, SecretsFound,
};
use tokio::{sync::Semaphore, time::sleep};

use crate::{
    routes::{ApiFailure, Reply, bad_request, blocking},
    state::Shared,
};
pub(crate) use branches::must;
use git::{Git, failure, redact, run};
pub(crate) use snapshot::is_secret;
use snapshot::{Entry, Repo, Snapshot};

const MAX_MESSAGE: usize = 64 << 10;
/// Hooks may run a whole test suite. The UI waits a little longer.
const COMMIT_LIMIT: Duration = Duration::from_secs(5 * 60);
const PUSH_LIMIT: Duration = Duration::from_secs(5 * 60);
const MAX_COMMITS: &str = "-n50";
/// Another git may be holding the user's index.
const INDEX_TRIES: u32 = 10;
const INDEX_PAUSE: Duration = Duration::from_millis(300);

/// A page opens several diffs at once, and each takes a few processes.
static READERS: Semaphore = Semaphore::const_new(4);
static WRITER: Semaphore = Semaphore::const_new(1);

pub fn router() -> Router<Shared> {
    Router::new()
        .route("/api/sessions/{id}/rewind", post(rewind::run))
        .route("/api/clone", post(clone::clone))
        .route("/api/folders/{name}/changes", get(list))
        .route("/api/folders/{name}/changes/diff", post(file_diff))
        .route("/api/folders/{name}/changes/history", get(history::list))
        .route(
            "/api/folders/{name}/changes/history/{id}",
            get(history::files),
        )
        .route(
            "/api/folders/{name}/changes/history/{id}/diff",
            post(history::file_diff),
        )
        .route("/api/folders/{name}/changes/commit", post(commit))
        .route("/api/folders/{name}/changes/push", post(push))
        .route("/api/folders/{name}/changes/branches", get(branches::list))
        .route("/api/folders/{name}/changes/switch", post(branches::switch))
        .route("/api/folders/{name}/changes/create", post(branches::create))
        .route("/api/folders/{name}/changes/fetch", post(branches::fetch))
        .merge(discard::router())
        .merge(conflicts::router())
        .route(
            "/api/folders/{name}/changes/worktrees",
            get(worktrees::list).post(worktrees::act),
        )
        .route(
            "/api/folders/{name}/changes/worktrees/overview",
            get(worktrees::overview),
        )
        .route("/api/folders/{name}/changes/pull", post(branches::pull))
        .route(
            "/api/folders/{name}/changes/pull-request",
            get(pulls::list).post(pulls::create),
        )
}

/// git in an open and trusted folder.
async fn git_in(state: &Shared, name: String) -> Result<Git, ApiFailure> {
    let state = Shared::clone(state);
    blocking(move || {
        let folder = state
            .opened
            .resolve(&name)
            .ok_or_else(|| ApiFailure(StatusCode::NOT_FOUND, "this folder is not open".into()))?;
        if !state.trust.is_trusted(&folder) {
            return Err(ApiFailure(
                StatusCode::FORBIDDEN,
                "Confirm first that you trust this folder: git runs what its repository \
                 configures"
                    .into(),
            ));
        }
        let mut git = Git::find(&state, &folder)?;
        git.confirm_push = state.brain.push_blocked();
        Ok(git)
    })
    .await?
}

fn body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiFailure> {
    body.map(|Json(body)| body)
        .map_err(|e| ApiFailure(e.status(), e.body_text()))
}

fn stale() -> ApiFailure {
    ApiFailure(
        StatusCode::CONFLICT,
        "This has changed since it was shown".into(),
    )
}

fn no_repository() -> ApiFailure {
    bad_request("This folder is not in a git repository")
}

async fn list(State(state): State<Shared>, Path(name): Path<String>) -> Reply<Changes> {
    let git = git_in(&state, name).await?;
    let _slot = READERS.acquire().await.map_err(|_| no_repository())?;
    let Some(repo) = Repo::open(&git).await? else {
        return Ok(Json(Changes::default()));
    };
    changes(&repo).await.map(Json)
}

/// The view may be out of date by the time the user requests a review.
pub(crate) async fn check_review(
    state: &Shared,
    name: &str,
    review: &mut protocol::ReviewRequest,
) -> Result<(), ApiFailure> {
    if review.focus.len() > 1024 || review.focus.contains(char::is_control) {
        return Err(bad_request("Keep the review focus to one short line"));
    }
    let git = git_in(state, name.to_owned()).await?;
    let _slot = READERS.acquire().await.map_err(|_| no_repository())?;
    let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
    let place = repo.place().await?;
    use protocol::ReviewTarget;
    match &mut review.target {
        ReviewTarget::UncommittedChanges => {
            if Snapshot::take(&repo, &place, None).await?.total == 0 {
                return Err(bad_request("There are no uncommitted changes to review"));
            }
        }
        ReviewTarget::BaseBranch { branch } => {
            if branch.is_empty()
                || branch.len() > 512
                || branch.starts_with('-')
                || branch.contains(char::is_control)
                || git
                    .line(&[
                        "show-ref",
                        "--verify",
                        "--hash",
                        &format!("refs/heads/{branch}"),
                    ])
                    .await?
                    .is_none()
                    && git
                        .line(&[
                            "show-ref",
                            "--verify",
                            "--hash",
                            &format!("refs/remotes/{branch}"),
                        ])
                        .await?
                        .is_none()
            {
                return Err(bad_request("Choose an existing branch"));
            }
        }
        ReviewTarget::Commit { sha } => {
            if !(4..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(bad_request("Enter a commit id"));
            }
            *sha = git
                .line(&[
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{sha}^{{commit}}"),
                ])
                .await?
                .ok_or_else(|| bad_request("Unknown commit"))?;
        }
    }
    Ok(())
}

async fn changes(repo: &Repo) -> Result<Changes, ApiFailure> {
    let place = repo.place().await?;
    let (snapshot, push, refs, merging) = tokio::join!(
        Snapshot::take(repo, &place, None),
        push_state(repo, place.branch.as_deref(), place.head.as_deref()),
        branches::digest(repo),
        conflicts::merging(repo, &place)
    );
    let snapshot = snapshot?;
    Ok(Changes {
        is_repository: true,
        within: repo.within(),
        branch: place.branch,
        head: place.head,
        blocked: repo.unfinished().map(|what| {
            format!("{what} is in progress. Finish it in the terminal, or ask Claude to.")
        }),
        total: snapshot.total,
        files: snapshot.entries.into_iter().map(|e| e.file).collect(),
        push: push?,
        refs: refs?,
        merging: merging?,
        can_discard: true,
    })
}

async fn file_diff(
    State(state): State<Shared>,
    Path(name): Path<String>,
    wanted: Result<Json<DiffRequest>, JsonRejection>,
) -> Reply<FileDiff> {
    let wanted = body(wanted)?;
    let git = git_in(&state, name).await?;
    let _slot = READERS.acquire().await.map_err(|_| no_repository())?;
    let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
    let place = repo.place().await?;
    let paths = [Some(wanted.path.clone()), wanted.from.clone()];
    let paths: Vec<_> = paths
        .into_iter()
        .flatten()
        .map(String::into_bytes)
        .collect();
    // A name that is not UTF-8 has to be looked for.
    let is_exact = !wanted.path.contains('\u{fffd}');
    let snapshot = Snapshot::take(&repo, &place, is_exact.then_some(&paths)).await?;
    // The fingerprint is older than what is read now, so a later commit notices a change.
    let entry = snapshot
        .find(&wanted.path, &wanted.fingerprint)
        .ok_or_else(stale)?;
    diff::of_entry(&repo, &snapshot, entry).await.map(Json)
}

/// Why there is no commit.
enum Stopped {
    Failed(ApiFailure),
    /// The user has to look at these first.
    Secrets(SecretsFound),
}

impl From<ApiFailure> for Stopped {
    fn from(failure: ApiFailure) -> Self {
        Self::Failed(failure)
    }
}

impl IntoResponse for Stopped {
    fn into_response(self) -> Response {
        let found = match self {
            Self::Failed(failure) => return failure.into_response(),
            Self::Secrets(found) => found,
        };
        // For pages that know no more than the text.
        let places: Vec<String> = found.findings.iter().take(5).map(in_words).collect();
        let stopped = CommitStopped {
            error: format!(
                "Nothing was committed, as it seems to hold secrets: {}",
                places.join(", ")
            ),
            secrets: Some(found),
        };
        (StatusCode::UNPROCESSABLE_ENTITY, Json(stopped)).into_response()
    }
}

/// Such as `src/a.ts:12 (value of API_KEY from .env)`.
pub(crate) fn in_words(finding: &SecretFinding) -> String {
    format!("{} ({})", finding.place(), finding.what())
}

/// Stops a commit of what is staged in `index`, or else in the user's own, if it seems to hold
/// secrets. `confirmed` are files that the user has confirmed by name, and `anyway` stands for all
/// that they have read. Answers with what to tell them after the commit, and the files that were
/// not looked into.
async fn check_secrets(
    repo: &Repo,
    index: Option<&std::path::Path>,
    confirmed: Vec<String>,
    anyway: Option<&str>,
) -> Result<(Option<String>, Vec<String>), Stopped> {
    let index = index.map(Into::into);
    let found = match repo.git.check_secrets(index, confirmed).await {
        Ok(found) => found,
        // A check that is broken must not keep anybody from working.
        Err(e) => {
            tracing::warn!("the check for secrets did not work: {e}");
            let words = format!("The check for secrets did not work, so nothing was checked: {e}");
            return Ok((Some(words), Vec::new()));
        }
    };
    if !found.findings.is_empty() && anyway != Some(found.seen.as_str()) {
        return Err(Stopped::Secrets(found));
    }
    let words = found
        .cut
        .then(|| "The change is very large, so only its beginning was checked for secrets.".into());
    Ok((words, found.skipped))
}

/// Goes on when the client goes away: a commit or a push must not stop halfway.
async fn finish<T: Send + 'static, E: From<ApiFailure> + Send + 'static>(
    state: &Shared,
    work: impl Future<Output = Result<T, E>> + Send + 'static,
) -> Result<T, E> {
    let permit = WRITER.try_acquire().map_err(|_| {
        ApiFailure(
            StatusCode::TOO_MANY_REQUESTS,
            "Something else is still going on in git".into(),
        )
    })?;
    let shared = state.clone();
    let task = state.tasks.spawn(async move {
        let _permit = permit;
        shared.work().await?;
        work.await
    });
    task.await.map_err(|_| failure("The daemon is stopping"))?
}

async fn commit(
    State(state): State<Shared>,
    Path(name): Path<String>,
    wanted: Result<Json<CommitRequest>, JsonRejection>,
) -> Result<Json<Committed>, Stopped> {
    let wanted = body(wanted)?;
    if wanted.message.trim().is_empty() {
        return Err(bad_request("The commit needs a message").into());
    }
    if wanted.message.len() > MAX_MESSAGE {
        return Err(bad_request("The message is larger than 64 KB").into());
    }
    if wanted.files.is_empty() {
        return Err(bad_request("No file is chosen").into());
    }
    let git = git_in(&state, name).await?;
    let work = async move {
        let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
        make_commit(&repo, wanted).await
    };
    finish(&state, work).await.map(Json)
}

async fn make_commit(repo: &Repo, wanted: CommitRequest) -> Result<Committed, Stopped> {
    if let Some(what) = repo.unfinished() {
        return Err(bad_request(&format!("{what} is in progress")).into());
    }
    let place = repo.place().await?;
    if (&place.branch, &place.head) != (&wanted.branch, &wanted.head) {
        return Err(stale().into());
    }
    let snapshot = Snapshot::take(repo, &place, None).await?;
    let choices = parts::choose(repo, &snapshot, &wanted.files).await?;
    let picked: Vec<&Entry> = choices.iter().map(|choice| choice.entry).collect();
    if let Some(entry) = picked.iter().find(|entry| entry.file.blocked.is_some()) {
        return Err(bad_request(&format!("{} cannot be committed", entry.file.path)).into());
    }
    if let Some(entry) = picked.iter().find(|entry| entry.file.secret)
        && !wanted.allow_secrets
    {
        return Err(bad_request(&format!("{} may hold secrets", entry.file.path)).into());
    }
    snapshot.stage(repo, &place, &picked).await?;
    parts::narrow(repo, &snapshot, &choices).await?;
    // What was staged just now is what was shown, unless something changed meanwhile.
    for entry in &picked {
        if !entry.is_unchanged(repo).await {
            return Err(stale().into());
        }
    }
    let confirmed = picked.iter().filter(|entry| entry.file.secret);
    let confirmed = confirmed.map(|entry| entry.file.path.clone()).collect();
    let index = snapshot.index();
    let (note, unchecked) = check_secrets(
        repo,
        Some(index.as_ref()),
        confirmed,
        wanted.anyway.as_deref(),
    )
    .await?;
    if repo.place().await? != place {
        return Err(stale().into());
    }

    let mut command = repo.git.plain();
    command
        .args(["commit", "-F", "-"])
        .env("GIT_INDEX_FILE", snapshot.index());
    let ran = run(command, wanted.message.into_bytes(), COMMIT_LIMIT, 0).await?;
    let after = repo.place().await?;
    let Some(head) = after.head.clone().filter(|_| after.head != place.head) else {
        let words = ran.words();
        return Err(failure(if words.is_empty() {
            "git did not commit, and did not say why".into()
        } else {
            words
        })
        .into());
    };
    // A hook that ran after the commit may have failed.
    let mut warning = (!ran.is_ok()).then(|| ran.words()).or(note);
    if let Err(e) = follow_commit(repo, &place.base, &head).await {
        warning = Some(format!(
            "The files are committed, but git's index could not be brought up to date: {}",
            e.1
        ));
    }
    let commits = commits(repo, &["-n1", &head]).await?;
    tracing::info!("committed {} files", picked.len());
    Ok(Committed {
        commit: commits.into_iter().next().ok_or_else(no_repository)?,
        warning,
        changes: changes(repo).await?,
        unchecked,
    })
}

/// Enters the committed files into the user's index. Whatever else is staged there stays.
async fn follow_commit(repo: &Repo, before: &str, head: &str) -> Result<(), ApiFailure> {
    let how = ["-r", "-z", "--raw", "--no-renames", "--no-abbrev"];
    let args = [&["diff-tree"], &how[..], &["--no-ext-diff", before, head]].concat();
    let raw = repo.git.read(None, args, Vec::new()).await?;
    let mut lines = Vec::new();
    let mut parts = raw.split(|&b| b == 0);
    while let (Some(meta), Some(path)) = (parts.next(), parts.next()) {
        let meta = String::from_utf8_lossy(meta);
        let mut fields = meta.split(' ').skip(1);
        let (mode, oid) = (fields.next(), fields.nth(1));
        let (Some(mode), Some(oid)) = (mode, oid) else {
            return Err(failure("git answered in an unknown way"));
        };
        // Mode 0 removes an entry.
        let mode = if mode == "000000" { "0" } else { mode };
        lines.extend_from_slice(format!("{mode} {oid}\t").as_bytes());
        lines.extend_from_slice(path);
        lines.push(0);
    }
    enter(repo, lines).await
}

/// Changes the user's index by lines for `--index-info`.
async fn enter(repo: &Repo, lines: Vec<u8>) -> Result<(), ApiFailure> {
    let mut tries = 0;
    loop {
        let args = ["update-index", "-z", "--replace", "--index-info"];
        match repo.git.read(None, args, lines.clone()).await {
            Err(_) if tries < INDEX_TRIES => tries += 1,
            result => return result.map(drop),
        }
        sleep(INDEX_PAUSE).await;
    }
}

/// `%h` and `%s` of the commits that `args` name.
async fn commits(repo: &Repo, args: &[&str]) -> Result<Vec<Commit>, ApiFailure> {
    let log = [
        "log",
        "-z",
        "--no-color",
        "--no-show-signature",
        "--format=%h %s",
    ];
    let args = log.iter().chain(args).chain(&["--"]);
    let out = repo.git.read(None, args, Vec::new()).await?;
    let lines = out.split(|&b| b == 0).filter(|line| !line.is_empty());
    let commit = |line: &[u8]| {
        let line = String::from_utf8_lossy(line);
        let (id, subject) = line.split_once(' ').unwrap_or((&line, ""));
        Commit {
            id: id.to_owned(),
            subject: subject.to_owned(),
        }
    };
    Ok(lines.map(commit).collect())
}

/// Where a branch is pushed to.
struct Target {
    remote: String,
    /// The full name of the branch there.
    branch: String,
}

struct Upstream {
    target: Target,
    /// Its name for people, such as `origin/main`.
    short: String,
    /// What is known of it here; `None` if the remote does not have it.
    known: Option<String>,
}

async fn upstream(repo: &Repo, branch: &str) -> Result<Option<Upstream>, ApiFailure> {
    let format = "--format=%(upstream:remotename)%00%(upstream:remoteref)%00%(upstream:short)\
                  %00%(upstream)%00%(upstream:track)";
    let name = format!("refs/heads/{branch}");
    let line = repo.git.line(&["for-each-ref", format, &name]).await?;
    let line = line.unwrap_or_default();
    let mut fields = line.lines().next().unwrap_or_default().split('\0');
    let mut field = || fields.next().unwrap_or_default().to_owned();
    let (remote, branch, short, known, track) = (field(), field(), field(), field(), field());
    let is_set = !remote.is_empty() && !branch.is_empty();
    Ok(is_set.then(|| Upstream {
        target: Target { remote, branch },
        short,
        known: (track != "[gone]").then_some(known),
    }))
}

async fn push_state(
    repo: &Repo,
    branch: Option<&str>,
    head: Option<&str>,
) -> Result<PushState, ApiFailure> {
    let (Some(branch), Some(head)) = (branch, head) else {
        return Ok(PushState::default());
    };
    let upstream = upstream(repo, branch).await?;
    let remote = match &upstream {
        Some(upstream) => Some(upstream.target.remote.clone()),
        None => {
            let known = repo.git.line(&["remote"]).await?.unwrap_or_default();
            let mut known = known.lines();
            known.find(|name| *name == "origin").map(str::to_owned)
        }
    };
    let mut state = PushState {
        needs_confirmation: repo.git.confirm_push,
        ..Default::default()
    };
    let known = upstream.as_ref().and_then(|u| u.known.clone());
    let range = match (known, &remote) {
        (Some(there), _) => {
            let both = format!("{there}...{head}");
            let args = ["rev-list", "--left-right", "--count", &both, "--"];
            let counts = repo.git.line(&args).await?.unwrap_or_default();
            let mut counts = counts.split_whitespace().map_while(|n| n.parse().ok());
            state.behind = counts.next().unwrap_or(0);
            state.ahead = counts.next().unwrap_or(0);
            vec![head.to_owned(), format!("^{there}")]
        }
        (None, Some(remote)) => {
            let range = vec![
                head.to_owned(),
                "--not".into(),
                format!("--remotes={remote}"),
            ];
            let mut args = vec!["rev-list", "--count"];
            args.extend(range.iter().map(String::as_str));
            let count = repo.git.line(&args).await?;
            state.ahead = count.and_then(|n| n.parse().ok()).unwrap_or(0);
            range
        }
        (None, None) => Vec::new(),
    };
    if state.ahead > 0 {
        let mut args = vec![MAX_COMMITS];
        args.extend(range.iter().map(String::as_str));
        state.commits = commits(repo, &args).await?;
    }
    state.upstream = upstream.map(|upstream| upstream.short);
    if let Some(remote) = &remote {
        let url = repo
            .git
            .line(&["remote", "get-url", "--push", "--", remote])
            .await?;
        state.url = url.map(|url| redact(&url));
    }
    state.remote = remote;
    Ok(state)
}

async fn push(
    State(state): State<Shared>,
    Path(name): Path<String>,
    wanted: Result<Json<PushRequest>, JsonRejection>,
) -> Reply<Changes> {
    let wanted = body(wanted)?;
    let git = git_in(&state, name).await?;
    let work = async move {
        let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
        if repo.git.confirm_push && !wanted.confirmed {
            return Err(bad_request(
                "Confirm this push first. Refresh Source control to see the rule.",
            ));
        }
        make_push(&repo, wanted).await
    };
    finish(&state, work).await.map(Json)
}

async fn make_push(repo: &Repo, wanted: PushRequest) -> Result<Changes, ApiFailure> {
    let place = repo.place().await?;
    if place.branch.as_ref() != Some(&wanted.branch) || place.head.as_ref() != Some(&wanted.head) {
        return Err(stale());
    }
    let branch = format!("refs/heads/{}", wanted.branch);
    let upstream = upstream(repo, &wanted.branch).await?;
    let is_new = upstream.is_none();
    let target = match upstream {
        Some(upstream) if upstream.target.remote == "." => {
            return Err(bad_request(&crate::config::host_text(
                repo.git.host,
                "The upstream is a branch on this Mac",
            )));
        }
        Some(upstream) => upstream.target,
        None if wanted.set_upstream => Target {
            remote: "origin".into(),
            branch: branch.clone(),
        },
        None => return Err(bad_request("This branch has no upstream yet")),
    };
    let mut command = repo.git.remote().await?;
    command.arg("push");
    if is_new {
        command.arg("--set-upstream");
    }
    command
        .args(["--", &target.remote])
        .arg(format!("{branch}:{}", target.branch));
    let ran = run(command, Vec::new(), PUSH_LIMIT, 0).await?;
    if !ran.is_ok() {
        return Err(failure(ran.words()));
    }
    tracing::info!("pushed a branch");
    changes(repo).await
}

fn os(bytes: &[u8]) -> &OsStr {
    OsStr::from_bytes(bytes)
}
