//! Which chats another Codex on this Mac has open. Codex locks a file per chat for as long
//! as it may write to it, and leaves it behind unlocked if it crashes.
use crate::{
    config::Config,
    state::{AppState, lock},
};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Seek, SeekFrom},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

pub(crate) fn dir(home: &Path) -> PathBuf {
    home.join("thread-writer-locks")
}

/// Whether any process has the chat open, our own server included. Blocking.
pub(super) fn is_held(config: &Config, thread: &str) -> bool {
    if thread.is_empty()
        || !thread
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return false;
    }
    let path = dir(&config.codex_home()).join(format!("{thread}.lock"));
    File::open(path).is_ok_and(|file| is_locked(&file))
}

/// Only asks. Trying to take the lock could get in the way of a Codex that starts just then.
fn is_locked(file: &File) -> bool {
    let mut lock = libc::flock {
        l_start: 0,
        l_len: 0,
        l_pid: 0,
        l_type: libc::F_RDLCK as _,
        l_whence: libc::SEEK_SET as _,
    };
    // SAFETY: the descriptor is open, and the kernel only writes to `lock`.
    let asked = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) };
    asked == 0 && lock.l_type != libc::F_UNLCK as libc::c_short
}

/// The log of a chat that is open elsewhere, read as far as it goes.
#[derive(Clone)]
pub(crate) struct Log {
    path: PathBuf,
    cwd: PathBuf,
    read: u64,
    is_busy: bool,
}

impl Log {
    fn find(home: &Path, thread: &str) -> Option<Self> {
        let path = find(&home.join("sessions"), &format!("-{thread}.jsonl"), 3)?;
        let mut first = String::new();
        BufReader::new(File::open(&path).ok()?)
            .read_line(&mut first)
            .ok()?;
        let meta: serde_json::Value = serde_json::from_str(&first).ok()?;
        Some(Self {
            path,
            cwd: meta["payload"]["cwd"].as_str()?.into(),
            read: 0,
            is_busy: false,
        })
    }

    /// Goes on from where it stopped, as logs grow to many megabytes.
    fn catch_up(&mut self) -> std::io::Result<()> {
        let mut file = File::open(&self.path)?;
        if file.metadata()?.len() < self.read {
            self.read = 0;
        }
        file.seek(SeekFrom::Start(self.read))?;
        let mut lines = BufReader::new(file);
        let mut line = Vec::new();
        while lines.read_until(b'\n', &mut line)? > 0 && line.ends_with(b"\n") {
            self.read += line.len() as u64;
            // What is said in the chat comes later in a line, and has its quotes escaped.
            let start = String::from_utf8_lossy(&line[..line.len().min(200)]);
            let is = |kind: &str| start.contains(&format!(r#""payload":{{"type":"{kind}""#));
            if is("task_started") {
                self.is_busy = true;
            } else if is("task_complete") || is("turn_aborted") {
                self.is_busy = false;
            }
            line.clear();
        }
        Ok(())
    }
}

/// Logs are in a folder per day.
fn find(dir: &Path, end: &str, depth: usize) -> Option<PathBuf> {
    fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
        if depth > 0 {
            return find(&entry.path(), end, depth - 1);
        }
        let name = entry.file_name();
        name.to_str()?.ends_with(end).then(|| entry.path())
    })
}

/// The chats elsewhere in which Codex works right now, and their folders. Blocking.
fn busy(state: &AppState) -> Vec<(String, PathBuf)> {
    if state.config.codex_bin.is_none() {
        return Vec::new();
    }
    let home = state.config.codex_home();
    let Ok(entries) = fs::read_dir(dir(&home)) else {
        return Vec::new();
    };
    let mut logs = lock(&state.codex.logs);
    let known = std::mem::take(&mut *logs);
    let mut busy = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(thread) = name.to_str().and_then(|name| name.strip_suffix(".lock")) else {
            continue;
        };
        if !state.codex.is_elsewhere(state, thread) {
            continue;
        }
        let log = known.get(thread).cloned();
        let Some(mut log) = log.or_else(|| Log::find(&home, thread)) else {
            continue;
        };
        if log.catch_up().is_err() {
            continue;
        }
        // A turn that ended with a crash has no end in the log.
        let changed = |path: &Path| path.metadata().and_then(|meta| meta.modified()).ok();
        if log.is_busy && changed(&log.path) >= changed(&entry.path()) {
            busy.push((thread.to_owned(), log.cwd.clone()));
        }
        logs.insert(thread.to_owned(), log);
    }
    busy
}

pub(crate) fn threads(state: &AppState) -> Vec<String> {
    busy(state).into_iter().map(|chat| chat.0).collect()
}

pub(crate) fn working(state: &AppState) -> Vec<PathBuf> {
    busy(state).into_iter().map(|chat| chat.1).collect()
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn a_lock_shows_until_it_is_given_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.lock");
        let theirs = File::create(&path).unwrap();
        let ours = File::open(&path).unwrap();
        assert!(!is_locked(&ours));
        theirs.lock().unwrap();
        assert!(is_locked(&ours));
        theirs.unlock().unwrap();
        assert!(!is_locked(&ours));
    }
}
