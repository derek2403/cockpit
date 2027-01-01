//! The copy of the project that a cluster leaves behind goes with its chat, but only if
//! nothing can be lost by that: all of it is committed, and the project has those commits.
//! Whatever is in doubt stays as it is, and the answer says why.
use std::{os::unix::ffi::OsStrExt, time::Duration};

use protocol::LeftCopy;

use super::{super::WRITER, *};

/// How long to wait for a commit or the like that is going on elsewhere.
const PATIENCE: Duration = Duration::from_secs(5);

/// What a copy is called on disk before its random end, as `apply` names it.
fn folder_start(branch: &str) -> String {
    let start = branch.chars().take(40);
    start
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Whether the folder was made with this branch checked out, and if so why the branch
/// must stay when the folder goes: only one that was made with the folder goes with it.
/// Of folders from before this was kept only the name is known, which begins with the
/// branch, and that the branches of clusters are called `brain/`.
fn made_with(tree: &Tree, branch: &str) -> (bool, Option<&'static str>) {
    match &tree.branch {
        Some(made) if tree.new_branch => (made == branch, None),
        Some(made) => (made == branch, Some("it was there before the copy")),
        None => {
            let name = tree.path.file_name().and_then(|name| name.to_str());
            let start = name.and_then(|name| name.len().checked_sub(11).map(|end| &name[..end]));
            let fits = start == Some(folder_start(branch).as_str());
            let unknown = "it is not known whether Cockpit made it with the copy";
            (fits, (!branch.starts_with("brain/")).then_some(unknown))
        }
    }
}

/// Whether the user told git not to look at a tracked file (`update-index --assume-unchanged`
/// or `--skip-worktree`). Changes to it do not show in the status, and git would remove it
/// without a word. Files that a sparse checkout leaves out are not there, so they do not count.
async fn hides_changes(git: &Git, top: &std::path::Path) -> Result<bool, ApiFailure> {
    let listed = git.read(None, ["ls-files", "-v", "-z"], vec![]).await?;
    let top = top.to_owned();
    blocking(move || {
        let mut entries = listed.split(|&b| b == 0).filter(|entry| entry.len() > 2);
        entries.any(|entry| {
            let path = top.join(std::ffi::OsStr::from_bytes(&entry[2..]));
            (entry[0].is_ascii_lowercase() || entry[0] == b'S') && path.symlink_metadata().is_ok()
        })
    })
    .await
}

/// What is at work in this copy or in a folder below it, as far as Cockpit can see.
async fn occupied(
    state: &Shared,
    top: &std::path::Path,
) -> Result<Option<&'static str>, ApiFailure> {
    let (state, top) = (state.clone(), top.to_owned());
    blocking(move || {
        let names = state.opened.names_within(&top);
        let sessions = crate::live::list(&state.config.live_sessions_dir(), &[]);
        if names.iter().any(|name| in_use(&state, name))
            || sessions
                .iter()
                .any(|s| PathBuf::from(&s.cwd).starts_with(&top))
        {
            return Some("a chat, a terminal or a step is still at work in it");
        }
        let has_task = names.iter().any(|name| state.brain.has_folder(name));
        has_task.then_some("another task works in it")
    })
    .await
}

/// Whether another worktree of the repository lies in this one. Agents make theirs in folders
/// that git ignores, so what is not committed there would go without a word.
async fn holds_another(git: &Git, top: &std::path::Path) -> Result<bool, ApiFailure> {
    let args = ["worktree", "list", "--porcelain", "-z"];
    let listed = git.read(None, args, vec![]).await?;
    let top = top.to_owned();
    blocking(move || {
        let mut paths = listed
            .split(|&b| b == 0)
            .filter_map(|line| line.strip_prefix(b"worktree "))
            .map(|path| PathBuf::from(std::ffi::OsStr::from_bytes(path)));
        // One that is gone from the disk has nothing to lose.
        paths.any(|path| {
            path.canonicalize()
                .is_ok_and(|path| path != top && path.starts_with(&top))
        })
    })
    .await
}

/// Removes the copy of `folder` that was made for the chat `session` of the project `owner`,
/// and its branch, and says what became of them.
pub(crate) async fn tidy(
    state: &Shared,
    owner: &str,
    folder: &str,
    session: &str,
    name: &str,
) -> LeftCopy {
    let named = name.to_owned();
    let stays = move |branch: &str, why: &str| LeftCopy {
        name: named.clone(),
        branch: branch.to_owned(),
        removed: false,
        why: why.trim_end_matches('.').to_owned(),
    };
    let git = match git_in(state, owner.to_owned()).await {
        Ok(git) => git,
        Err(e) => return stays("", &e.1),
    };
    let unknown = stays.clone();
    let (shared, owner) = (state.clone(), owner.to_owned());
    let (folder, session) = (folder.to_owned(), session.to_owned());
    let work = async move {
        let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
        let path = registry(&shared);
        let mut trees: Vec<Tree> = blocking(move || read_private(&path)).await?;
        let is_ours =
            |t: &&Tree| t.owner == owner && t.chat.folder == folder && t.chat.session_id == session;
        let Some(tree) = trees.iter().find(is_ours).cloned() else {
            return Ok::<_, ApiFailure>(stays("", "Cockpit did not make it for this cluster"));
        };
        let place = repo.place().await?;
        let (Some(into), Some(head)) = (place.branch, place.head) else {
            return Ok(stays("", "the project is not on a branch"));
        };
        // Also that it lies in the folder of the copies and that git knows it as ours.
        let Ok(now) = inspect(&shared, &repo, &tree, &head).await else {
            return Ok(stays("", "it is no longer as Cockpit made it"));
        };
        let stays = |why: &str| Ok(stays(&now.branch, why));
        let (fits, branch_stays) = made_with(&tree, &now.branch);
        if !fits {
            return stays("it is on another branch than the one it was made with");
        }
        if let Some(why) = occupied(&shared, &tree.path).await? {
            return stays(why);
        }
        let contained = ["merge-base", "--is-ancestor", &now.head, &head];
        if now.ahead != 0 || !repo.git.read_some(None, contained, 128).await?.is_ok() {
            let commits = match now.ahead {
                0 => "its commits are".to_owned(),
                1 => "1 commit is".to_owned(),
                n => format!("{n} commits are"),
            };
            return stays(&format!("{commits} not merged into {into}"));
        }
        if !now.clean {
            return stays("files in it are not committed");
        }
        if hides_changes(&repo.git.at(tree.path.clone()), &tree.path).await? {
            return stays("git is told not to look at some files in it, which may have changes");
        }
        if holds_another(&repo.git, &tree.path).await? {
            return stays("another worktree lies in it");
        }
        // Something may have begun while git was asked.
        if let Some(why) = occupied(&shared, &tree.path).await? {
            return stays(why);
        }
        // Git looks once more by itself, and counts new files whatever the user has set.
        // What it ignores goes with the folder, so this needs no force and never gets it.
        let mut command = repo.git.plain();
        command
            .args(["-c", "status.showUntrackedFiles=normal"])
            .args(["worktree", "remove", "--"])
            .arg(&tree.path);
        if let Err(e) = branches::must(command).await {
            // Something was written there since we looked.
            return match e.1.contains("modified or untracked") {
                true => stays("files in it are not committed"),
                false => stays(&format!("git did not remove it ({})", e.1)),
            };
        }
        let closing = shared.clone();
        if !matches!(
            blocking(move || closing.opened.close(&folder)).await,
            Ok(Ok(_))
        ) {
            tracing::warn!("Could not close the folder of a removed copy");
        }
        trees.retain(|t| t.path != tree.path);
        if save(&shared, trees).await.is_err() {
            tracing::warn!("Could not take a removed copy out of worktrees.json");
        }
        shared.notify(DashboardEvent::FoldersChanged);
        let mut left = LeftCopy {
            name: String::new(),
            branch: now.branch.clone(),
            removed: true,
            why: String::new(),
        };
        if let Some(why) = branch_stays {
            left.why = why.into();
            return Ok(left);
        }
        // Never `-D`: git checks once more that the project has all of it.
        let mut command = repo.git.plain();
        command.args(["branch", "-d", "--", &now.branch]);
        if let Err(e) = branches::must(command).await {
            left.why = format!("git did not delete it ({})", e.1.trim_end_matches('.'));
        }
        Ok(left)
    };
    // `finish` does not wait, and a step may be committing its work just now.
    drop(tokio::time::timeout(PATIENCE, WRITER.acquire()).await);
    match finish(state, work).await {
        Ok(mut left) => {
            left.name = name.to_owned();
            left
        }
        Err(e) => unknown("", &e.1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(path: &str, branch: Option<&str>, new_branch: bool) -> Tree {
        Tree {
            owner: "app".into(),
            path: path.into(),
            chat: NewSession {
                folder: "copy".into(),
                agent: Default::default(),
                session_id: "chat".into(),
            },
            branch: branch.map(Into::into),
            new_branch,
        }
    }

    #[test]
    fn only_the_branch_a_copy_was_made_with_goes_with_it() {
        let made = tree("/w/brain-web-0123456789", Some("brain/web"), true);
        assert_eq!(made_with(&made, "brain/web"), (true, None));
        assert!(!made_with(&made, "main").0);
        // Checked out from a branch that was there before.
        let old = tree("/w/release-0123456789", Some("release"), false);
        let (fits, stays) = made_with(&old, "release");
        assert!(fits && stays.unwrap().contains("before the copy"));
        assert!(!made_with(&old, "main").0);

        // From before the branch was kept: the folder is called after it.
        let early = tree("/w/brain-checkout-web-0123456789", None, false);
        assert_eq!(made_with(&early, "brain/checkout-web"), (true, None));
        assert!(!made_with(&early, "brain/checkout").0);
        assert!(!made_with(&early, "main").0);
        let other = tree("/w/feature-x-0123456789", None, false);
        let (fits, stays) = made_with(&other, "feature/x");
        assert!(fits && stays.unwrap().contains("not known"));
        for short in ["/w/0123456789", "/w/x", "/"] {
            assert!(!made_with(&tree(short, None, false), "x").0, "{short}");
        }
        let long = "brain/".to_owned() + &"a".repeat(60);
        let folder = format!("/w/{}-0123456789", folder_start(&long));
        assert_eq!(folder.len(), 3 + 40 + 11);
        assert_eq!(made_with(&tree(&folder, None, false), &long), (true, None));
    }
}
