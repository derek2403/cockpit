//! `cockpit wake install`: lets the daemon plan wake times without a password. The user runs
//! it once with sudo, as only root can plan them.

use std::{
    env,
    ffi::{CStr, CString, c_char},
    fs,
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    process::Command,
};

use super::PMSET;
use crate::hooks::{Change, quoted};

const DIR: &str = "/etc/sudoers.d";
/// Without a dot, or sudo would leave it out.
const NAME: &str = "cockpit-wake";
/// With a dot, so that sudo does not read it before it is whole.
const NEW: &str = ".cockpit-wake.new";
/// The arguments of `pmset`, joined with spaces. In a regular expression of sudoers only `#`
/// needs a backslash.
const ARGUMENTS: &str =
    "^schedule (cancel )?wake [0-9]{2}/[0-9]{2}/[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2} cockpit$";

pub(super) fn is_installed() -> bool {
    Path::new(DIR).join(NAME).exists()
}

/// Carries it out and returns what to tell the user.
pub fn run(change: Change) -> Result<String, String> {
    // SAFETY: it only returns a number.
    if unsafe { libc::geteuid() } != 0 {
        let word = match change {
            Change::Install => "install",
            Change::Uninstall => "uninstall",
        };
        return Err(format!("this needs sudo. Run: {}", command(word)?));
    }
    let dir = Path::new(DIR);
    let place = dir.join(NAME);
    let place = place.display();
    match change {
        Change::Install => {
            let user = env::var("SUDO_USER").unwrap_or_default();
            let text = rule(&user)?;
            if uid(&user).is_none_or(|uid| uid == 0) {
                return Err(format!("{user:?} is not an ordinary user of this Mac"));
            }
            put(dir, &text)?;
            Ok(format!(
                "Wrote {place}:\n\n{text}\nThe Mac can now be woken for scheduled prompts. Press \
                 \"Check again\" in cockpit.\nTo undo this: {}",
                command("uninstall")?
            ))
        }
        Change::Uninstall => match fs::remove_file(dir.join(NAME)) {
            Ok(()) => Ok(format!(
                "Removed {place}. Up to {} wake times that are already planned stay; \
                 \"pmset -g sched\" lists them.",
                super::MAX_WAKES
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Ok(format!("There is no {place}; nothing to change."))
            }
            Err(e) => Err(format!("cannot remove {place}: {e}")),
        },
    }
}

/// The line for a terminal, with this very program.
pub(super) fn command(word: &str) -> Result<String, String> {
    let program = env::current_exe().and_then(|path| path.canonicalize());
    let program = program.map_err(|e| format!("cannot tell where this program is: {e}"))?;
    Ok(format!("sudo {} wake {word}", quoted(&program)?))
}

fn rule(user: &str) -> Result<String, String> {
    if user.is_empty() || user == "root" {
        return Err("run this with sudo as the user that cockpit runs as, not as root".into());
    }
    let is_plain = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    // Without a small letter, sudoers would take it for an alias, such as ALL.
    let is_name = user.len() <= 64
        && user.bytes().all(is_plain)
        && user.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && user.contains(|c: char| c.is_ascii_lowercase());
    if !is_name {
        return Err(format!("cannot put the user name {user:?} into a rule"));
    }
    Ok(format!(
        "# Lets cockpit wake this Mac for scheduled prompts, and nothing else.\n\
         # Made by \"cockpit wake install\".\n\
         {user} ALL = (root) NOPASSWD: {PMSET} {ARGUMENTS}\n"
    ))
}

fn uid(user: &str) -> Option<u32> {
    let user = CString::new(user).ok()?;
    let mut buffer = [0 as c_char; 4096];
    let mut found = std::ptr::null_mut();
    // SAFETY: all pointers are valid for the call, and `entry` is read only if it was filled.
    unsafe {
        let mut entry: libc::passwd = std::mem::zeroed();
        let (name, room) = (user.as_ptr(), buffer.len());
        libc::getpwnam_r(name, &mut entry, buffer.as_mut_ptr(), room, &mut found);
        // The very name: the system may not care about capitals, but sudo does.
        let is_it = !found.is_null() && CStr::from_ptr(entry.pw_name) == user.as_c_str();
        is_it.then_some(entry.pw_uid)
    }
}

/// Puts the file in place in one step, and only once `visudo` has found it to be right: a
/// broken one could keep the user from using sudo at all.
fn put(dir: &Path, text: &str) -> Result<(), String> {
    let new = dir.join(NEW);
    let write = || {
        fs::create_dir_all(dir)?;
        match fs::remove_file(&new) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut options = fs::OpenOptions::new();
        let mut file = options
            .write(true)
            .create_new(true)
            .mode(0o440)
            .open(&new)?;
        file.set_permissions(fs::Permissions::from_mode(0o440))?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    };
    let done = write()
        .map_err(|e| format!("cannot write {}: {e}", new.display()))
        .and_then(|()| check(&new))
        .and_then(|()| {
            fs::rename(&new, dir.join(NAME)).map_err(|e| format!("cannot put it in place: {e}"))
        });
    if done.is_err() {
        let _ = fs::remove_file(&new);
    }
    done.map_err(|e| format!("{e}. Nothing was changed"))
}

fn check(file: &Path) -> Result<(), String> {
    let mut command = Command::new("/usr/sbin/visudo");
    for key in crate::config::scrubbed_env() {
        command.env_remove(key);
    }
    let output = command.arg("-cf").arg(file).output();
    let output = output.map_err(|e| format!("cannot run visudo: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let reason = String::from_utf8_lossy(&output.stderr);
    Err(format!(
        "visudo does not accept the rule: {}",
        reason.trim()
    ))
}

#[cfg(test)]
mod tests {
    use std::process::Stdio;

    use super::*;

    #[test]
    #[cfg_attr(not(target_os = "macos"), ignore = "needs visudo of macOS")]
    fn the_file_is_right_and_only_for_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let text = rule("some.user-1").unwrap();
        assert!(text.ends_with(
            "\nsome.user-1 ALL = (root) NOPASSWD: /usr/bin/pmset ^schedule (cancel )?wake \
             [0-9]{2}/[0-9]{2}/[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2} cockpit$\n"
        ));
        // Twice, as after an update, and with one that was left half way.
        fs::write(dir.path().join(NEW), "half").unwrap();
        for _ in 0..2 {
            put(dir.path(), &text).unwrap();
            let file = dir.path().join(NAME);
            assert_eq!(fs::read_to_string(&file).unwrap(), text);
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o440);
        }
        let error = put(dir.path(), "some.user-1 ALL = (root\n").unwrap_err();
        assert!(error.contains("visudo"), "{error}");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_eq!(fs::read_to_string(dir.path().join(NAME)).unwrap(), text);
    }

    #[test]
    fn only_ordinary_names() {
        for name in [
            "", "root", "ALL", "A_1", "%admin", "#501", "+x", "1a", "a b", "a,b",
        ] {
            assert!(rule(name).is_err(), "{name}");
        }
        for name in ["a\nb", "a=b", "a\\b", "\u{e9}a", "-a", &"a".repeat(65)] {
            assert!(rule(name).is_err(), "{name}");
        }
        assert!(rule("_Some1").is_ok());
        assert_eq!(uid("root"), Some(0));
        assert_eq!(uid("nobody-of-that-name"), None);
    }

    /// `visudo` does not look into regular expressions, but `grep -E` reads the same kind.
    #[test]
    fn nothing_but_our_own_wake_times() {
        let fits = |arguments: &str| {
            let mut grep = Command::new("/usr/bin/grep")
                .args(["-qE", ARGUMENTS])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            grep.stdin
                .take()
                .unwrap()
                .write_all(arguments.as_bytes())
                .unwrap();
            grep.wait().unwrap().success()
        };
        let date = super::super::date(1_800_000_000_000).unwrap();
        assert!(fits(&format!("schedule wake {date} cockpit")));
        assert!(fits(&format!("schedule cancel wake {date} cockpit")));
        for other in [
            format!("schedule sleep {date} cockpit"),
            format!("schedule cancelall wake {date} cockpit"),
            format!("schedule wake {date} other"),
            format!("schedule wake {date}"),
            format!("schedule wake {date} cockpit sleepnow"),
            format!("repeat schedule wake {date} cockpit"),
            "schedule wake 1/1/27 08:00:00 cockpit".into(),
            "-a sleep 0".into(),
        ] {
            assert!(!fits(&other), "{other}");
        }
    }
}
