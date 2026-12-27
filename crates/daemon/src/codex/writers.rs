//! Which chats another Codex on this Mac has open. Codex locks a file per chat for as long
//! as it may write to it, and leaves it behind unlocked if it crashes.
use crate::config::Config;
use std::{
    fs::File,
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
