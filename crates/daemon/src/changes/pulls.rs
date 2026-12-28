//! Pull requests through the user's GitHub CLI. Never return its diagnostics or auth output.
use super::{
    Duration, Git, Json, JsonRejection, MAX_MESSAGE, Path, READERS, Reply, Repo, Shared, State,
    WRITER, bad_request, body, failure, git_in, no_repository, run, stale,
};
use protocol::{CreatePullRequest, PullRequest};
use std::process::Stdio;

const LIMIT: Duration = Duration::from_secs(25);

async fn signed_in(git: &Git) -> bool {
    let Some(mut gh) = git.github() else {
        return false;
    };
    gh.args(["auth", "status", "--active"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    matches!(tokio::time::timeout(LIMIT, gh.status()).await, Ok(Ok(status)) if status.success())
}

/// null = unavailable, [] = ready to create one.
pub(super) async fn list(
    State(state): State<Shared>,
    Path(name): Path<String>,
) -> Reply<Option<Vec<PullRequest>>> {
    let git = git_in(&state, name).await?;
    let _slot = READERS.acquire().await.map_err(|_| no_repository())?;
    let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
    let Some(branch) = repo.place().await?.branch else {
        return Ok(Json(None));
    };
    let Some(mut gh) = git.github() else {
        return Ok(Json(None));
    };
    if git.line(&["remote"]).await?.is_none() || !signed_in(&git).await {
        return Ok(Json(None));
    }
    gh.args([
        "pr",
        "list",
        "--head",
        &branch,
        "--state",
        "all",
        "--limit",
        "1",
        "--json",
        "number,title,url,state,isDraft,statusCheckRollup",
    ]);
    let ran = run(gh, vec![], LIMIT, 512 << 10).await?;
    if !ran.is_ok() || ran.cut {
        return Ok(Json(None));
    }
    let mut pulls = serde_json::from_slice::<Vec<PullRequest>>(&ran.out)
        .map_err(|_| failure("Could not read pull requests from GitHub CLI"))?;
    pulls.retain(|pr| pr.url.starts_with("https://") && !pr.url.contains('@'));
    Ok(Json(Some(pulls)))
}

pub(super) async fn create(
    State(state): State<Shared>,
    Path(name): Path<String>,
    request: Result<Json<CreatePullRequest>, JsonRejection>,
) -> Reply<bool> {
    let wanted = body(request)?;
    let title = wanted.title.trim();
    let base = wanted.base.trim();
    if title.is_empty()
        || title.contains(['\n', '\r', '\0'])
        || base.starts_with('-')
        || base.contains('\0')
        || wanted.body.len() + wanted.title.len() + base.len() > MAX_MESSAGE
    {
        return Err(bad_request("Check the title, description and base branch"));
    }
    let git = git_in(&state, name).await?;
    let _slot = WRITER.acquire().await.map_err(|_| no_repository())?;
    let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
    let unavailable = || {
        failure(crate::config::host_text(
            state.config.host,
            "GitHub CLI needs to be installed and signed in on the Mac",
        ))
    };
    let mut gh = git.github().ok_or_else(unavailable)?;
    if !signed_in(&git).await {
        return Err(unavailable());
    }
    let here = repo.place().await?;
    if here.branch.as_ref() != Some(&wanted.branch) || here.head.as_ref() != Some(&wanted.head) {
        return Err(stale());
    }
    // Supplying --head prevents gh from pushing or forking on the user's behalf.
    gh.args([
        "pr",
        "create",
        "--head",
        &wanted.branch,
        "--title",
        title,
        "--body-file",
        "-",
    ]);
    if !base.is_empty() {
        gh.args(["--base", base]);
    }
    let ran = run(gh, wanted.body.into_bytes(), LIMIT, 8192).await?;
    if !ran.is_ok() {
        return Err(failure(
            "GitHub did not confirm creation. Refresh to check, then verify the base branch and push your commits before retrying.",
        ));
    }
    Ok(Json(true))
}
