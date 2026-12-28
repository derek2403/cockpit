//! File operations that reject symlinks in parent directories during the operation.
//! Reads are nonblocking so a pipe cannot stall a caller before it checks the file type.

use std::{
    fs::{File, Metadata},
    io,
    os::unix::fs::MetadataExt as _,
    path::Path,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;

pub use platform::{copy_to_free, create_new, flags, move_to, open, swap};

/// Preserve metadata when an edit replaces the original inode.
pub fn copy_attributes(from: &File, meta: &Metadata, to: &File) -> io::Result<()> {
    platform::copy_xattrs(from, to)?;
    if to.metadata()?.gid() != meta.gid() {
        std::os::unix::fs::fchown(to, None, Some(meta.gid()))?;
    }
    // Changing the group can clear permission bits.
    to.set_permissions(meta.permissions())
}

/// Each attempt claims the name atomically. Only a collision warrants a retry.
fn first_free(
    name: impl Fn(u32) -> String,
    mut place: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<String> {
    for n in 1.. {
        let free = name(n);
        if Path::new(&free).file_name() != Some(free.as_ref()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        match place(&free) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 10_000 => {}
            result => return result.map(|()| free),
        }
    }
    unreachable!()
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::{
        ffi::CString,
        os::{
            fd::AsRawFd,
            macos::fs::MetadataExt,
            unix::{ffi::OsStrExt, fs::OpenOptionsExt},
        },
    };

    pub fn open(path: &Path) -> io::Result<File> {
        File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
            .open(path)
    }

    pub fn create_new(path: &Path, mode: u32) -> io::Result<File> {
        File::options()
            .write(true)
            .create_new(true)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW_ANY)
            .open(path)
    }

    pub fn flags(meta: &Metadata) -> u32 {
        meta.st_flags()
    }

    fn text(path: &Path) -> io::Result<CString> {
        Ok(CString::new(path.as_os_str().as_bytes())?)
    }

    pub fn move_to(from: &Path, to: &Path) -> io::Result<()> {
        rename(from, to, libc::RENAME_EXCL)
    }

    pub fn swap(from: &Path, to: &Path) -> io::Result<()> {
        rename(from, to, libc::RENAME_SWAP)
    }

    fn rename(from: &Path, to: &Path, operation: libc::c_uint) -> io::Result<()> {
        const RENAME_NOFOLLOW_ANY: u32 = 0x10;
        let (from, to) = (text(from)?, text(to)?);
        let flags = operation | RENAME_NOFOLLOW_ANY;
        // SAFETY: both strings outlive the call.
        match unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), flags) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub fn copy_to_free(
        from: &Path,
        folder: &Path,
        name: impl Fn(u32) -> String,
    ) -> io::Result<String> {
        const CLONE_NOFOLLOW: u32 = 1;
        const CLONE_NOFOLLOW_ANY: u32 = 8;
        let source = text(from)?;
        first_free(name, |free| {
            let to = text(&folder.join(free))?;
            // SAFETY: both strings outlive the call.
            match unsafe {
                libc::clonefile(
                    source.as_ptr(),
                    to.as_ptr(),
                    CLONE_NOFOLLOW | CLONE_NOFOLLOW_ANY,
                )
            } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        })
    }

    pub(super) fn copy_xattrs(from: &File, to: &File) -> io::Result<()> {
        // SAFETY: both files are open, and no state is needed.
        let copied = unsafe {
            libc::fcopyfile(
                from.as_raw_fd(),
                to.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_ACL | libc::COPYFILE_XATTR,
            )
        };
        if copied != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn move_rejects_intermediate_symlinks_on_both_sides() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("file");
        fs::write(&file, b"original").unwrap();
        symlink(&root, root.join("alias")).unwrap();

        move_to(&file, &file).unwrap();
        assert!(move_to(&root.join("alias/file"), &root.join("new")).is_err());
        assert!(move_to(&file, &root.join("alias/new")).is_err());
        assert!(move_to(&root.join("alias/file"), &root.join("alias/file")).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"original");
        assert!(!root.join("new").exists());
    }

    #[test]
    fn exchange_rejects_intermediate_symlinks_on_both_sides() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join("one"), b"one").unwrap();
        fs::write(root.join("two"), b"two").unwrap();
        symlink(&root, root.join("alias")).unwrap();

        assert!(swap(&root.join("alias/one"), &root.join("two")).is_err());
        assert!(swap(&root.join("one"), &root.join("alias/two")).is_err());
        assert_eq!(fs::read(root.join("one")).unwrap(), b"one");
        assert_eq!(fs::read(root.join("two")).unwrap(), b"two");
    }

    #[test]
    fn copy_rejects_intermediate_symlinks_on_both_sides() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join("file"), b"original").unwrap();
        symlink(&root, root.join("alias")).unwrap();

        let name = |_| "copy".to_owned();
        assert!(copy_to_free(&root.join("alias/file"), &root, name).is_err());
        assert!(copy_to_free(&root.join("file"), &root.join("alias"), name).is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    }

    #[test]
    fn recursive_copy_keeps_metadata_and_links_and_cleans_up_after_failure() {
        use std::{
            os::unix::fs::PermissionsExt,
            time::{Duration, UNIX_EPOCH},
        };

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let source = root.join("source");
        fs::create_dir_all(source.join("nested")).unwrap();
        let path = source.join("nested/file");
        fs::write(&path, b"contents").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o751)).unwrap();
        let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        File::open(&path).unwrap().set_modified(modified).unwrap();
        symlink("../missing", source.join("nested/link")).unwrap();

        // An invalid final name makes publication fail after staging on Linux.
        assert!(copy_to_free(&source, &root, |_| "x".repeat(256)).is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::write(root.join("copy1"), b"existing").unwrap();
        let name = copy_to_free(&source, &root, |n| format!("copy{n}")).unwrap();
        assert_eq!(name, "copy2");
        assert_eq!(fs::read(root.join("copy1")).unwrap(), b"existing");
        let nested = root.join(name).join("nested");
        let meta = fs::metadata(nested.join("file")).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o751);
        assert_eq!(meta.modified().unwrap(), modified);
        assert_eq!(fs::read(nested.join("file")).unwrap(), b"contents");
        assert_eq!(
            fs::read_link(nested.join("link")).unwrap(),
            Path::new("../missing")
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 3);
    }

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
