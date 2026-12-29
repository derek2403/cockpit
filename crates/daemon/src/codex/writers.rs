//! Which chats another Codex on this Mac has open. Codex locks a file per chat for as long
//! as it may write to it, and leaves it behind unlocked if it crashes.
use crate::{
    config::Config,
    state::{AppState, lock},
};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Seek, SeekFrom},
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
#[cfg(target_os = "macos")]
fn is_locked(file: &File) -> bool {
    use std::os::fd::AsRawFd;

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

/// Linux keeps flock locks separate from the record locks visible to F_GETLK.
#[cfg(target_os = "linux")]
fn is_locked(file: &File) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Ok(meta) = file.metadata() else {
        return false;
    };
    let id = (libc::major(meta.dev()), libc::minor(meta.dev()), meta.ino());
    fs::read_to_string("/proc/locks").is_ok_and(|locks| has_writer(&locks, id))
}

#[cfg(any(target_os = "linux", test))]
fn has_writer(locks: &str, id: (u32, u32, u64)) -> bool {
    locks.lines().any(|line| writer_lock(line) == Some(id))
}

/// A granted write lock. Blocked requests have an extra `->` before the lock type.
#[cfg(any(target_os = "linux", test))]
fn writer_lock(line: &str) -> Option<(u32, u32, u64)> {
    let mut fields = line.split_ascii_whitespace();
    fields.next()?;
    if !matches!(fields.next()?, "FLOCK" | "POSIX" | "OFDLCK")
        || fields.next()? != "ADVISORY"
        || fields.next()? != "WRITE"
    {
        return None;
    }
    fields.next()?; // owner pid
    let (major, rest) = fields.next()?.split_once(':')?;
    let (minor, inode) = rest.split_once(':')?;
    Some((
        u32::from_str_radix(major, 16).ok()?,
        u32::from_str_radix(minor, 16).ok()?,
        inode.parse().ok()?,
    ))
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

/// The standby Mac has no AppState. A writer can resume at any time, even
/// when its last turn has ended. An unknown checkout blocks the exchange.
pub(crate) fn open_in(config: &Config, project: Option<&Path>) -> std::io::Result<bool> {
    let home = config.codex_home();
    let files = match fs::read_dir(dir(&home)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    for entry in files {
        let name = entry?.file_name();
        if let Some(thread) = name.to_str().and_then(|s| s.strip_suffix(".lock"))
            && is_held(config, thread)
            && project
                .is_none_or(|p| Log::find(&home, thread).is_none_or(|log| log.cwd.starts_with(p)))
        {
            return Ok(true);
        }
    }
    Ok(false)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_writer_locks_use_hex_devices_and_decimal_inodes() {
        let locks = "1: FLOCK  ADVISORY  WRITE 123 0a:10f:12345678901 0 EOF\n\
                     1: -> FLOCK ADVISORY WRITE 456 0a:10f:12345678901 0 EOF\n\
                     2: POSIX ADVISORY READ 12 08:01:901 0 EOF\n\
                     3: OFDLCK ADVISORY WRITE -1 00:2a:901 0 EOF\n\
                     4: FLOCK ADVISORY WRITE 9 08:01:bad 0 EOF";
        let held: Vec<_> = locks.lines().filter_map(writer_lock).collect();
        assert_eq!(held, [(10, 271, 12_345_678_901), (0, 42, 901)]);
        assert!(has_writer(locks, (10, 271, 12_345_678_901)));
        assert!(!has_writer(locks, (10, 270, 12_345_678_901)));
        assert!(!has_writer(locks, (11, 271, 12_345_678_901)));
        assert!(!has_writer(locks, (10, 271, 901)));
    }

    #[test]
    fn a_copy_of_a_locked_file_is_not_locked() {
        let dir = tempfile::tempdir().unwrap();
        let (path, copy) = (dir.path().join("a.lock"), dir.path().join("b.lock"));
        let theirs = File::create(&path).unwrap();
        theirs.lock().unwrap();
        fs::copy(&path, &copy).unwrap();
        assert!(is_locked(&File::open(&path).unwrap()));
        assert!(!is_locked(&File::open(&copy).unwrap()));
    }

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
