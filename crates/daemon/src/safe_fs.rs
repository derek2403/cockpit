//! The kernel must reject symlinks anywhere in the path during the open itself.
//! Reads are nonblocking so a pipe cannot stall a caller before it checks the file type.

use std::{
    fs::{File, Metadata},
    io,
    path::Path,
};

#[cfg(target_os = "macos")]
use std::os::{macos::fs::MetadataExt, unix::fs::OpenOptionsExt};

#[cfg(target_os = "macos")]
pub fn open(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
        .open(path)
}

#[cfg(target_os = "macos")]
pub fn create_new(path: &Path, mode: u32) -> io::Result<File> {
    File::options()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW_ANY)
        .open(path)
}

#[cfg(target_os = "macos")]
pub fn flags(meta: &Metadata) -> u32 {
    meta.st_flags()
}

#[cfg(target_os = "linux")]
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};

#[cfg(target_os = "linux")]
fn open_no_links(path: &Path, flags: OFlags, mode: Mode) -> io::Result<File> {
    // If the kernel or sandbox refuses openat2, propagate the error. A separate
    // path check would let a directory be replaced with a link before the open.
    let fd = openat2(
        CWD,
        path,
        flags | OFlags::CLOEXEC,
        mode,
        ResolveFlags::NO_SYMLINKS,
    )?;
    Ok(File::from(fd))
}

#[cfg(target_os = "linux")]
pub fn open(path: &Path) -> io::Result<File> {
    open_no_links(path, OFlags::RDONLY | OFlags::NONBLOCK, Mode::empty())
}

#[cfg(target_os = "linux")]
pub fn create_new(path: &Path, mode: u32) -> io::Result<File> {
    open_no_links(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        Mode::from_raw_mode(mode),
    )
}

#[cfg(target_os = "linux")]
pub fn flags(_: &Metadata) -> u32 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn open_rejects_final_and_intermediate_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("file");
        fs::write(&file, b"contents").unwrap();
        symlink(&file, root.join("link")).unwrap();
        symlink(&root, root.join("alias")).unwrap();

        open(&file).unwrap();
        assert!(open(&root.join("link")).is_err());
        assert!(open(&root.join("alias/file")).is_err());
    }

    #[test]
    fn create_new_rejects_final_and_intermediate_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("new");
        symlink(&file, root.join("link")).unwrap();
        symlink(&root, root.join("alias")).unwrap();

        assert!(create_new(&root.join("link"), 0o600).is_err());
        assert!(create_new(&root.join("alias/new"), 0o600).is_err());
        assert!(!file.exists());
        create_new(&file, 0o600).unwrap();
        assert_eq!(
            create_new(&file, 0o600).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }
}
