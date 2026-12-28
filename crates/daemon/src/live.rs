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
    /// Where `pid` counts: `darwin`, or on Linux the namespace. Older versions do not say.
    #[serde(default)]
    pid_domain: Option<String>,
    /// On Linux the start of the process in clock ticks since boot.
    #[cfg(target_os = "linux")]
    #[serde(default)]
    proc_start: Option<String>,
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
        self.is_from_here()
            && match (process_start_ms(self.pid), self.started_at) {
                (Some(process), Some(session)) => process <= session + START_SLACK_MS,
                (Some(_), None) => true,
                (None, _) => false,
            }
    }

    /// Whether the file is about a process of this machine. One that was copied from another
    /// has the number of some process there, which may well be in use here.
    #[cfg(target_os = "macos")]
    fn is_from_here(&self) -> bool {
        self.pid_domain
            .as_deref()
            .is_none_or(|domain| domain == "darwin")
    }

    /// Whether the file is about this very process. The standby server has files of the Mac
    /// and numbers its processes from 1 in each container, so without proof it is not.
    #[cfg(target_os = "linux")]
    fn is_from_here(&self) -> bool {
        let is_domain = |domain: &str| {
            fs::read_link("/proc/self/ns/pid")
                .is_ok_and(|own| domain.strip_prefix("linux::").map(Path::new) == Some(&own))
        };
        let is_start = |start: &str| {
            fs::read(format!("/proc/{}/stat", self.pid))
                .is_ok_and(|stat| start.parse().ok() == parse_start_ticks(&stat))
        };
        self.pid_domain.as_deref().is_some_and(is_domain)
            && self.proc_start.as_deref().is_some_and(is_start)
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
    let ticks = parse_start_ticks(stat)?;
    boot_ms.checked_add(ticks.checked_mul(1000)?.checked_div(hz)?)
}

#[cfg(any(target_os = "linux", test))]
fn parse_start_ticks(stat: &[u8]) -> Option<u64> {
    // Field 2 (comm) can contain spaces, parentheses and arbitrary bytes.
    let end = stat.iter().rposition(|&b| b == b')')?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .ok()?
        .split_ascii_whitespace();
    if matches!(fields.next()?, "Z" | "X" | "x") {
        return None;
    }
    // Field 22 is the number of clock ticks since boot. The next field is 4.
    fields.nth(22 - 4)?.parse().ok()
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

    /// What Claude Code writes about this process.
    #[cfg(target_os = "linux")]
    fn marks() -> (String, String) {
        let stat = fs::read_to_string("/proc/self/stat").unwrap();
        let (_, after) = stat.rsplit_once(')').unwrap();
        let start = after.split_whitespace().nth(19).unwrap();
        let space = fs::read_link("/proc/self/ns/pid").unwrap();
        (start.to_owned(), format!("linux::{}", space.display()))
    }

    #[test]
    fn dead_and_recycled_pids_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id() as i32;
        let now = crate::state::now_ms();
        let write = |name: &str, pid: i32, started: u64| {
            #[allow(unused_mut)]
            let mut body = serde_json::json!({
                "pid": pid, "sessionId": name, "cwd": "/x", "status": "busy", "startedAt": started
            });
            #[cfg(target_os = "linux")]
            {
                let (start, domain) = marks();
                body["procStart"] = start.into();
                body["pidDomain"] = domain.into();
            }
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

    /// Files of another machine or container say nothing about the processes here, even if
    /// one has the same number.
    #[test]
    fn copied_files_open_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id() as i32;
        let is_open = |marks: serde_json::Value| {
            let mut body = serde_json::json!({
                "pid": me, "sessionId": "a", "status": "busy",
                "startedAt": crate::state::now_ms()
            });
            let marks = marks.as_object().unwrap().clone();
            body.as_object_mut().unwrap().extend(marks);
            fs::write(dir.path().join("1.json"), body.to_string()).unwrap();
            !list(dir.path(), &[]).is_empty()
        };
        let there = "Mon Dec 28 20:02:20 2026";
        #[cfg(target_os = "macos")]
        {
            assert!(is_open(
                serde_json::json!({"procStart": there, "pidDomain": "darwin"})
            ));
            let other = serde_json::json!({"procStart": "123", "pidDomain": "linux::pid:[1]"});
            assert!(!is_open(other));
        }
        #[cfg(target_os = "linux")]
        {
            let (start, here) = &marks();
            let open = |start: &str, domain: &str| {
                is_open(serde_json::json!({"procStart": start, "pidDomain": domain}))
            };
            assert!(open(start, here));
            assert!(!open(there, "darwin"));
            assert!(!open(start, "darwin"));
            assert!(!open(start, "linux::pid:[1]"));
            assert!(!open(there, here));
            assert!(!open("1", here));
            assert!(!is_open(serde_json::json!({})));
            assert!(!is_open(serde_json::json!({"procStart": start})));
            assert!(!is_open(serde_json::json!({"pidDomain": here})));
        }
    }
}
