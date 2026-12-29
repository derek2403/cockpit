//! Reproduce describe_repo and staged in deploy/standby/engine.py.
//! Worktree administrative directories are inside the repository. Never
//! follow the path to another checkout recorded in a copied gitdir file.

use crate::{
    changes::git::{self, Git, failure},
    routes::ApiFailure,
    safe_fs,
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct Repo {
    #[serde(flatten)]
    main: Checkout,
    branches: BTreeMap<String, String>,
    tags: BTreeMap<String, String>,
    stashes: Vec<String>,
    worktrees: BTreeMap<String, Worktree>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
struct Worktree {
    path: PathBuf,
    #[serde(flatten)]
    checkout: Checkout,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
struct Checkout {
    head: Option<String>,
    head_ref: String,
    staged: Vec<String>,
}

pub(super) fn internal(path: &Path) -> bool {
    let mut parts = path.iter();
    if !parts.any(|p| p == ".git") {
        return false;
    }
    let Some(last) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if matches!(
        last,
        "index" | "FETCH_HEAD" | "ORIG_HEAD" | "HEAD" | "packed-refs" | "gc.log" | "gitdir"
    ) || last.starts_with("sharedindex.")
        || last.ends_with(".lock")
    {
        return true;
    }
    if path.ends_with("info/refs") {
        return true;
    }
    if parts.clone().any(|p| p == "logs") {
        return !(path.ends_with("logs")
            || path.ends_with("logs/refs")
            || path.ends_with("logs/refs/stash"));
    }
    parts.any(|p| p == "objects" || p == "refs" || p == "reftable")
}

struct Read<'a> {
    git: &'a Git,
    common: &'a Path,
    dir: &'a Path,
}

impl Read<'_> {
    async fn run(&self, args: &[&str]) -> Result<git::Ran, ApiFailure> {
        let mut command = self.git.reading(None);
        command
            .env("GIT_DIR", self.dir)
            .env("GIT_COMMON_DIR", self.common)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args([
                "-c",
                "protocol.allow=never",
                "-c",
                "log.showSignature=false",
                "-c",
                "core.untrackedCache=false",
            ])
            .args(args);
        let ran = git::run(command, vec![], Duration::from_secs(15), 32 << 20).await?;
        if ran.cut || ran.timed_out {
            return Err(failure("Incomplete Git comparison"));
        }
        Ok(ran)
    }

    async fn text(&self, args: &[&str]) -> Result<String, ApiFailure> {
        let ran = self.run(args).await?;
        if !ran.is_ok() {
            return Err(failure(ran.words()));
        }
        String::from_utf8(ran.out).map_err(|_| failure("Invalid Git output"))
    }

    async fn matches(&self, base: &Checkout) -> Result<bool, ApiFailure> {
        if line(&self.dir.join("HEAD"))? != base.head_ref {
            return Ok(false);
        }
        let head = self.run(&["rev-parse", "--verify", "-q", "HEAD"]).await?;
        let oid = match head.code {
            Some(0) => Some(String::from_utf8_lossy(&head.out).trim().to_owned()),
            Some(1) => None,
            _ => return Err(failure(head.words())),
        };
        if oid != base.head {
            return Ok(false);
        }
        if oid.is_none() {
            let out = self.text(&["ls-files", "-s", "-z"]).await?;
            return Ok(out.split_terminator('\0').eq(&base.staged));
        }
        let out = self
            .text(&[
                "diff-index",
                "--cached",
                "--raw",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--abbrev=64",
                "-z",
                "HEAD",
                "--",
            ])
            .await?;
        let mut fields = out.split_terminator('\0');
        for entry in &base.staged {
            let Some(record) = fields.next().and_then(|f| f.strip_prefix(':')) else {
                return Ok(false);
            };
            let Some(name) = fields.next() else {
                return Err(failure("Incomplete staged entry"));
            };
            if entry != &format!("{record}\t{name}") {
                return Ok(false);
            }
        }
        Ok(fields.next().is_none())
    }
}

fn line(path: &Path) -> Result<String, ApiFailure> {
    let bytes = safe_fs::read(path, 64 << 10).map_err(super::unreadable)?;
    String::from_utf8(bytes)
        .map(|s| s.trim().to_owned())
        .map_err(|_| failure("Invalid Git metadata"))
}

impl Repo {
    pub(crate) fn links(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.worktrees
            .iter()
            .map(|(name, w)| (name.as_str(), w.path.as_path()))
    }

    /// The stash ref only names the newest entry. Import the full reflog
    /// and each independent checkout tip, including detached worktrees.
    pub(crate) fn tips(&self) -> BTreeMap<String, String> {
        let mut tips = BTreeMap::new();
        for (branch, oid) in &self.branches {
            tips.insert(format!("heads/{branch}"), oid.clone());
        }
        for (index, oid) in self.stashes.iter().enumerate() {
            tips.insert(format!("stashes/{index}"), oid.clone());
        }
        let mut detached = |name: String, c: &Checkout| {
            if !c.head_ref.starts_with("ref:")
                && let Some(oid) = &c.head
            {
                tips.insert(name, oid.clone());
            }
        };
        detached("detached/main".into(), &self.main);
        for (name, wt) in &self.worktrees {
            detached(format!("detached/worktrees/{name}"), &wt.checkout);
        }
        tips
    }

    pub(super) async fn matches(
        &self,
        git: &Git,
        dir: &Path,
        original: &Path,
        home: &Path,
    ) -> Result<bool, ApiFailure> {
        let read = Read {
            git,
            common: dir,
            dir,
        };
        if !read.matches(&self.main).await? {
            return Ok(false);
        }
        let lines = read
            .text(&[
                "for-each-ref",
                "--format=%(objectname) %(refname)",
                "refs/heads/",
                "refs/tags/",
                "refs/stash",
            ])
            .await?;
        let mut branches = BTreeMap::new();
        let mut tags = BTreeMap::new();
        let mut stash = false;
        for line in lines.lines() {
            let (oid, name) = line
                .split_once(' ')
                .ok_or_else(|| failure("Invalid Git ref"))?;
            if let Some(name) = name.strip_prefix("refs/heads/") {
                branches.insert(name.to_owned(), oid.to_owned());
            } else if let Some(name) = name.strip_prefix("refs/tags/") {
                tags.insert(name.to_owned(), oid.to_owned());
            } else if name == "refs/stash" {
                stash = true;
            }
        }
        if branches != self.branches || tags != self.tags {
            return Ok(false);
        }
        let stashes = if stash {
            read.text(&[
                "log",
                "-g",
                "--format=%H",
                "--no-notes",
                "--no-decorate",
                "refs/stash",
                "--",
            ])
            .await?
        } else {
            String::new()
        };
        if !stashes.split_whitespace().eq(&self.stashes) {
            return Ok(false);
        }
        let mut count = 0;
        let entries = match fs::read_dir(dir.join("worktrees")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(self.worktrees.is_empty());
            }
            result => result.map_err(super::unreadable)?,
        };
        for entry in entries {
            let entry = entry.map_err(super::unreadable)?;
            let path = entry.path();
            let Some(tree) = entry
                .file_name()
                .to_str()
                .and_then(|name| self.worktrees.get(name))
            else {
                return Ok(false);
            };
            let gitdir = PathBuf::from(line(&path.join("gitdir"))?);
            let location = gitdir
                .parent()
                .ok_or_else(|| failure("Invalid worktree location"))?;
            if location != tree.path
                && !matches!(
                    (location.strip_prefix(home), tree.path.strip_prefix(original)),
                    (Ok(now), Ok(before)) if now == before
                )
            {
                return Ok(false);
            }
            let linked = Read { dir: &path, ..read };
            if !linked.matches(&tree.checkout).await? {
                return Ok(false);
            }
            count += 1;
        }
        Ok(count == self.worktrees.len())
    }
}
