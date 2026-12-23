//! Project folders under `WATCH_ROOT` and their Claude Code history directories.

use std::{
    collections::HashSet,
    fs,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use protocol::FolderInfo;
use uuid::Uuid;

use crate::{
    live::{self, LiveSession},
    state::{AppState, millis},
};

/// The CLI cuts longer directory names here and appends a hash.
const MAX_ENCODED: usize = 200;

/// Turns a client-supplied folder name into a path, or `None` unless it names a visible
/// directory directly inside `root` (which is canonical). Symlinks are refused.
pub fn resolve(root: &Path, name: &str) -> Option<PathBuf> {
    let mut parts = Path::new(name).components();
    let (Some(Component::Normal(only)), None) = (parts.next(), parts.next()) else {
        return None;
    };
    if only != name || name.starts_with('.') || name.contains('\0') {
        return None;
    }
    let path = root.join(only);
    (path.canonicalize().ok()? == path && path.is_dir()).then_some(path)
}

/// The CLI's name for a project's history directory: each UTF-16 unit that is not an
/// ASCII letter or digit becomes a dash.
pub fn encode(path: &Path) -> String {
    path.to_string_lossy()
        .encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(b) if b.is_ascii_alphanumeric() => b as char,
            _ => '-',
        })
        .collect()
}

pub struct SessionFile {
    pub id: Uuid,
    pub path: PathBuf,
    pub modified: SystemTime,
}

/// Names of all folders, unsorted.
pub fn names(root: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect()
}

/// Transcripts that belong to `folder`, unsorted. Different paths can encode to the same
/// directory, so the working directory a session began in decides.
pub fn session_files(state: &AppState, folder: &Path) -> Vec<SessionFile> {
    history_dirs(&state.config.projects_dir(), folder)
        .iter()
        .filter_map(|dir| fs::read_dir(dir).ok())
        .flat_map(Iterator::flatten)
        .filter_map(|entry| {
            let path = entry.path();
            let id = session_id_of(&path)?;
            let meta = entry.metadata().ok().filter(fs::Metadata::is_file)?;
            state
                .transcripts
                .began_in(&path, meta.ino(), folder)
                .then_some(SessionFile {
                    id,
                    modified: meta.modified().ok()?,
                    path,
                })
        })
        .collect()
}

/// The folder whose session list shows `transcript`. Blocking.
pub fn owner_of(state: &AppState, transcript: &Path) -> Option<String> {
    let dir = transcript.parent()?;
    let inode = transcript.metadata().ok()?.ino();
    let projects = state.config.projects_dir();
    names(&state.config.watch_root).into_iter().find(|name| {
        let folder = state.config.watch_root.join(name);
        history_dirs(&projects, &folder).iter().any(|d| d == dir)
            && state.transcripts.began_in(transcript, inode, &folder)
    })
}

fn history_dirs(projects: &Path, folder: &Path) -> Vec<PathBuf> {
    let encoded = encode(folder);
    if encoded.len() <= MAX_ENCODED {
        return vec![projects.join(encoded)];
    }
    let prefix = format!("{}-", &encoded[..MAX_ENCODED]);
    let Ok(entries) = fs::read_dir(projects) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(&prefix))
        })
        .map(|e| e.path())
        .collect()
}

/// The id of `<uuid>.jsonl`; `None` for any other file.
pub fn session_id_of(path: &Path) -> Option<Uuid> {
    if path.extension()? != "jsonl" {
        return None;
    }
    parse_session_id(path.file_stem()?.to_str()?)
}

/// Accepts the plain lowercase hyphenated form only, which is safe as a file name.
pub fn parse_session_id(raw: &str) -> Option<Uuid> {
    Uuid::parse_str(raw).ok().filter(|id| id.to_string() == raw)
}

/// The most recently written transcript of a session, in whichever project it is.
pub fn find_transcript(projects: &Path, id: Uuid) -> Option<PathBuf> {
    let file = format!("{id}.jsonl");
    fs::read_dir(projects)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join(&file))
        .filter_map(|path| {
            let meta = path.metadata().ok().filter(fs::Metadata::is_file)?;
            Some((meta.modified().ok()?, path))
        })
        .max()
        .map(|(_, path)| path)
}

/// Every folder with its badges, most recently active first. Blocking.
pub fn list(state: &AppState) -> Vec<FolderInfo> {
    let snapshot = Snapshot::take(state);
    let mut folders: Vec<FolderInfo> = names(&state.config.watch_root)
        .into_iter()
        .map(|name| snapshot.describe(state, name))
        .collect();
    folders.sort_by(|a, b| {
        b.last_activity_ms
            .cmp(&a.last_activity_ms)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    folders
}

/// One folder with its badges. Blocking.
pub fn describe(state: &AppState, name: String) -> FolderInfo {
    Snapshot::take(state).describe(state, name)
}

/// What is running right now.
struct Snapshot {
    live: Vec<LiveSession>,
    active: HashSet<String>,
}

impl Snapshot {
    fn take(state: &AppState) -> Self {
        Self {
            live: live::list(
                &state.config.live_sessions_dir(),
                &state.runner.process_groups(),
            ),
            active: state.runner.active_folders(),
        }
    }

    fn describe(&self, state: &AppState, name: String) -> FolderInfo {
        let path = state.config.watch_root.join(&name);
        let sessions = session_files(state, &path);
        FolderInfo {
            session_count: sessions.len() as u32,
            last_activity_ms: sessions.iter().map(|s| millis(s.modified)).max(),
            running: self.active.contains(&name) || busy_in(&self.live, &path),
            git_branch: git_branch(&path),
            trusted: state.trust.is_trusted(&path),
            path: path.to_string_lossy().into_owned(),
            name,
        }
    }
}

fn busy_in(live: &[LiveSession], folder: &Path) -> bool {
    live.iter().any(|s| s.is_busy() && s.is_in(folder))
}

/// The checked-out branch, or a short commit id when HEAD is detached.
fn git_branch(folder: &Path) -> Option<String> {
    let dot_git = folder.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        // Worktrees and submodules have a file pointing at the real directory.
        folder.join(read_small(&dot_git)?.trim().strip_prefix("gitdir:")?.trim())
    };
    let head = read_small(&git_dir.join("HEAD"))?;
    let head = head.trim();
    match head.strip_prefix("ref:") {
        // Reftable repositories keep a dummy HEAD.
        Some(reference) => reference
            .trim()
            .strip_prefix("refs/heads/")
            .filter(|branch| *branch != ".invalid")
            .map(str::to_owned),
        None => (head.len() >= 40 && head.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| head[..7].to_owned()),
    }
}

fn read_small(path: &Path) -> Option<String> {
    if !path.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    fs::File::open(path)
        .ok()?
        .take(4096)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_matches_the_cli() {
        assert_eq!(
            encode(Path::new("/Users/derek/Developer/liew_qijian")),
            "-Users-derek-Developer-liew-qijian"
        );
        assert_eq!(encode(Path::new("/a/b.c d-é😀")), "-a-b-c-d----");
    }

    #[test]
    fn only_plain_children_resolve() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("root");
        fs::create_dir_all(root.join("app/nested")).unwrap();
        fs::create_dir(root.join(".hidden")).unwrap();
        fs::create_dir(tmp.path().join("outside")).unwrap();
        fs::write(root.join("file.log"), "").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("outside"), root.join("escape")).unwrap();
        assert_eq!(resolve(&root, "app"), Some(root.join("app")));
        for bad in [
            "",
            ".",
            "..",
            "../outside",
            "app/..",
            "app/nested",
            "app/",
            "./app",
            "/",
            "/etc",
            ".hidden",
            "file.log",
            "escape",
            "missing",
            "app\0",
        ] {
            assert_eq!(resolve(&root, bad), None, "{bad:?}");
        }
        assert_eq!(names(&root), ["app"]);
    }

    #[test]
    fn branches_without_git() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let tree = tmp.path().join("tree");
        fs::create_dir_all(repo.join(".git/worktrees/tree")).unwrap();
        fs::create_dir(&tree).unwrap();
        assert_eq!(git_branch(&repo), None);
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/x\n").unwrap();
        assert_eq!(git_branch(&repo).as_deref(), Some("feat/x"));
        fs::write(repo.join(".git/HEAD"), format!("{}\n", "ab".repeat(20))).unwrap();
        assert_eq!(git_branch(&repo).as_deref(), Some("abababa"));
        fs::write(tree.join(".git"), "gitdir: ../repo/.git/worktrees/tree\n").unwrap();
        fs::write(
            repo.join(".git/worktrees/tree/HEAD"),
            "ref: refs/heads/wt\n",
        )
        .unwrap();
        assert_eq!(git_branch(&tree).as_deref(), Some("wt"));
        assert_eq!(git_branch(tmp.path()), None);
    }

    #[test]
    fn session_ids() {
        assert!(parse_session_id("2b1f7c3e-0c5e-4d83-9f0a-6a5b1d1c9e10").is_some());
        for bad in [
            "",
            "..",
            "2B1F7C3E-0c5e-4d83-9f0a-6a5b1d1c9e10",
            "2b1f7c3e0c5e4d839f0a6a5b1d1c9e10",
        ] {
            assert!(parse_session_id(bad).is_none());
        }
    }
}
