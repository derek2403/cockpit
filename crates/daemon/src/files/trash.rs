//! The Trash of the user, from which the Finder can put things back.

use std::{
    ffi::{CStr, OsStr, c_char},
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr,
};

#[cfg(target_os = "macos")]
use std::ffi::{c_int, c_long, c_void};

use super::move_to_free;
use crate::safe_fs;

/// macOS picks the Trash by the user, not by `HOME`. So with another home folder, as in
/// tests, the Trash is just the folder in there.
pub fn put(path: &Path, home: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    if own_home().is_some_and(|own| own == home) {
        return by_system(path);
    }
    let trash = home.join(".Trash");
    match safe_fs::create_dir(&trash) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    move_to_free(path, &trash, &name).map(drop)
}

/// That of the user in the system, whatever `HOME` says.
pub(crate) fn own_home() -> Option<PathBuf> {
    let mut buffer = [0 as c_char; 4096];
    let mut found = ptr::null_mut();
    // SAFETY: `entry` and the strings it points to live in `entry` and `buffer`, which
    // outlive their use.
    unsafe {
        let mut entry: libc::passwd = std::mem::zeroed();
        let (room, uid) = (buffer.len(), libc::getuid());
        libc::getpwuid_r(uid, &mut entry, buffer.as_mut_ptr(), room, &mut found);
        if found.is_null() || entry.pw_dir.is_null() {
            return None;
        }
        let home = OsStr::from_bytes(CStr::from_ptr(entry.pw_dir).to_bytes());
        Path::new(home).canonicalize().ok()
    }
}

#[cfg(target_os = "macos")]
type Object = *mut c_void;

#[cfg(target_os = "macos")]
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFURLCreateFromFileSystemRepresentation(
        allocator: Object,
        path: *const u8,
        length: c_long,
        is_folder: u8,
    ) -> Object;
    fn CFErrorGetCode(error: Object) -> c_long;
    fn CFRelease(object: Object);
}

#[cfg(target_os = "macos")]
#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

#[cfg(target_os = "macos")]
#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Object;
    fn sel_registerName(name: *const c_char) -> Object;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> Object;
    fn objc_autoreleasePoolPop(pool: Object);
}

/// `NSFileManager.trashItemAtURL`. Unlike asking the Finder, it needs no permission of its
/// own, makes no sound and works without a window.
#[cfg(target_os = "macos")]
fn by_system(path: &Path) -> io::Result<()> {
    /// `NSFileWriteNoPermissionError`
    const NO_PERMISSION: c_long = 513;
    type Get = unsafe extern "C" fn(Object, Object) -> Object;
    type Trash = unsafe extern "C" fn(Object, Object, Object, *mut Object, *mut Object) -> i8;

    let bytes = path.as_os_str().as_bytes();
    let is_folder = path.symlink_metadata()?.is_dir();
    // SAFETY: the signatures are those of the methods called, a `CFURL` is an `NSURL` and a
    // `CFError` an `NSError`, and the error is read before the pool that owns it goes.
    let code = unsafe {
        let pool = objc_autoreleasePoolPush();
        let send = objc_msgSend as *const ();
        let get: Get = std::mem::transmute(send);
        let trash: Trash = std::mem::transmute(send);
        let manager = get(
            objc_getClass(c"NSFileManager".as_ptr()),
            sel_registerName(c"defaultManager".as_ptr()),
        );
        let length = bytes.len() as c_long;
        let url = CFURLCreateFromFileSystemRepresentation(
            ptr::null_mut(),
            bytes.as_ptr(),
            length,
            is_folder.into(),
        );
        let mut error = ptr::null_mut();
        let mut code = None;
        if url.is_null() || manager.is_null() {
            code = Some(0);
        } else {
            let method = sel_registerName(c"trashItemAtURL:resultingItemURL:error:".as_ptr());
            if trash(manager, method, url, ptr::null_mut(), &mut error) == 0 {
                code = Some(if error.is_null() {
                    0
                } else {
                    CFErrorGetCode(error)
                });
            }
        }
        if !url.is_null() {
            CFRelease(url);
        }
        objc_autoreleasePoolPop(pool);
        code
    };
    match code {
        None => Ok(()),
        Some(NO_PERMISSION) => Err(io::Error::from_raw_os_error(libc::EPERM as c_int)),
        Some(code) => Err(io::Error::other(format!(
            "it could not be moved to the Trash (error {code})"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_fake_home_has_a_trash_of_its_own() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        for text in ["one", "two"] {
            fs::write(home.join("a.txt"), text).unwrap();
            put(&home.join("a.txt"), &home).unwrap();
        }
        assert!(!home.join("a.txt").exists());
        let text = |name: &str| fs::read_to_string(home.join(".Trash").join(name)).unwrap();
        assert_eq!(
            (text("a.txt"), text("a 2.txt")),
            ("one".into(), "two".into())
        );
    }

    #[test]
    fn trash_does_not_follow_a_link_in_place_of_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        fs::create_dir(home.join("other")).unwrap();
        std::os::unix::fs::symlink(home.join("other"), home.join(".Trash")).unwrap();
        let file = home.join("file");
        fs::write(&file, "keep").unwrap();
        assert!(put(&file, &home).is_err());
        assert_eq!(fs::read(file).unwrap(), b"keep");
        assert!(!home.join("other/file").exists());
    }

    /// By hand, with a file on a disk image: `COCKPIT_TRASH_THIS=/Volumes/x/file cargo test
    /// -- --ignored by_macos`. It ends up in `.Trashes` there.
    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "uses the Trash of macOS"]
    fn by_macos() {
        let path = PathBuf::from(std::env::var_os("COCKPIT_TRASH_THIS").unwrap());
        by_system(&path).unwrap();
        assert!(path.symlink_metadata().is_err());
    }
}
