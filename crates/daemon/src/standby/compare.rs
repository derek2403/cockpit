//! Compare a home with HISTORY/copies/<id>/manifest.json. The manifest's
//! sibling files/ tree supplies the original bytes for semantic comparisons.
//! Never infer a deletion from a failed read.

mod repository;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, Metadata},
    io::{self, BufReader, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{
    changes::git::{Git, failure},
    routes::{ApiFailure, blocking},
    safe_fs,
    state::{Shared, Web},
};

/// Paths are relative to home, so both sides have the same keys.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, Deserialize)]
pub enum Part {
    Project(PathBuf),
    Chat(PathBuf),
    Codex,
    State(PathBuf),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Unchanged,
    Changed,
    Gone,
}

pub type Report = BTreeMap<Part, Change>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sides {
    Neither,
    Server,
    Mac,
    Both,
}

/// Missing on one side means a new item on the other. A deletion relative
/// to the common base is explicit, and counts even if both sides deleted it.
pub fn combine(mac: &Report, server: &Report) -> BTreeMap<Part, Sides> {
    let changed =
        |report: &Report, key: &Part| report.get(key).is_some_and(|c| *c != Change::Unchanged);
    mac.keys()
        .chain(server.keys())
        .map(|key| {
            let sides = match (changed(mac, key), changed(server, key)) {
                (false, false) => Sides::Neither,
                (false, true) => Sides::Server,
                (true, false) => Sides::Mac,
                (true, true) => Sides::Both,
            };
            (key.clone(), sides)
        })
        .collect()
}

#[derive(Clone, Deserialize)]
pub(crate) struct Manifest {
    #[serde(default)]
    pub id: String,
    /// Projects whose repository git finds broken. Never installed by themselves.
    #[serde(default)]
    pub unchecked: BTreeSet<PathBuf>,
    #[serde(default)]
    pub withheld: BTreeMap<PathBuf, serde_json::Value>,
    home: PathBuf,
    #[serde(default)]
    pub case_conflicts: BTreeSet<PathBuf>,
    pub files: BTreeMap<PathBuf, Entry>,
    pub projects: BTreeMap<PathBuf, BTreeMap<PathBuf, repository::Repo>>,
}

/// kind, mode, mtime in nanoseconds, size, digest or link target.
#[derive(Clone, Deserialize)]
pub(crate) struct Entry(pub char, pub u32, pub i64, pub u64, pub String);

const ROOTS: [&str; 3] = ["Developer", "Cockpit Worktrees", "Cockpit Returned"];
const STATE: &str = ".cockpit/state";
const CHATS: &str = ".claude/projects";
/// The rest of what Claude keeps and the copy carries, file by file like the state.
const CLAUDE: [&str; 3] = [CHATS, ".claude/plans", ".claude/file-history"];

type Repos = BTreeMap<PathBuf, BTreeSet<PathBuf>>;

/// Git needs the daemon's ordinary process and role guards. Neither the home
/// nor the saved copy is used as a state directory by the comparison.
pub async fn compare(state: &Shared, home: &Path, manifest: &Path) -> Result<Report, ApiFailure> {
    let path = manifest.to_owned();
    let (base, saved) = blocking(move || {
        let folder = path
            .parent()
            .ok_or(io::ErrorKind::InvalidInput)?
            .canonicalize()?;
        let file = regular(&folder.join(path.file_name().ok_or(io::ErrorKind::InvalidInput)?))?;
        Ok::<_, io::Error>((
            Arc::new(serde_json::from_reader(BufReader::new(file))?),
            folder.join("files"),
        ))
    })
    .await?
    .map_err(unreadable)?;
    Ok(
        for_web(&Web::Active(state.clone()), home, &base, &saved, None)
            .await?
            .0,
    )
}

impl Part {
    /// Whether an entry of a manifest belongs to this part, git's own files included.
    pub(crate) fn holds(&self, path: &Path) -> bool {
        match self {
            Part::Project(root) if root.components().count() < 2 => {
                path.parent() == Some(root) || path == root
            }
            Part::Project(p) | Part::Chat(p) | Part::State(p) => path.starts_with(p),
            Part::Codex => path.starts_with(".codex"),
        }
    }
}

/// Use the verified server manifest for projects. Running Git on an incoming
/// checkout could follow a copied gitdir file back to the live Mac.
pub(crate) fn copied(
    source: &Path,
    base: &Manifest,
    saved: &Path,
    server: &Manifest,
) -> Result<Report, ApiFailure> {
    let (mut report, _, _) =
        compare_files(source, base, saved, None, Some(server)).map_err(unreadable)?;
    for (part, change) in &mut report {
        if let Part::Project(root) = part
            && *change == Change::Unchanged
            && base.projects.get(root) != server.projects.get(root)
        {
            *change = Change::Changed;
        }
    }
    Ok(report)
}

/// A return reads the manifest once. Before an exchange, recheck just
/// that item, including its repositories, rather than every open project.
pub(crate) async fn for_web(
    state: &Web,
    home: &Path,
    base: &Arc<Manifest>,
    saved: &Path,
    only: Option<&Part>,
) -> Result<(Report, BTreeSet<PathBuf>), ApiFailure> {
    let home = home.canonicalize().map_err(unreadable)?;
    let root = home.clone();
    let (copy, saved, only) = (base.clone(), saved.to_owned(), only.cloned());
    let (mut report, repos, env) =
        blocking(move || compare_files(&root, &copy, &saved, only.as_ref(), None))
            .await?
            .map_err(unreadable)?;
    for (part, change) in &mut report {
        let Part::Project(project) = part else {
            continue;
        };
        if *change != Change::Unchanged {
            continue;
        }
        let expected = base.projects.get(project);
        let actual = repos.get(project);
        if !expected
            .into_iter()
            .flat_map(|m| m.keys())
            .eq(actual.into_iter().flatten())
        {
            *change = Change::Changed;
            continue;
        }
        for (dir, repo) in expected.into_iter().flatten() {
            let git = Git::for_web(state, &home)?;
            if !repo
                .matches(&git, &home.join(project).join(dir), &base.home, &home)
                .await?
            {
                *change = Change::Changed;
                break;
            }
        }
    }
    Ok((report, env))
}

fn unreadable(e: io::Error) -> ApiFailure {
    failure(format!("Cannot compare the standby copy: {e}"))
}

fn regular(path: &Path) -> io::Result<File> {
    let file = safe_fs::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

fn compare_files(
    home: &Path,
    base: &Manifest,
    saved: &Path,
    only: Option<&Part>,
    server: Option<&Manifest>,
) -> io::Result<(Report, Repos, BTreeSet<PathBuf>)> {
    let mut scan = Scan::new(home, base)?;
    let prefix = match only {
        Some(Part::Project(p) | Part::Chat(p) | Part::State(p)) => p.clone(),
        Some(Part::Codex) => PathBuf::from(".codex"),
        None => PathBuf::new(),
    };
    if only.is_some() {
        scan.walk(&prefix)?;
    } else {
        for root in ROOTS.into_iter().chain([".cockpit", ".claude", ".codex"]) {
            if server.is_none() || !ROOTS.contains(&root) {
                scan.walk(Path::new(root))?;
            }
        }
    }
    let env = scan
        .files
        .keys()
        .filter(|p| {
            p.file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case(".env"))
        })
        .cloned()
        .collect();
    let mut report = Report::new();
    for (path, entry) in base
        .files
        .range(prefix.clone()..)
        .take_while(|(k, _)| k.starts_with(&prefix))
    {
        let Some(part) = part(path, entry.0 == 'd') else {
            continue;
        };
        let current = scan.files.remove(path);
        if report.get(&part) == Some(&Change::Changed) {
            continue;
        }
        let change = if let Some(copy) = server
            && matches!(part, Part::Project(_))
        {
            match copy.files.get(path) {
                None => Change::Gone,
                Some(e) if entry.0 == e.0 && entry.4 == e.4 && runs(entry.1) == runs(e.1) => {
                    Change::Unchanged
                }
                _ => Change::Changed,
            }
        } else {
            match current {
                None => Change::Gone,
                Some(meta) if same(home, saved, path, entry, &meta)? => Change::Unchanged,
                Some(_) => Change::Changed,
            }
        };
        // A part is gone only when every one of its entries is gone.
        report
            .entry(part)
            .and_modify(|prior| {
                if *prior != change {
                    *prior = Change::Changed;
                }
            })
            .or_insert(change);
    }
    for (path, meta) in scan.files {
        if server.is_none() && base.withheld.contains_key(&path) {
            continue; // A whole wallet file, which no copy holds.
        }
        if let Some(key) = part(&path, meta.is_dir()) {
            report.insert(key, Change::Changed);
        }
    }
    if let Some(copy) = server {
        for (path, entry) in &copy.files {
            if !base.files.contains_key(path)
                && let Some(key @ Part::Project(_)) = part(path, entry.0 == 'd')
            {
                report.insert(key, Change::Changed);
            }
        }
    }
    Ok((report, scan.repos, env))
}

// Use the same copy boundaries as deploy/standby/rules.py. Git's object
// storage and ref packing can change completely without changing the project.
fn part(path: &Path, directory: bool) -> Option<Part> {
    let name = path.file_name()?.to_str()?;
    if name == ".DS_Store" {
        return None;
    }
    if let Ok(rest) = path.strip_prefix(STATE) {
        let first = rest.iter().next()?.to_str()?;
        return (!directory
            && !name.ends_with(".lock")
            && !first.starts_with("brain-mcp")
            && !matches!(
                first,
                "devices.json"
                    | "push.json"
                    | "push-key.json"
                    | "awake.json"
                    | "wake.json"
                    | "previews.json"
                    | "usage.json"
                    | "source"
            ))
        .then(|| Part::State(path.to_owned()));
    }
    if CLAUDE.iter().any(|folder| path.starts_with(folder)) {
        let part = if path.starts_with(CHATS) && name.ends_with(".jsonl") {
            Part::Chat
        } else {
            Part::State
        };
        return (!directory && !name.ends_with(".lock")).then(|| part(path.to_owned()));
    }
    if let Ok(rest) = path.strip_prefix(".codex") {
        return (!directory && !name.ends_with(".lock") && codex(rest)).then_some(Part::Codex);
    }
    let mut pieces = path.iter();
    let root = pieces.next()?.to_str()?;
    if !ROOTS.contains(&root) {
        return None;
    }
    let first = pieces.next()?;
    if directory && pieces.next().is_some() {
        return None;
    }
    if !directory && (repository::internal(path) || wallet_name(name)) {
        return None;
    }
    let mut project = PathBuf::from(root);
    if directory || path.components().count() > 2 {
        project.push(first);
    }
    Some(Part::Project(project))
}

/// Whether a file can be executed, the only part of a mode that git records.
fn runs(mode: u32) -> bool {
    mode & 0o111 != 0
}

fn wallet_name(name: &str) -> bool {
    name.ends_with(".json")
        && (name.starts_with("share-p")
            || (name.starts_with("keyshare") && !name.ends_with(".example.json")))
}

fn codex(rest: &Path) -> bool {
    matches!(
        rest.iter().next().and_then(|s| s.to_str()),
        Some(
            "sessions"
                | "archived_sessions"
                | "session_index.jsonl"
                | "config.toml"
                | "state_5.sqlite"
                | "thread_history_1.sqlite"
                | "queue_1.sqlite"
                | "goals_1.sqlite"
                | "memories_1.sqlite"
                | "turn_metadata_1.sqlite"
        )
    )
}

struct Scan<'a> {
    home: &'a Path,
    skip: BTreeSet<PathBuf>,
    worktrees: BTreeSet<PathBuf>,
    files: BTreeMap<PathBuf, Metadata>,
    repos: Repos,
}

impl<'a> Scan<'a> {
    fn new(home: &'a Path, base: &Manifest) -> io::Result<Self> {
        #[derive(Deserialize)]
        struct Settings {
            #[serde(default)]
            skip: BTreeSet<PathBuf>,
        }
        let skip = match regular(&home.join(".cockpit/standby/settings.json")) {
            Ok(file) => serde_json::from_reader::<_, Settings>(file)?.skip,
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
            Err(e) => return Err(e),
        };
        // Worktrees can be inside an otherwise excluded build folder.
        let worktrees = base
            .files
            .iter()
            .filter(|(p, e)| e.0 == 'f' && p.ends_with(".git"))
            .filter_map(|(p, _)| p.parent().map(Path::to_owned))
            .collect();
        Ok(Self {
            home,
            skip,
            worktrees,
            files: BTreeMap::new(),
            repos: BTreeMap::new(),
        })
    }

    fn walk(&mut self, rel: &Path) -> io::Result<()> {
        let path = self.home.join(rel);
        let meta = match path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        if !meta.is_dir() && !meta.is_file() && !meta.is_symlink() {
            return Ok(());
        }
        if meta.is_dir() {
            if rel.iter().any(|s| s == ".git")
                && path.join("HEAD").is_file()
                && path.join("objects").is_dir()
            {
                let project: PathBuf = rel.iter().take(2).collect();
                self.repos
                    .entry(project)
                    .or_default()
                    .insert(rel.iter().skip(2).collect());
            }
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let child = rel.join(entry.file_name());
                if self.include(&child, entry.file_type()?.is_dir()) {
                    self.walk(&child)?;
                }
            }
        }
        if part(rel, meta.is_dir()).is_some() {
            self.files.insert(rel.to_owned(), meta);
        }
        Ok(())
    }

    fn include(&self, path: &Path, dir: bool) -> bool {
        if path.starts_with(".claude") {
            return CLAUDE.iter().any(|folder| path.starts_with(folder));
        }
        if path.starts_with(".cockpit") {
            return path.starts_with(STATE);
        }
        if let Ok(rest) = path.strip_prefix(".codex") {
            return codex(rest);
        }
        if repository::internal(path) {
            return false;
        }
        // A link in place of a build folder is left out like the folder.
        let build = |p: &Path| {
            matches!(
                p.file_name().and_then(|n| n.to_str()),
                Some("target" | "node_modules" | ".next" | ".venv" | "__pycache__")
            )
        };
        let link = || {
            (build(path) || self.skip.contains(path))
                && self
                    .home
                    .join(path)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_symlink())
        };
        let folders = if dir || link() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        let excluded = folders.ancestors().find(|p| {
            p.file_name().is_some_and(|n| n == ".git") || self.skip.contains(*p) || build(p)
        });
        // Traverse only the route to a hidden checkout and its own files.
        // Once inside it, nested build folders are excluded again.
        excluded.is_none_or(|folder| {
            folder.ends_with(".git")
                || self
                    .worktrees
                    .iter()
                    .any(|w| w.starts_with(folder) && (w.starts_with(path) || path.starts_with(w)))
        })
    }
}

pub(crate) fn same(
    home: &Path,
    saved: &Path,
    rel: &Path,
    entry: &Entry,
    meta: &Metadata,
) -> io::Result<bool> {
    let Entry(kind, mode, mtime, size, digest) = entry;
    let path = home.join(rel);
    match kind {
        'd' => return Ok(meta.is_dir()),
        'l' => return Ok(meta.is_symlink() && fs::read_link(path)? == Path::new(digest)),
        'f' if meta.is_file() => {
            if ROOTS.iter().any(|root| rel.starts_with(root)) && runs(meta.mode()) != runs(*mode) {
                return Ok(false);
            }
        }
        _ => return Ok(false),
    }
    let modified = |m: &Metadata| m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128;
    let mut time = modified(meta);
    if rel.starts_with(".codex") && rel.extension().is_some_and(|e| e == "sqlite") {
        // The copy records the later of the database and nonempty WAL
        // timestamps. An uncheckpointed write can leave the main file intact.
        match path.with_extension("sqlite-wal").symlink_metadata() {
            Ok(wal) if wal.is_file() && wal.len() > 0 => {
                if modified(&wal) > i128::from(*mtime) {
                    return Ok(false);
                }
                time = time.max(modified(&wal));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // The copy has the size of the whole database. After a crash its
        // newest pages are only in the WAL, and this file is shorter.
        if time == i128::from(*mtime) {
            return Ok(true);
        }
    }
    if meta.len() == *size && time == i128::from(*mtime) {
        return Ok(true);
    }
    if rel.starts_with(STATE) && rel.extension().is_some_and(|e| e == "json") {
        let read = |path: &Path| -> io::Result<serde_json::Value> {
            Ok(serde_json::from_reader(BufReader::new(regular(path)?))?)
        };
        return Ok(read(&path)? == read(&saved.join(rel))?);
    }
    if meta.len() < *size
        && (rel.starts_with(CHATS) || rel.starts_with(".codex/sessions"))
        && rel.extension().is_some_and(|e| e == "jsonl")
    {
        return only_cut(regular(&path)?, regular(&saved.join(rel))?);
    }
    if meta.len() != *size {
        return Ok(false);
    }
    let mut hash = Sha256::new();
    io::copy(&mut regular(&path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()) == *digest)
}

// A takeover only drops an unterminated suffix. A deletion of even one
// complete line or any edit before the cut is a real change.
fn only_cut(mut current: File, mut original: File) -> io::Result<bool> {
    let mut buf = [0; 8192];
    let mut saved = [0; 8192];
    let mut boundary = true;
    loop {
        let n = current.read(&mut buf)?;
        if n == 0 {
            break;
        }
        original.read_exact(&mut saved[..n])?;
        if buf[..n] != saved[..n] {
            return Ok(false);
        }
        boundary = buf[n - 1] == b'\n';
    }
    if !boundary {
        return Ok(false);
    }
    loop {
        let n = original.read(&mut buf)?;
        if n == 0 {
            return Ok(true);
        }
        if buf[..n].contains(&b'\n') {
            return Ok(false);
        }
    }
}
