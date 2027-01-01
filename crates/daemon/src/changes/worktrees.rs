//! Only checkouts made here are managed. Keep their chat and branch when removing one.
use protocol::{
    DashboardEvent, LinkedCheckout, NewSession, OpenFolder, Worktree, WorktreeAction,
    WorktreeOverview, WorktreeRequest,
};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};
use uuid::Uuid;

use super::{
    ApiFailure, Git, Json, JsonRejection, Path, READERS, Reply, Repo, Shared, State, bad_request,
    blocking, body, branches, failure, finish, git_in, no_repository, stale,
};
use crate::{
    routes::create_chat,
    state::{read_private, write_private},
};

mod review;
mod tidy;
pub(crate) use review::review;
pub(crate) use tidy::tidy;

#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct Tree {
    owner: String,
    path: PathBuf,
    chat: NewSession,
    /// The branch that the folder was made with. Unknown for those from before this was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    /// Whether that branch was made with the folder, and so may go with it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    new_branch: bool,
}

fn registry(state: &Shared) -> PathBuf {
    state.config.state_dir.join("worktrees.json")
}

/// A Brain member may edit in a checkout only when this exact chat was made
/// by the managed worktree backend for this task's base folder.
pub(crate) fn is_brain_checkout(state: &Shared, owner: &str, folder: &str, session: &str) -> bool {
    let trees: Vec<Tree> = read_private(&registry(state));
    trees.iter().any(|tree| {
        tree.owner == owner
            && tree.chat.folder == folder
            && tree.chat.session_id == session
            && tree.path.parent() == Some(directory(state).as_path())
            && state.opened.permit(&tree.path).as_ref() == Some(&tree.path)
    })
}

async fn save(state: &Shared, trees: Vec<Tree>) -> Result<(), ApiFailure> {
    let path = registry(state);
    blocking(move || {
        write_private(
            &path,
            &serde_json::to_vec(&trees).expect("worktree paths are UTF-8"),
        )
    })
    .await?
    .map_err(|_| failure("Could not save worktrees.json"))
}

fn directory(state: &Shared) -> PathBuf {
    state.config.home.join("Cockpit Worktrees")
}

async fn folder(state: &Shared, path: PathBuf) -> Result<String, ApiFailure> {
    let state = state.clone();
    let wanted = OpenFolder::Path(path.to_string_lossy().into_owned());
    let opened = blocking(move || state.opened.open(&wanted))
        .await?
        .map_err(|_| failure("Could not open the new worktree folder"))?;
    Ok(opened.name)
}

async fn clean(git: &Git, ignored: bool) -> Result<bool, ApiFailure> {
    let mut args = vec![
        "status",
        "--porcelain",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    ];
    if ignored {
        args.push("--ignored");
    }
    let ran = git.read_some(None, args, 1024).await?;
    if !ran.is_ok() && !ran.cut {
        return Err(failure("Could not check for uncommitted files"));
    }
    Ok(!ran.cut && ran.out.is_empty())
}

/// Whether a chat, a terminal or a step of a task is at work in this folder.
fn in_use(state: &Shared, folder: &str) -> bool {
    let terminals = state.terminals.list();
    state.brain.checkout_in_use(folder)
        || !state.runner.active_in(folder).is_empty()
        || terminals
            .iter()
            .any(|t| t.folder.as_deref() == Some(folder))
}

/// Require both Git's registration and the folder's original, canonical location. A stale
/// entry or a replacement symlink must never let a caller act on a different checkout.
async fn inspect(
    state: &Shared,
    repo: &Repo,
    tree: &Tree,
    head: &str,
) -> Result<Worktree, ApiFailure> {
    if tree.path.parent() != Some(&directory(state))
        || state.opened.permit(&tree.path).as_ref() != Some(&tree.path)
    {
        return Err(stale());
    }
    let git = repo.git.at(tree.path.clone());
    let child = Repo::open(&git).await?.ok_or_else(stale)?;
    let common = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let parent_dir = repo.git.line(&common).await?.ok_or_else(stale)?;
    if child.git.line(&common).await? != Some(parent_dir) {
        return Err(stale());
    }
    let place = child.place().await?;
    let branch = place.branch.ok_or_else(stale)?;
    let child_head = place.head.ok_or_else(stale)?;
    let registered = repo
        .git
        .line(&[
            "for-each-ref",
            "--format=%(worktreepath)",
            "--count=1",
            &format!("refs/heads/{branch}"),
        ])
        .await?;
    if registered.as_deref() != tree.path.to_str() || !child.within().is_empty() {
        return Err(stale());
    }
    let counts = repo
        .git
        .line(&[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{head}...{child_head}"),
        ])
        .await?
        .ok_or_else(stale)?;
    let (behind, ahead) = counts.split_once('\t').ok_or_else(stale)?;
    let clean_files = child.unfinished().is_none() && clean(&git, false).await?;
    Ok(Worktree {
        folder: tree.chat.folder.clone(),
        branch,
        head: child_head,
        clean: clean_files,
        ignored: clean_files && !clean(&git, true).await?,
        ahead: ahead.parse().map_err(|_| stale())?,
        behind: behind.parse().map_err(|_| stale())?,
        agent: tree.chat.agent,
    })
}

pub(super) async fn list(
    State(state): State<Shared>,
    Path(name): Path<String>,
) -> Reply<Vec<Worktree>> {
    Ok(Json(scan(state, name, false).await?.managed))
}

pub(super) async fn overview(
    State(state): State<Shared>,
    Path(name): Path<String>,
) -> Reply<WorktreeOverview> {
    scan(state, name, true).await.map(Json)
}

async fn scan(
    state: Shared,
    name: String,
    include_other: bool,
) -> Result<WorktreeOverview, ApiFailure> {
    let git = git_in(&state, name.clone()).await?;
    let _slot = READERS.acquire().await.map_err(|_| no_repository())?;
    let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
    let Some(head) = repo.place().await?.head else {
        return Ok(WorktreeOverview::default());
    };
    let path = registry(&state);
    let trees: Vec<Tree> = blocking(move || read_private(&path)).await?;
    let mut shown = WorktreeOverview::default();
    let mut known = vec![repo.top.clone()];
    for tree in trees.iter().filter(|t| t.owner == name) {
        if let Ok(item) = inspect(&state, &repo, tree, &head).await {
            known.push(tree.path.clone());
            shown.managed.push(item);
        }
    }
    if include_other {
        // Only read Git's registration here. Never run a command in an external
        // checkout or offer Merge/Remove there, even if its branch name matches.
        let raw = repo
            .git
            .read(None, ["worktree", "list", "--porcelain", "-z"], vec![])
            .await?;
        let opened = state.opened.usable();
        for (i, record) in String::from_utf8_lossy(&raw).split("\0\0").enumerate() {
            let field = |prefix: &str| record.split('\0').find_map(|s| s.strip_prefix(prefix));
            let (Some(path), Some(head)) = (field("worktree "), field("HEAD ")) else {
                continue;
            };
            let path = std::path::Path::new(path);
            if known.iter().any(|p| p == path) || field("prunable").is_some() {
                continue;
            }
            shown.other.push(LinkedCheckout {
                branch: field("branch refs/heads/").map(String::from),
                head: head.into(),
                primary: i == 0,
                folder: opened
                    .iter()
                    .find(|f| f.path == path)
                    .map(|f| f.name.clone()),
            });
        }
    }
    Ok(shown)
}

pub(super) async fn act(
    State(state): State<Shared>,
    Path(name): Path<String>,
    wanted: Result<Json<WorktreeRequest>, JsonRejection>,
) -> Reply<Option<NewSession>> {
    run(&state, name, body(wanted)?).await.map(Json)
}

pub(crate) async fn run(
    state: &Shared,
    name: String,
    wanted: WorktreeRequest,
) -> Result<Option<NewSession>, ApiFailure> {
    let git = git_in(state, name.clone()).await?;
    let shared = state.clone();
    finish(state, async move {
        let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
        let place = repo.place().await?;
        if place.head.as_ref() != Some(&wanted.head)
            || place.branch.as_ref() != Some(&wanted.branch)
        {
            return Err(stale());
        }
        let merging = matches!(&wanted.action, WorktreeAction::Merge { .. });
        let result = apply(&shared, &repo, name, wanted).await;
        if merging && result.is_ok() {
            crate::brain::board::wake(&shared);
        }
        shared.notify(DashboardEvent::FoldersChanged);
        result
    })
    .await
}

/// Where new branches of a project start.
pub(crate) struct Base {
    pub branch: String,
    pub head: String,
    pub clean: bool,
    /// Whether the project is the repository, and not a folder in it.
    pub is_whole: bool,
    repo: Repo,
}

impl Base {
    pub(crate) async fn of(state: &Shared, folder: &str) -> Result<Self, ApiFailure> {
        let git = git_in(state, folder.to_owned()).await?;
        let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
        let place = repo.place().await?;
        let (Some(branch), Some(head)) = (place.branch, place.head) else {
            return Err(bad_request(
                "Switch the project to a branch with a commit first",
            ));
        };
        let clean = repo.unfinished().is_none() && clean(&repo.git, false).await?;
        Ok(Self {
            branch,
            head,
            clean,
            is_whole: repo.within().is_empty(),
            repo,
        })
    }

    pub(crate) async fn has_branch(&self, name: &str) -> Result<bool, ApiFailure> {
        branches::exists(&self.repo, &format!("refs/heads/{name}")).await
    }

    pub(crate) fn request(&self, action: WorktreeAction) -> WorktreeRequest {
        WorktreeRequest {
            branch: self.branch.clone(),
            head: self.head.clone(),
            action,
        }
    }
}

pub(crate) async fn managed(state: &Shared, name: &str) -> Result<Vec<Worktree>, ApiFailure> {
    Ok(scan(state.clone(), name.to_owned(), false).await?.managed)
}

/// Moves a merged branch up to the commit of the project, so that what comes next builds on
/// the work of all. Only forward, and never while something is going on in it.
pub(crate) async fn follow(state: &Shared, owner: &str, folder: &str) -> Result<(), ApiFailure> {
    let git = git_in(state, owner.to_owned()).await?;
    let (shared, owner, folder) = (state.clone(), owner.to_owned(), folder.to_owned());
    finish(state, async move {
        let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
        let head = repo.place().await?.head.ok_or_else(stale)?;
        let path = registry(&shared);
        let trees: Vec<Tree> = blocking(move || read_private(&path)).await?;
        let tree = trees
            .iter()
            .find(|t| t.owner == owner && t.chat.folder == folder)
            .ok_or_else(stale)?;
        let now = inspect(&shared, &repo, tree, &head).await?;
        if !now.clean
            || now.ahead != 0
            || now.behind == 0
            || shared.brain.checkout_in_use(&folder)
            || !shared.runner.active_in(&folder).is_empty()
        {
            return Ok(());
        }
        let mut command = repo.git.at(tree.path.clone()).plain();
        command.args([
            "merge",
            "--ff-only",
            "--no-autostash",
            "--no-overwrite-ignore",
            &head,
        ]);
        branches::must(command).await
    })
    .await
}

async fn apply(
    state: &Shared,
    repo: &Repo,
    owner: String,
    request: WorktreeRequest,
) -> Result<Option<NewSession>, ApiFailure> {
    let path = registry(state);
    let mut trees: Vec<Tree> = blocking(move || read_private(&path)).await?;
    let lookup = |folder: &str| {
        trees
            .iter()
            .find(|t| t.owner == owner && t.chat.folder == folder)
            .cloned()
            .ok_or_else(stale)
    };
    let checkout = match &request.action {
        WorktreeAction::Checkout { remote, .. } => Some(remote.clone()),
        _ => None,
    };
    match request.action {
        WorktreeAction::Create { name, agent } | WorktreeAction::Checkout { name, agent, .. } => {
            if agent == protocol::Agent::Codex && state.config.codex_bin.is_none() {
                return Err(bad_request("Codex is unavailable"));
            }
            branches::check(repo, &name).await?;
            let dir = directory(state);
            {
                let _role = state.work().await?;
                fs::create_dir_all(&dir)
                    .map_err(|_| failure("Could not create the worktrees folder"))?;
            }
            if state.opened.permit(&dir).as_ref() != Some(&dir) {
                return Err(failure("Could not use the worktrees folder"));
            }
            let slug: String = name
                .chars()
                .take(40)
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let path = dir.join(format!(
                "{}-{}",
                slug,
                &Uuid::new_v4().simple().to_string()[..10]
            ));
            if path.symlink_metadata().is_ok() {
                return Err(stale());
            }
            let mut command = repo.git.plain();
            command.args(["worktree", "add"]);
            let new_branch = checkout.is_none();
            match checkout {
                None => {
                    command
                        .args(["-b", &name, "--"])
                        .arg(&path)
                        .arg(&request.head);
                }
                Some(None) => {
                    if !branches::exists(repo, &format!("refs/heads/{name}")).await? {
                        return Err(stale());
                    }
                    // Git refuses a branch that another worktree already uses.
                    command.arg("--").arg(&path).arg(&name);
                }
                Some(Some(remote)) => {
                    let reference = format!("refs/remotes/{remote}/{name}");
                    if !branches::exists(repo, &reference).await? {
                        return Err(stale());
                    }
                    command
                        .args(["-b", &name, "--track", "--"])
                        .arg(&path)
                        .arg(reference);
                }
            }
            branches::must(command).await?;
            let folder = folder(state, path.clone()).await?;
            let id = create_chat(state, &folder, agent).await?;
            let chat = NewSession {
                folder,
                agent,
                session_id: id.to_string(),
            };
            trees.push(Tree {
                owner,
                path,
                chat: chat.clone(),
                branch: Some(name),
                new_branch,
            });
            save(state, trees).await?;
            Ok(Some(chat))
        }
        WorktreeAction::Open { folder: name } => {
            let tree = lookup(&name)?;
            inspect(state, repo, &tree, &request.head).await?;
            if folder(state, tree.path).await? != name {
                return Err(stale());
            }
            Ok(Some(tree.chat))
        }
        action => {
            let (shown, merge) = match action {
                WorktreeAction::Merge { tree } => (tree, true),
                WorktreeAction::Remove { tree } => (tree, false),
                _ => unreachable!(),
            };
            let tree = lookup(&shown.folder)?;
            let current = inspect(state, repo, &tree, &request.head).await?;
            if current.branch != shown.branch || current.head != shown.head {
                return Err(stale());
            }
            if !current.clean {
                return Err(failure("Commit or move the changes in this worktree first"));
            }
            if state.brain.checkout_in_use(&current.folder)
                || (merge && state.brain.checkout_in_use(&owner))
            {
                return Err(failure(
                    "Wait for this checkout’s Brain card and checks to finish",
                ));
            }
            if !state.runner.active_in(&current.folder).is_empty()
                || state
                    .terminals
                    .list()
                    .iter()
                    .any(|t| t.folder.as_ref() == Some(&current.folder))
            {
                return Err(failure(
                    "Finish the running chat or terminal in this worktree first",
                ));
            }
            let mut command = repo.git.plain();
            if merge {
                if !state.runner.active_in(&owner).is_empty()
                    || repo.unfinished().is_some()
                    || !clean(&repo.git, false).await?
                {
                    return Err(failure(
                        "Finish running chats and commit changes in the current checkout first",
                    ));
                }
                // A second parallel branch may now diverge. Compute the merge first without
                // touching the index or files. Conflicts and older Git versions fail closed.
                let forward = repo
                    .git
                    .read_some(
                        None,
                        ["merge-base", "--is-ancestor", &request.head, &current.head],
                        128,
                    )
                    .await?
                    .is_ok();
                if !forward {
                    let preview = repo
                        .git
                        .read_some(
                            None,
                            ["merge-tree", "--write-tree", &request.head, &current.head],
                            1024,
                        )
                        .await?;
                    if !preview.is_ok() {
                        return Err(failure(
                            "It changed the same lines as the project. Ask its agent to merge the project’s branch into its own and settle the differences, then merge again",
                        ));
                    }
                }
                if repo.place().await?.head.as_ref() != Some(&request.head) {
                    return Err(stale());
                }
                command.args([
                    "merge",
                    if forward { "--ff-only" } else { "--ff" },
                    "--no-edit",
                    "--no-autostash",
                    "--no-overwrite-ignore",
                    &current.head,
                ]);
                branches::must(command).await?;
            } else {
                // Git removes ignored files too. Refuse even those, and never pass --force.
                if !clean(&repo.git.at(tree.path.clone()), true).await? {
                    return Err(failure(
                        "Move ignored files out of this worktree before removing it",
                    ));
                }
                command.args(["worktree", "remove", "--"]).arg(&tree.path);
                branches::must(command).await?;
                let shared = state.clone();
                blocking(move || shared.opened.close(&current.folder))
                    .await?
                    .map_err(|_| failure("Could not close the worktree folder"))?;
                trees.retain(|t| t.path != tree.path);
                save(state, trees).await?;
            }
            Ok(None)
        }
    }
}
