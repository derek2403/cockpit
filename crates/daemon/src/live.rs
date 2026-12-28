//! Claude processes on this Mac, from `<CLAUDE_DIR>/sessions/<pid>.json`.

use std::{fs, path::Path};

use serde::Deserialize;
use uuid::Uuid;

/// How much later than its session file a process may appear to have started.
const START_SLACK_MS: u64 = 10_000;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSession {
    pub pid: i32,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    status_updated_at: Option<u64>,
    #[serde(default)]
    started_at: Option<u64>,
}

/// What the CLI says about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Idle,
    /// Claude or a subagent works.
    Busy,
    /// The user has to answer a question or a request for a permission.
    Waiting,
}

impl LiveSession {
    pub fn is_busy(&self) -> bool {
        self.status.as_deref().is_some_and(|s| s != "idle")
    }

    /// It shows a question that only the user can answer.
    pub fn is_waiting(&self) -> bool {
        self.status.as_deref() == Some("waiting")
    }

    /// Zero if the CLI has not said.
    pub fn started_ms(&self) -> u64 {
        self.started_at.unwrap_or(0)
    }

    pub fn status(&self) -> Status {
        match self.status.as_deref() {
            // With `shell`, only commands in the background go on.
            None | Some("idle" | "shell") => Status::Idle,
            Some("waiting") => Status::Waiting,
            Some(_) => Status::Busy,
        }
    }

    /// When the status last changed, or was confirmed.
    pub fn status_since(&self) -> Option<u64> {
        self.status_updated_at
    }

    /// The file outlives a crash, and the pid may since have gone to another program,
    /// which then started later than the file says.
    fn is_alive(&self) -> bool {
        match (process_start_ms(self.pid), self.started_at) {
            (Some(process), Some(session)) => process <= session + START_SLACK_MS,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }
}

/// Live sessions, leaving out processes that belong to the group of one of our own runs.
/// Only the `.json` files are opened: the `.key` files beside them are secrets.
pub fn list(dir: &Path, own_groups: &[i32]) -> Vec<LiveSession> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut live: Vec<LiveSession> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|e| e == "json")
                && path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.parse::<i32>().is_ok())
        })
        .filter_map(|path| serde_json::from_slice(&fs::read(path).ok()?).ok())
        .filter(|s: &LiveSession| {
            s.pid > 0 && s.is_alive() && !own_groups.contains(&group_of(s.pid))
        })
        .collect();
    live.sort_by_key(|s| s.pid);
    live
}

/// Since when a process has the session open, if one does.
pub fn held_since(dir: &Path, session: Uuid, own_groups: &[i32]) -> Option<u64> {
    let id = session.to_string();
    list(dir, own_groups)
        .iter()
        .filter(|s| s.session_id == id)
        .map(LiveSession::started_ms)
        .min()
}

fn group_of(pid: i32) -> i32 {
    // SAFETY: getpgid has no memory effects.
    unsafe { libc::getpgid(pid) }
}

/// `None` when there is no such process, or it is not one of this user's.
#[cfg(target_os = "macos")]
pub fn process_start_ms(pid: i32) -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the kernel writes at most `size` bytes into `info`, and an all-zero
    // `proc_bsdinfo` is valid.
    let info = unsafe {
        let n = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        );
        (n == size).then(|| info.assume_init())?
    };
    Some(info.pbi_start_tvsec * 1000 + info.pbi_start_tvusec / 1000)
}

#[cfg(target_os = "linux")]
pub fn process_start_ms(pid: i32) -> Option<u64> {
    use std::{io::Read, os::unix::fs::MetadataExt};

    let mut file = fs::File::open(format!("/proc/{pid}/stat")).ok()?;
    // SAFETY: getuid and sysconf only query kernel settings.
    let (user, hz) = unsafe { (libc::getuid(), libc::sysconf(libc::_SC_CLK_TCK)) };
    if file.metadata().ok()?.uid() != user {
        return None;
    }
    let mut stat = Vec::new();
    file.read_to_end(&mut stat).ok()?;
    parse_start_ms(&stat, booted_ms()?, hz.try_into().ok()?)
}

/// Use the same epoch for every comparison, including the last one before a stop.
#[cfg(target_os = "linux")]
pub(crate) fn booted_ms() -> Option<u64> {
    static BOOT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    if let Some(&ms) = BOOT.get() {
        return Some(ms);
    }
    let ms = parse_boot_ms(&fs::read_to_string("/proc/stat").ok()?)?;
    Some(*BOOT.get_or_init(|| ms))
}

#[cfg(any(target_os = "linux", test))]
fn parse_boot_ms(stat: &str) -> Option<u64> {
    let seconds = stat.lines().find_map(|line| line.strip_prefix("btime "))?;
    seconds.trim().parse::<u64>().ok()?.checked_mul(1000)
}

#[cfg(any(target_os = "linux", test))]
fn parse_start_ms(stat: &[u8], boot_ms: u64, hz: u64) -> Option<u64> {
    // Field 2 (comm) can contain spaces, parentheses and arbitrary bytes.
    let end = stat.iter().rposition(|&b| b == b')')?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .ok()?
        .split_ascii_whitespace();
    if matches!(fields.next()?, "Z" | "X" | "x") {
        return None;
    }
    // Field 22 is the number of clock ticks since boot. The next field is 4.
    let ticks = fields.nth(22 - 4)?.parse::<u64>().ok()?;
    boot_ms.checked_add(ticks.checked_mul(1000)?.checked_div(hz)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_start_uses_boot_time_and_clock_ticks() {
        let boot = parse_boot_ms("cpu  1 2 3\nbtime 1700000000\nprocesses 42\n").unwrap();
        let stat = b"17 (a ) b\xff) S 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 375 23";
        assert_eq!(parse_start_ms(stat, boot, 250), Some(1_700_000_001_500));
        assert_eq!(parse_start_ms(stat, boot, 0), None);
        assert_eq!(parse_start_ms(b"17 (a) S 1", boot, 100), None);
        let mut zombie = *stat;
        zombie[stat.iter().position(|&b| b == b'S').unwrap()] = b'Z';
        assert_eq!(parse_start_ms(&zombie, boot, 100), None);
        assert_eq!(parse_boot_ms("cpu 1 2 3"), None);
        assert_eq!(parse_boot_ms("btime 18446744073709551615"), None);
    }

    #[test]
    fn dead_and_recycled_pids_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id() as i32;
        let now = crate::state::now_ms();
        let write = |name: &str, pid: i32, started: u64| {
            let body = serde_json::json!({
                "pid": pid, "sessionId": name, "cwd": "/x", "status": "busy", "startedAt": started
            });
            fs::write(dir.path().join(name), body.to_string()).unwrap();
        };
        write("1.json", me, now);
        write("2.json", i32::MAX - 1, now);
        write("3.json", me, 1_000);
        write("4.key", me, now);
        let live = list(dir.path(), &[]);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].session_id, "1.json");
        assert!(live[0].is_busy());
        assert!(list(dir.path(), &[group_of(me)]).is_empty());
    }
}
