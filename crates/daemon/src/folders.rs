//! The open folders and their Claude Code history directories.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::SystemTime,
};

use protocol::{Agent, FolderInfo};
use uuid::Uuid;

use crate::{
    live::{self, LiveSession},
    opened::Folder,
    state::{AppState, millis},
};

/// The CLI cuts longer directory names here and appends a hash.
const MAX_ENCODED: usize = 200;

/// The name of a folder without its parents.
pub fn last_part(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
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

/// The open folder whose session list shows `transcript`. Blocking.
pub fn owner_of(state: &AppState, transcript: &Path) -> Option<String> {
    let folders = state.opened.usable();
    let owner = folders
        .into_iter()
        .find(|folder| lists(state, &folder.path, transcript));
    owner.map(|folder| folder.name)
}

/// The transcripts of a chat in the open folders. Blocking.
pub fn transcripts_of(state: &AppState, id: Uuid) -> Vec<PathBuf> {
    let projects = state.config.projects_dir();
    let file = format!("{id}.jsonl");
    let mut found: Vec<PathBuf> = Vec::new();
    for folder in state.opened.usable() {
        for dir in history_dirs(&projects, &folder.path) {
            let path = dir.join(&file);
            if !found.contains(&path) && lists(state, &folder.path, &path) {
                found.push(path);
            }
        }
    }
    found
}

fn lists(state: &AppState, folder: &Path, transcript: &Path) -> bool {
    let is_in = |dir: PathBuf| transcript.parent() == Some(&dir);
    let mut dirs = history_dirs(&state.config.projects_dir(), folder).into_iter();
    dirs.any(is_in)
        && transcript
            .metadata()
            .is_ok_and(|meta| state.transcripts.began_in(transcript, meta.ino(), folder))
}

/// Whether a chat can be shown: it is in an open folder, or nowhere yet. Blocking.
pub fn is_session_open(state: &AppState, id: Uuid) -> bool {
    if let Some(chat) = state.chats.get(id)
        && chat.agent == protocol::Agent::Codex
    {
        return state.opened.resolve(&chat.folder).is_some();
    }
    let projects = state.config.projects_dir();
    let file = format!("{id}.jsonl");
    let is_new = !state.runner.session(id).is_active() && find_transcript(&projects, id).is_none();
    is_new
        || state.opened.usable().iter().any(|folder| {
            state
                .runner
                .active_in(&folder.name)
                .iter()
                .any(|run| run.id == id)
                || history_dirs(&projects, &folder.path)
                    .iter()
                    .any(|dir| lists(state, &folder.path, &dir.join(&file)))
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

/// Every open folder with its badges: the pinned ones, then the most recently active. Blocking.
pub fn list(state: &AppState) -> Vec<FolderInfo> {
    let snapshot = Snapshot::take(state);
    let mut folders: Vec<FolderInfo> = snapshot
        .folders
        .iter()
        .map(|folder| snapshot.describe(state, folder))
        .collect();
    let pinned: HashMap<&str, u64> = snapshot
        .folders
        .iter()
        .filter_map(|folder| Some((folder.name.as_str(), folder.pinned_ms?)))
        .collect();
    let place = |folder: &FolderInfo| {
        let pinned = pinned.get(folder.name.as_str());
        pinned.copied().unwrap_or(u64::MAX)
    };
    folders.sort_by(|a, b| {
        place(a)
            .cmp(&place(b))
            .then_with(|| b.last_activity_ms.cmp(&a.last_activity_ms))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    folders
}

/// One open folder with its badges. Blocking.
pub fn describe(state: &AppState, name: &str) -> Option<FolderInfo> {
    let snapshot = Snapshot::take(state);
    let folder = snapshot.folders.iter().find(|f| f.name == name)?;
    Some(snapshot.describe(state, folder))
}

/// What is open and running right now.
struct Snapshot {
    folders: Vec<Folder>,
    live: Vec<LiveSession>,
    /// Our own runs: the folder, the agent, and whether it waits for the user.
    active: Vec<(String, Agent, bool)>,
    /// Where Codex works in a chat that is open elsewhere.
    codex: Vec<PathBuf>,
    /// Folders with a session elsewhere that waits for the user.
    asking: HashSet<String>,
}

impl Snapshot {
    fn take(state: &AppState) -> Self {
        Self {
            folders: state.opened.all(),
            live: live::list(&state.config.live_sessions_dir(), &state.process_groups()),
            active: state
                .runner
                .active()
                .into_iter()
                .map(|(id, folder, waiting)| {
                    let agent = state.chats.get(id).map(|chat| chat.agent);
                    (folder, agent.unwrap_or_default(), waiting)
                })
                .collect(),
            codex: crate::codex::writers::working(state),
            asking: state.outside.folders(),
        }
    }

    fn describe(&self, state: &AppState, folder: &Folder) -> FolderInfo {
        let Folder {
            name,
            path,
            pinned_ms,
            ..
        } = folder;
        let mut sessions = session_files(state, path);
        sessions.retain(|s| !state.marks.hidden(s.id));
        let codex = state.codex_index.rows(name);
        let runs = || self.active.iter().filter(|run| run.0 == *name);
        let is_working = |agent: &Agent| {
            runs().any(|run| run.1 == *agent)
                || match agent {
                    Agent::Claude => self.is_busy(path),
                    Agent::Codex => self.codex.iter().any(|cwd| self.is_innermost(path, cwd)),
                }
        };
        let mut working = vec![Agent::Claude, Agent::Codex];
        working.retain(is_working);
        FolderInfo {
            session_count: (sessions.len() + codex.len()) as u32,
            last_activity_ms: sessions
                .iter()
                .map(|s| millis(s.modified))
                .chain(codex.iter().map(|s| s.updated_at_ms))
                .max(),
            running: !working.is_empty(),
            working,
            waiting: runs().any(|run| run.2) || self.asking.contains(name),
            git_branch: git_branch(path),
            trusted: state.trust.is_trusted(path),
            missing: !state.opened.is_there(folder),
            pinned: pinned_ms.is_some(),
            flag: sessions
                .iter()
                .filter_map(|s| state.flags.get(s.id))
                .chain(
                    codex
                        .iter()
                        .filter_map(|s| state.flags.get(parse_session_id(&s.session_id)?)),
                )
                .max(),
            path: path.to_string_lossy().into_owned(),
            name: name.clone(),
        }
    }

    /// Work in a folder inside another one counts for the inner one if both are open.
    fn is_busy(&self, path: &Path) -> bool {
        let mut busy = self.live.iter().filter(|s| s.is_busy());
        busy.any(|session| self.is_innermost(path, Path::new(&session.cwd)))
    }

    fn is_innermost(&self, path: &Path, cwd: &Path) -> bool {
        let around = self.folders.iter().filter(|f| cwd.starts_with(&f.path));
        let innermost = around.max_by_key(|f| f.path.as_os_str().len());
        innermost.is_some_and(|f| f.path == path)
    }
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
            encode(Path::new("/Users/me/Developer/my_project")),
            "-Users-me-Developer-my-project"
        );
        assert_eq!(encode(Path::new("/a/b.c d-é😀")), "-a-b-c-d----");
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
