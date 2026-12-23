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
    let name = buffer.get(..usize::try_from(length).ok()?)?;
    let name = String::from_utf8_lossy(name);
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    Some(name).filter(|name| !name.is_empty())
}

#[cfg(not(target_os = "macos"))]
pub fn name(_: i32) -> Option<String> {
    None
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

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
