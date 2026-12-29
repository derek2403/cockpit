//! Prepare in a private directory on the Mac. The old inode takes the
//! staged inode's place and stays outside every copied project root.
use super::*;
use crate::{
    safe_fs,
    standby::compare::{Entry, Manifest},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::MetadataExt,
    sync::Arc,
};

pub(super) fn label(part: &Part) -> String {
    match part {
        Part::Codex => "Codex data".into(),
        Part::Project(p) | Part::Chat(p) | Part::State(p) => p.display().to_string(),
    }
}
pub(super) struct Snapshot {
    pub id: String,
    pub base: Arc<Manifest>,
    pub server: Arc<Manifest>,
    local: BTreeMap<PathBuf, u64>,
    /// Left out of copies by the user's settings.
    skip: BTreeSet<PathBuf>,
    /// Linked checkouts inside build folders, which copies hold nevertheless.
    trees: BTreeSet<PathBuf>,
}
pub(super) fn is_env(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    // As in rules.py: copies hold these without their wallet keys.
    (name.starts_with(".env") || name.ends_with(".env") || name == ".dev.vars")
        && ![".example", ".sample", ".template"]
            .iter()
            .any(|end| name.ends_with(end))
}

/// What git runs or takes programs from. The Mac's own stays, so that nothing written on the
/// server is run by the next git command here.
fn runs(path: &Path) -> bool {
    let inside: Vec<_> = path.iter().skip_while(|n| *n != ".git").skip(1).collect();
    // A branch may be called config or hooks.
    if inside.iter().any(|n| *n == "refs" || *n == "logs") {
        return false;
    }
    inside.iter().any(|n| *n == "hooks")
        || inside
            .last()
            .is_some_and(|n| *n == "config" || *n == "config.worktree")
}

pub(super) fn excluded(path: &Path) -> bool {
    path.iter().take_while(|n| *n != ".git").any(|n| {
        matches!(
            n.to_str(),
            Some("target" | "node_modules" | ".next" | ".venv" | "__pycache__")
        )
    })
}

impl Snapshot {
    pub fn load(root: &Path, home: &Path) -> Result<Self, ApiFailure> {
        let read = |name: &str| {
            read_json::<Manifest>(&root.join(name).join("manifest.json"))
                .map_err(failed)?
                .ok_or_else(internal)
        };
        let server = read("final")?;
        let base = read("base")?;
        #[derive(Deserialize, Default)]
        struct Settings {
            #[serde(default)]
            skip: BTreeSet<PathBuf>,
        }
        let skip = read_json::<Settings>(&home.join(".cockpit/standby/settings.json"))
            .map_err(failed)?
            .unwrap_or_default()
            .skip;
        let trees = server
            .files
            .iter()
            .chain(&base.files)
            .filter(|(p, e)| e.0 == 'f' && p.ends_with(".git"))
            .filter_map(|(p, _)| p.parent())
            .filter(|p| excluded(p) || skip.iter().any(|s| p.starts_with(s)))
            .map(Path::to_owned)
            .collect();
        let local = read_json(&root.join("local.json"))
            .map_err(failed)?
            .ok_or_else(internal)?;
        Ok(Self {
            id: server.id.clone(),
            base: Arc::new(base),
            server: Arc::new(server),
            local,
            skip,
            trees,
        })
    }

    pub fn use_mac_sizes(&mut self) -> Result<(), ApiFailure> {
        let base = Arc::get_mut(&mut self.base).ok_or_else(internal)?;
        let server = Arc::get_mut(&mut self.server).ok_or_else(internal)?;
        for (path, size) in &self.local {
            for files in [&mut base.files, &mut server.files] {
                if let Some(entry) = files.get_mut(path) {
                    entry.3 = *size;
                }
            }
        }
        Ok(())
    }

    /// An earlier return was given up with Continue here after it had
    /// installed some parts. Both sides went on from that copy, not from the
    /// one the server had started with.
    pub fn rebase(&mut self, saved: &Path, installed: &[(Part, PathBuf)]) -> io::Result<()> {
        let base = Arc::get_mut(&mut self.base).ok_or(io::ErrorKind::InvalidData)?;
        let mut read = BTreeMap::new();
        for (part, copy) in installed {
            if !read.contains_key(copy) {
                read.insert(copy, read_json::<Manifest>(&copy.join("manifest.json"))?);
            }
            let Some(last) = &read[copy] else {
                continue; // Tidied up. The older base only finds more conflicts.
            };
            base.files.retain(|path, _| !part.holds(path));
            for (path, entry) in last.files.iter().filter(|(path, _)| part.holds(path)) {
                base.files.insert(path.clone(), entry.clone());
                // The content is only needed where it is compared by meaning.
                if entry.0 == 'f' && !matches!(part, Part::Project(_)) {
                    let mut parent = saved.to_owned();
                    for name in path.parent().unwrap() {
                        parent.push(name);
                        match safe_fs::create_dir(&parent) {
                            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                            other => other?,
                        }
                    }
                    let target = saved.join(path);
                    if inode(&target)?.is_some() {
                        safe_fs::remove_file(&target)?;
                    }
                    clone_to(&copy.join("files").join(path), &target)?;
                }
            }
            if let Part::Project(root) = part {
                base.projects.remove(root);
                if let Some(repos) = last.projects.get(root) {
                    base.projects.insert(root.clone(), repos.clone());
                }
            }
        }
        Ok(())
    }

    /// What a copy never holds, so an install leaves the Mac's alone.
    fn left_out(&self, path: &Path) -> bool {
        let tree = self
            .trees
            .iter()
            .filter(|tree| path.starts_with(tree))
            .max_by_key(|tree| tree.components().count());
        match tree {
            Some(tree) => excluded(path.strip_prefix(tree).unwrap()),
            None => {
                !self.trees.iter().any(|tree| tree.starts_with(path))
                    && (excluded(path) || self.skip.iter().any(|s| path.starts_with(s)))
            }
        }
    }

    /// The transfer keeps checkouts from build folders in a place of their own.
    fn arrived(&self, source: &Path, path: &Path) -> PathBuf {
        if excluded(path) {
            source.with_file_name("linked").join(path)
        } else {
            source.join(path)
        }
    }

    pub fn supported(&self, part: &Part) -> bool {
        if let Part::Project(root) = part {
            // Never replace a root shared by several projects or overwrite
            // private values removed by the copy engine. A broken repository
            // is for the user to look at.
            return root.components().count() > 1
                && !self.server.unchecked.contains(root)
                && !self
                    .base
                    .withheld
                    .keys()
                    .chain(self.server.withheld.keys())
                    .any(|p| {
                        p.starts_with(root) && !self.local.contains_key(p) && !self.absent(p)
                    });
        }
        true
    }

    /// A file that was left out of the copy as a whole, such as a wallet. The server never had
    /// it, and an install does not touch what is in neither copy.
    fn absent(&self, path: &Path) -> bool {
        self.base.withheld.contains_key(path)
            && !self.base.files.contains_key(path)
            && !self.server.files.contains_key(path)
    }

    pub async fn prepare(
        self: &Arc<Self>,
        home: &Path,
        source: &Path,
        part: &Part,
    ) -> Result<Vec<Exchange>, ApiFailure> {
        let snapshot = self.clone();
        let (home, source, part) = (home.to_owned(), source.to_owned(), part.clone());
        blocking(move || snapshot.stage(&home, &source, &part))
            .await?
            .map_err(failed)
    }

    pub(super) fn stage(
        &self,
        home: &Path,
        source: &Path,
        part: &Part,
    ) -> io::Result<Vec<Exchange>> {
        let mut roots = BTreeSet::new();
        match part {
            Part::Codex => {
                // Bring logs and matching databases together, before any Codex
                // process starts. Sign-ins and all other local files stay put.
                for p in self.base.files.keys().chain(self.server.files.keys()) {
                    if p.starts_with(".codex") && p.components().count() == 2 {
                        roots.insert(p.clone());
                        if p.extension().is_some_and(|ext| ext == "sqlite") {
                            for suffix in ["sqlite-wal", "sqlite-shm", "sqlite-journal"] {
                                roots.insert(p.with_extension(suffix));
                            }
                        }
                    }
                }
            }
            Part::Project(p) | Part::State(p) | Part::Chat(p) => {
                roots.insert(p.clone());
            }
        }
        let mut swaps = vec![];
        for rel in roots {
            if self.local.contains_key(&rel) || is_env(&rel) && inode(&home.join(&rel))?.is_some() {
                continue;
            }
            if !rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
                || rel.components().count() < 2
            {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let path = home.join(&rel);
            let before = inode(&path)?;
            let stage = source.parent().unwrap().join(Uuid::new_v4().to_string());
            let project = matches!(part,Part::Project(root) if root==&rel);
            if self.server.files.contains_key(&rel) {
                let from = if project && before.is_some() {
                    &path
                } else {
                    &source.join(&rel)
                };
                clone_to(from, &stage)?;
                if project && stage.symlink_metadata()?.is_dir() {
                    self.overlay(&stage, source, &rel)?;
                }
                for (p, entry) in self
                    .server
                    .files
                    .range(rel.clone()..)
                    .take_while(|(p, _)| p.starts_with(&rel))
                {
                    if (self.left_out(p)
                        || is_env(p)
                        || project && before.is_some() && runs(p)
                        || p.ends_with(".DS_Store")
                        || self.local.contains_key(p))
                        && matches!(part, Part::Project(_))
                    {
                        continue;
                    }
                    let rest = p.strip_prefix(&rel).unwrap();
                    let target = if rest.as_os_str().is_empty() {
                        stage.clone()
                    } else {
                        stage.join(rest)
                    };
                    verify(&target, entry)?;
                }
            } else if before.is_some() && project {
                // Moving a deleted project away must not remove local build trees.
                clone_to(&path, &stage)?;
                self.overlay(&stage, source, &rel)?;
                if fs::read_dir(&stage)?.next().is_none() {
                    safe_fs::remove_dir(&stage)?;
                }
            }
            let after = inode(&stage)?;
            if after != before {
                swaps.push(Exchange {
                    rel,
                    stage,
                    before,
                    after,
                });
            }
        }
        Ok(swaps)
    }

    // Prune only copied entries in the private clone. In particular, never
    // follow links or clear a folder that holds local build products.
    fn overlay(&self, stage: &Path, source: &Path, rel: &Path) -> io::Result<()> {
        for item in fs::read_dir(stage)? {
            let item = item?;
            let p = rel.join(item.file_name());
            if self.left_out(&p)
                || is_env(&p)
                || runs(&p) && !item.file_type()?.is_dir()
                || item.file_name() == ".DS_Store"
                || self.local.contains_key(&p)
            {
                continue;
            }
            let target = item.path();
            if item.file_type()?.is_dir() {
                self.overlay(&target, source, &p)?;
                let wanted = self.server.files.get(&p).map(|e| e.0);
                if wanted.is_some_and(|kind| kind != 'd') {
                    // Only build products are left in this clone. The folder
                    // itself stays whole in the backup of the project.
                    fs::remove_dir_all(&target)?;
                } else if wanted.is_none() {
                    match safe_fs::remove_dir(&target) {
                        Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => (),
                        result => result?,
                    }
                }
            } else if self.base.files.contains_key(&p)
                || self.server.files.contains_key(&p)
                || p.iter().any(|n| n == ".git")
            {
                // Leave matching clone entries intact, including Mac ACLs.
                if !self
                    .server
                    .files
                    .get(&p)
                    .is_some_and(|entry| verify(&target, entry).is_ok())
                {
                    safe_fs::remove_file(&target)?;
                }
            }
        }
        for (p, entry) in self
            .server
            .files
            .range(rel.to_owned()..)
            .take_while(|(p, _)| p.starts_with(rel))
        {
            if p.parent() != Some(rel)
                || self.left_out(p)
                || runs(p) && entry.0 != 'd' && p.iter().any(|name| name == "hooks")
                || p.ends_with(".DS_Store")
                || self.local.contains_key(p)
            {
                continue;
            }
            let dest = stage.join(p.file_name().unwrap());
            if inode(&dest)?.is_some() {
                continue;
            }
            if entry.0 == 'd' {
                safe_fs::create_dir(&dest)?;
                self.overlay(&dest, source, p)?;
            } else {
                clone_to(&self.arrived(source, p), &dest)?;
            }
        }
        Ok(())
    }
}

pub(super) fn clone_to(from: &Path, to: &Path) -> io::Result<()> {
    let name = to
        .file_name()
        .unwrap()
        .to_str()
        .ok_or(io::ErrorKind::InvalidData)?;
    let got = safe_fs::copy_to_free(from, to.parent().unwrap(), |n| {
        if n == 1 {
            name.to_owned()
        } else {
            String::new()
        }
    })?;
    if got != name {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    Ok(())
}

fn verify(path: &Path, e: &Entry) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    let ok = match e.0 {
        'd' => meta.is_dir(),
        'l' => meta.is_symlink() && fs::read_link(path)? == Path::new(&e.4),
        'f' if meta.is_file() && meta.len() == e.3 && meta.mode() & 0o777 == e.1 => {
            let mut hash = Sha256::new();
            io::copy(&mut safe_fs::open(path)?, &mut hash)?;
            format!("{:x}", hash.finalize()) == e.4
        }
        _ => false,
    };
    if !ok {
        return Err(io::Error::other(format!(
            "Cannot verify {}",
            path.display()
        )));
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
pub(super) struct Exchange {
    pub rel: PathBuf,
    pub stage: PathBuf,
    pub before: Option<u64>,
    after: Option<u64>,
}

pub(super) fn inode(path: &Path) -> io::Result<Option<u64>> {
    match path.symlink_metadata() {
        Ok(m) => Ok(Some(m.ino())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

impl Exchange {
    pub fn publish(rel: PathBuf, stage: PathBuf) -> io::Result<Self> {
        let after = Some(stage.symlink_metadata()?.ino());
        Ok(Self {
            rel,
            stage,
            before: None,
            after,
        })
    }

    pub fn applied(&self, home: &Path) -> bool {
        inode(&home.join(&self.rel)).is_ok_and(|i| i == self.after)
            && inode(&self.stage).is_ok_and(|i| i == self.before)
    }
    fn apply(&self, home: &Path) -> io::Result<()> {
        if self.applied(home) {
            return Ok(());
        }
        let path = home.join(&self.rel);
        if inode(&path)? != self.before || inode(&self.stage)? != self.after {
            return Err(io::Error::other("Files changed during exchange"));
        }
        match (self.before, self.after) {
            (Some(_), Some(_)) => safe_fs::swap(&self.stage, &path),
            (Some(_), None) => safe_fs::move_to(&path, &self.stage),
            (None, Some(_)) => {
                let mut parent = home.to_owned();
                for name in self.rel.parent().unwrap() {
                    parent.push(name);
                    match safe_fs::create_dir(&parent) {
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                        other => other?,
                    }
                }
                safe_fs::move_to(&self.stage, &path)
            }
            _ => Ok(()),
        }
    }
}

/// The folders in the output of `lsof -d cwd -Fn0`. On macOS a path follows
/// the descriptor on one line, on Linux it begins a line of its own.
fn folders(out: &str) -> impl Iterator<Item = &str> {
    out.split('\0')
        .filter_map(|field| field.strip_prefix('\n').unwrap_or(field).strip_prefix('n'))
}

pub(super) async fn idle(state: &Web, home: &Path, part: &Part) -> Result<(), ApiFailure> {
    if matches!(part, Part::Project(_) | Part::Codex) {
        let root = match part {
            Part::Project(p) => Some(home.join(p)),
            _ => None,
        };
        let state = state.clone();
        if blocking(move || crate::codex::writers::open_in(&state.config, root.as_deref()))
            .await?
            .map_err(failed)?
        {
            return Err(refuse("Close the open Codex chats on the Mac and resume."));
        }
    }
    if let Part::Project(root) = part {
        let project = home.join(root);
        let sessions = state.config.claude_dir.join("sessions");
        blocking(move || {
            let mut cmd = std::process::Command::new(if cfg!(target_os = "macos") {
                "/usr/sbin/lsof"
            } else {
                "lsof"
            });
            for key in scrubbed_env() {
                cmd.env_remove(key);
            }
            let out = cmd
                .args(["-nP", "-d", "cwd", "-Fn0"])
                .output()
                .map_err(failed)?;
            if !out.status.success() {
                return Err(refuse("Cannot check open terminals."));
            }
            let busy = folders(&String::from_utf8_lossy(&out.stdout))
                .any(|p| Path::new(p).starts_with(&project));
            if busy
                || crate::live::list(&sessions, &[])
                    .iter()
                    .any(|s| Path::new(&s.cwd).starts_with(&project))
            {
                return Err(refuse(format!(
                    "Close terminals, commands and chats in {} and resume.",
                    project.display()
                )));
            }
            Ok(())
        })
        .await??;
    }
    Ok(())
}

pub(super) async fn finish(
    state: &Web,
    home: &Path,
    changes: &[Exchange],
) -> Result<(), ApiFailure> {
    let _guard = state.return_guard().await?;
    for change in changes {
        if !change
            .stage
            .starts_with(home.join(".cockpit/standby/incoming"))
            || !change
                .rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            || change
                .stage
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(refuse("Invalid paths in the return journal."));
        }
        change.apply(home).map_err(failed)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn open_folders_are_found_in_the_output_of_both_systems() {
        for out in [
            "p7\0\nfcwd\0n/home/app\0\np9\0\nfcwd\0n/\0\n",
            "p7\0\nn/home/app\0\np9\0\nn/\0\n",
        ] {
            assert_eq!(super::folders(out).collect::<Vec<_>>(), ["/home/app", "/"]);
        }
    }
}
