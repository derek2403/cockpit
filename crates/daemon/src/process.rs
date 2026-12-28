//! What a terminal is busy with.

/// The short name of a running program, such as `vim`. Never its arguments, which may hold
/// secrets.
#[cfg(target_os = "macos")]
pub fn name(pid: i32) -> Option<String> {
    let mut buffer = [0_u8; 64];
    // SAFETY: the pointer and the size describe `buffer`, which outlives the call.
    let length = unsafe {
        let size = buffer.len() as u32;
        libc::proc_name(pid, buffer.as_mut_ptr().cast(), size)
    };
    short_name(buffer.get(..usize::try_from(length).ok()?)?)
}

#[cfg(target_os = "linux")]
pub fn name(pid: i32) -> Option<String> {
    short_name(&std::fs::read(format!("/proc/{pid}/comm")).ok()?)
}

fn short_name(bytes: &[u8]) -> Option<String> {
    let name = String::from_utf8_lossy(bytes);
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    Some(name).filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comm_keeps_spaces_and_removes_control_characters() {
        assert_eq!(short_name(b"my editor\r\n").as_deref(), Some("my editor"));
        assert_eq!(short_name(b"\0\n"), None);
    }

    #[test]
    fn names() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        assert_eq!(name(pid).as_deref(), Some("sleep"));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(name(pid), None);
        assert_eq!(name(-1), None);
    }
}
