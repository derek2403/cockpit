//! What merging the branches of a project's copies would bring in, and how it would go.
//! Nothing here changes the repository: the merges are only tried, and what git has to
//! write for that goes into a folder of our own, which is gone afterwards.
use std::{collections::BTreeMap, ffi::OsString, time::Duration};

use protocol::{BranchFile, BranchReview, ClusterBranch, Forecast, SharedFile};

use super::{
    super::{
        commits,
        git::{Ran, Scratch, run},
    },
    *,
};

const MAX_SUBJECTS: &str = "-n20";
const MAX_SUBJECT: usize = 200;
const MAX_FILES: usize = 200;
const MAX_SHARED: usize = 100;
const MAX_CONFLICTS: usize = 50;
/// Of the list of the files that a branch changed: enough for some hundred thousand.
const MAX_NUMSTAT: usize = 8 << 20;
const MAX_STATUS: usize = 256 << 10;
/// A merge of large trees takes git a while.
const TRIAL_LIMIT: Duration = Duration::from_secs(30);
/// The first git that can try a merge without a checkout.
const MERGE_TREE: (u32, u32) = (2, 38);

/// What was found in the copy of a cluster.
struct Seen {
    head: String,
    clean: bool,
    busy: bool,
}

/// The records of `--numstat -z` without renames: added, removed and the path. A list
/// that was cut ends in the middle of one.
fn numstat(out: &[u8], cut: bool) -> Vec<BranchFile> {
    let whole = match cut {
        true => out.iter().rposition(|&b| b == 0).map_or(0, |end| end + 1),
        false => out.len(),
    };
    let records = out[..whole].split(|&b| b == 0);
    let files = records.filter_map(|record| {
        let text = String::from_utf8_lossy(record);
        let mut fields = text.splitn(3, '\t');
        let (added, removed, path) = (fields.next()?, fields.next()?, fields.next()?);
        Some(BranchFile {
            path: path.to_owned(),
            // A dash stands for a file that is not text.
            added: added.parse().ok(),
            removed: removed.parse().ok(),
        })
    });
    files.collect()
}

/// The files that more than one of them changed, by path.
fn shared(changed: &[(String, Vec<String>)]) -> Vec<SharedFile> {
    let mut by_path: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (name, paths) in changed {
        for path in paths {
            by_path.entry(path).or_default().push(name.clone());
        }
    }
    let several = by_path.into_iter().filter(|(_, names)| names.len() > 1);
    several
        .map(|(path, clusters)| SharedFile {
            path: path.to_owned(),
            clusters,
        })
        .collect()
}

/// The first two numbers of what `git version` says.
fn version(text: &str) -> Option<(u32, u32)> {
    let numbers = text.trim().strip_prefix("git version ")?;
    let mut parts = numbers.split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

enum Tried {
    /// The commit that the merge would make.
    Fits(String),
    Conflicts(Vec<String>),
    Unknown,
}

/// git for trying merges. What it writes goes into a folder of ours, beside which it reads
/// the objects of the repository.
struct Trial<'a> {
    repo: &'a Repo,
    /// Without it nothing is tried.
    scratch: Option<(Scratch, OsString)>,
}

impl<'a> Trial<'a> {
    async fn new(repo: &'a Repo) -> Self {
        let args = [
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ];
        let real = repo.git.line(&args).await.ok().flatten();
        // Git reads these signs in the variable as the end of a path or as a quoted one.
        let real = real.filter(|path| !path.contains(':') && !path.starts_with('"'));
        let scratch = real.and_then(|real| {
            let scratch = Scratch::new().ok()?;
            fs::create_dir(scratch.objects()).ok()?;
            Some((scratch, OsString::from(real)))
        });
        Self { repo, scratch }
    }

    async fn run(&self, args: &[&str]) -> Result<Ran, ApiFailure> {
        let mut command = self.repo.git.reading(None);
        command.args(args);
        if let Some((scratch, real)) = &self.scratch {
            command
                .env("GIT_OBJECT_DIRECTORY", scratch.objects())
                .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", real);
        }
        // What a partial clone lacks stays where it is.
        command.env("GIT_NO_LAZY_FETCH", "1");
        run(command, Vec::new(), TRIAL_LIMIT, 64 << 10).await
    }

    /// Whether everything of `inner` is in `outer`.
    async fn contains(&self, outer: &str, inner: &str) -> Result<bool, ApiFailure> {
        let args = ["merge-base", "--is-ancestor", inner, outer];
        Ok(self.run(&args).await?.is_ok())
    }

    /// Merges `theirs` into `ours` as `git merge` would, without a checkout.
    async fn merge(&self, ours: &str, theirs: &str) -> Result<Tried, ApiFailure> {
        if self.scratch.is_none() {
            return Ok(Tried::Unknown);
        }
        let how = ["--write-tree", "--name-only", "-z", "--no-messages"];
        let args = [&["merge-tree"], &how[..], &[ours, theirs]].concat();
        let ran = self.run(&args).await?;
        if ran.timed_out {
            return Ok(Tried::Unknown);
        }
        let mut parts = ran.out.split(|&b| b == 0).map(String::from_utf8_lossy);
        let tree = parts.next().unwrap_or_default().into_owned();
        match ran.code {
            Some(0) => {
                // A commit, so that the next branch is merged into what this one leaves.
                // Always the same one, whoever the user is and whenever this is asked.
                let mut command = self.repo.git.reading(None);
                command
                    .args(["commit-tree", "--no-gpg-sign", &tree])
                    .args(["-p", ours, "-p", theirs, "-m", "forecast"]);
                for who in ["AUTHOR", "COMMITTER"] {
                    command
                        .env(format!("GIT_{who}_NAME"), "cockpit")
                        .env(format!("GIT_{who}_EMAIL"), "cockpit@localhost")
                        .env(format!("GIT_{who}_DATE"), "@0 +0000");
                }
                let (scratch, real) = self.scratch.as_ref().expect("checked above");
                command
                    .env("GIT_OBJECT_DIRECTORY", scratch.objects())
                    .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", real);
                let made = run(command, Vec::new(), TRIAL_LIMIT, 1024).await?;
                let commit = String::from_utf8_lossy(&made.out).trim().to_owned();
                Ok(match made.is_ok() && !commit.is_empty() {
                    true => Tried::Fits(commit),
                    false => Tried::Unknown,
                })
            }
            Some(1) => {
                let files = parts.filter(|path| !path.is_empty());
                let files = files.take(MAX_CONFLICTS).map(|path| path.into_owned());
                Ok(Tried::Conflicts(files.collect()))
            }
            _ => Ok(Tried::Unknown),
        }
    }
}

/// What becomes of each branch if they are merged one after the other as `combine` does
/// it: one that is left out or does not fit leaves the project where it was. Says whether
/// git could not try one of them.
async fn forecast(
    trial: &Trial<'_>,
    head: &str,
    clusters: &mut [ClusterBranch],
    seen: &[Option<Seen>],
) -> Result<bool, ApiFailure> {
    let mut at = head.to_owned();
    let mut failed = false;
    for (cluster, seen) in clusters.iter_mut().zip(seen) {
        if cluster.held_back.is_some() {
            cluster.forecast = Forecast::HeldBack;
            continue;
        }
        let Some(seen) = seen else {
            cluster.forecast = Forecast::Gone;
            continue;
        };
        // By now the project may have its commits through another branch.
        let has_all = trial.contains(&at, &seen.head).await?;
        cluster.forecast = if has_all && seen.clean {
            Forecast::Nothing
        } else if !seen.clean {
            Forecast::NotCommitted
        } else if seen.busy {
            Forecast::Busy
        } else if trial.contains(&seen.head, &at).await? {
            at.clone_from(&seen.head);
            Forecast::Clean
        } else {
            match trial.merge(&at, &seen.head).await? {
                Tried::Fits(commit) => {
                    at = commit;
                    Forecast::Clean
                }
                Tried::Conflicts(files) => Forecast::Conflicts { files },
                Tried::Unknown => {
                    failed = true;
                    Forecast::Unknown
                }
            }
        };
    }
    Ok(failed)
}

/// Fills in what git knows of the branches of these clusters, which are copies of the
/// project `owner`. `blocked` is what keeps all of them out, if the caller knows of
/// something.
pub(crate) async fn review(
    state: &Shared,
    owner: &str,
    mut clusters: Vec<ClusterBranch>,
    mut blocked: Option<String>,
) -> Result<BranchReview, ApiFailure> {
    let git = git_in(state, owner.to_owned()).await?;
    let _slot = READERS.acquire().await.map_err(|_| no_repository())?;
    let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
    let place = repo.place().await?;
    let (Some(into), Some(head)) = (place.branch, place.head) else {
        return Err(bad_request(
            "Switch the project to a branch with a commit first",
        ));
    };
    // What a merge asks of the project, in its order.
    if blocked.is_none() {
        let at_work =
            !state.runner.active_in(owner).is_empty() || state.brain.checkout_in_use(owner);
        if at_work {
            let why = "A chat or a step is at work in the project. Nothing is merged before \
                       it is done.";
            blocked = Some(why.into());
        } else if repo.unfinished().is_some() || !clean(&repo.git, false).await? {
            let why = "The project has changes that are not committed. Nothing is merged \
                       before they are. You find them under Source control.";
            blocked = Some(why.into());
        }
    }
    let path = registry(state);
    let trees: Vec<Tree> = blocking(move || read_private(&path)).await?;
    let mut seen = Vec::new();
    let mut changed = Vec::new();
    for cluster in &mut clusters {
        let mut trees = trees.iter();
        let tree = trees.find(|t| t.owner == owner && t.chat.folder == cluster.folder);
        let now = match tree {
            Some(tree) => inspect(state, &repo, tree, &head).await.ok(),
            None => None,
        };
        let (Some(tree), Some(now)) = (tree, now) else {
            seen.push(None);
            continue;
        };
        cluster.branch = now.branch;
        cluster.ahead = now.ahead.try_into().unwrap_or(u32::MAX);
        let base = match now.ahead {
            0 => None,
            _ => repo.git.line(&["merge-base", &head, &now.head]).await?,
        };
        if let Some(base) = base {
            let new = [MAX_SUBJECTS, &now.head, &format!("^{head}")];
            cluster.commits = commits(&repo, &new).await?;
            for commit in &mut cluster.commits {
                if let Some((end, _)) = commit.subject.char_indices().nth(MAX_SUBJECT) {
                    commit.subject.truncate(end);
                }
            }
            let how = ["-r", "-z", "--numstat", "--no-renames"];
            let what = ["--no-ext-diff", "--no-textconv", &base, &now.head];
            let args = [&["diff-tree"], &how[..], &what[..]].concat();
            let ran = repo.git.read_some(None, args, MAX_NUMSTAT).await?;
            let mut files = numstat(&ran.out, ran.cut);
            cluster.cut = ran.cut || !ran.is_ok();
            cluster.file_count = files.len() as u32;
            let sum = |of: fn(&BranchFile) -> Option<u32>| {
                let lines = files.iter().filter_map(of);
                lines.fold(0u32, u32::saturating_add)
            };
            cluster.added = sum(|f| f.added);
            cluster.removed = sum(|f| f.removed);
            let paths = files.iter().map(|f| f.path.clone()).collect();
            changed.push((cluster.name.clone(), paths));
            files.truncate(MAX_FILES);
            cluster.files = files;
        }
        if !now.clean {
            let status = [
                "status",
                "--porcelain",
                "--untracked-files=normal",
                "--ignore-submodules=none",
            ];
            let copy = repo.git.at(tree.path.clone());
            let ran = copy.read_some(None, status, MAX_STATUS).await?;
            cluster.uncommitted = ran.out.iter().filter(|&&b| b == b'\n').count() as u32;
        }
        seen.push(Some(Seen {
            head: now.head,
            clean: now.clean,
            busy: in_use(state, &cluster.folder),
        }));
    }
    let trial = Trial::new(&repo).await;
    let mut no_forecast = None;
    if forecast(&trial, &head, &mut clusters, &seen).await? {
        let has = repo.git.line(&["version"]).await.ok().flatten();
        let has = has.as_deref().and_then(version);
        no_forecast = Some(match has {
            Some((major, minor)) if (major, minor) < MERGE_TREE => crate::config::host_text(
                repo.git.host,
                format!(
                    "Git on this Mac is version {major}.{minor}. Trying a merge without doing \
                     it takes {}.{} or later.",
                    MERGE_TREE.0, MERGE_TREE.1
                ),
            ),
            _ => "Git could not try every merge, so it is not known how those would go.".into(),
        });
    }
    let shared = shared(&changed);
    Ok(BranchReview {
        into,
        blocked,
        clusters,
        shared_count: shared.len() as u32,
        shared: shared.into_iter().take(MAX_SHARED).collect(),
        no_forecast,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_lines_of_text_and_names_other_files() {
        let out = b"12\t3\tsrc/cart.rs\0-\t-\tlogo.png\x000\t7\tname with\ttab.txt\0";
        let files = numstat(out, false);
        let file = |path: &str, added, removed| BranchFile {
            path: path.into(),
            added,
            removed,
        };
        assert_eq!(
            files,
            [
                file("src/cart.rs", Some(12), Some(3)),
                file("logo.png", None, None),
                file("name with\ttab.txt", Some(0), Some(7)),
            ]
        );
        // The last one is not whole.
        assert_eq!(numstat(&out[..out.len() - 4], true), files[..2]);
        assert_eq!(numstat(b"12\t3\tsrc/ca", true), []);
        assert_eq!(numstat(b"", false), []);
    }

    #[test]
    fn names_who_changed_the_same_file() {
        let of = |name: &str, paths: &[&str]| {
            let paths = paths.iter().map(|path| (*path).to_owned());
            (name.to_owned(), paths.collect::<Vec<_>>())
        };
        let changed = [
            of("Backend", &["src/cart.rs", "README.md"]),
            of("Frontend", &["src/form.rs", "README.md"]),
            of("Tests", &["tests/cart.rs", "src/cart.rs", "README.md"]),
        ];
        let found = shared(&changed);
        let row = |path: &str, clusters: &[&str]| SharedFile {
            path: path.into(),
            clusters: clusters.iter().map(|name| (*name).to_owned()).collect(),
        };
        assert_eq!(
            found,
            [
                row("README.md", &["Backend", "Frontend", "Tests"]),
                row("src/cart.rs", &["Backend", "Tests"]),
            ]
        );
        assert!(shared(&changed[..1]).is_empty());
    }

    #[test]
    fn reads_the_version_of_git() {
        assert_eq!(
            version("git version 2.39.5 (Apple Git-154)\n"),
            Some((2, 39))
        );
        assert_eq!(version("git version 2.55.0"), Some((2, 55)));
        assert_eq!(version("git version 2.30.1.windows.1"), Some((2, 30)));
        assert!(version("git version 2.30.1").unwrap() < MERGE_TREE);
        assert!(version("git version 3.0").unwrap() >= MERGE_TREE);
        assert_eq!(version("git version two"), None);
        assert_eq!(version("usage: git"), None);
    }
}
