//! Folders by descriptor, to measure and to empty them. Nothing here follows a link: every
//! step opens one name inside a folder that is open already, so nobody can lead it elsewhere
//! in between.

use std::{
    collections::HashMap,
    ffi::{CStr, CString},
    fs::File,
    io::{self, Read},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::Path,
    time::{Duration, Instant},
};

use tokio_util::sync::CancellationToken;

use crate::safe_fs;

/// Deeper folders are neither counted nor emptied. Each level has a descriptor open, and
/// launchd allows the daemon 256.
pub(super) const MAX_DEPTH: usize = 40;
/// Files with several names are remembered up to this many, to count them once.
const MAX_LINKED: usize = 2_000_000;
/// What cargo locks in a folder that it builds in. Which of them are there depends on its
/// version and on what was asked of it.
pub(super) const CARGO_LOCKS: [&CStr; 3] = [
    c".cargo-lock",
    c".cargo-build-lock",
    c".cargo-artifact-lock",
];
const OPEN: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sort {
    Folder,
    File,
    Other,
}

/// What `stat` says of one entry, and never of what a link leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Entry {
    pub sort: Sort,
    pub disk: u64,
    pub inode: u64,
    /// How many names it has.
    pub links: u64,
    /// What it takes on the disk.
    pub bytes: u64,
    pub changed_ms: u64,
}

impl Entry {
    #[allow(
        clippy::unnecessary_cast,
        clippy::useless_conversion,
        reason = "the fields are of other widths on Linux"
    )]
    fn of(stat: &libc::stat) -> Self {
        let kind = stat.st_mode as u32 & libc::S_IFMT as u32;
        let sort = if kind == libc::S_IFDIR as u32 {
            Sort::Folder
        } else if kind == libc::S_IFREG as u32 {
            Sort::File
        } else {
            Sort::Other
        };
        Self {
            sort,
            disk: stat.st_dev as u64,
            inode: stat.st_ino as u64,
            links: stat.st_nlink as u64,
            bytes: (stat.st_blocks.max(0) as u64).saturating_mul(512),
            changed_ms: (stat.st_mtime.max(0) as u64).saturating_mul(1000),
        }
    }
}

fn last_error<T>() -> io::Result<T> {
    Err(io::Error::last_os_error())
}

/// One name in a folder: no path, and neither the folder itself nor the one above.
fn plain(name: &CStr) -> io::Result<()> {
    let bytes = name.to_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

/// An open folder.
pub(super) struct Dir(OwnedFd);

impl Dir {
    /// With no link in any part of the path.
    pub fn open(path: &Path) -> io::Result<Self> {
        let anchor = safe_fs::open_folder(path)?;
        // Linux gives a descriptor that cannot be listed, so the folder is opened through it.
        Self::at(anchor.as_raw_fd(), c".")
    }

    pub fn child(&self, name: &CStr) -> io::Result<Self> {
        plain(name)?;
        Self::at(self.0.as_raw_fd(), name)
    }

    fn at(folder: RawFd, name: &CStr) -> io::Result<Self> {
        // SAFETY: the folder is open, and the name outlives the call.
        let fd = unsafe { libc::openat(folder, name.as_ptr(), OPEN) };
        if fd < 0 {
            return last_error();
        }
        // SAFETY: just opened, and nobody else has it.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// The folder itself.
    pub fn entry(&self) -> io::Result<Entry> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: the folder is open, and there is room for the answer.
        match unsafe { libc::fstat(self.0.as_raw_fd(), stat.as_mut_ptr()) } {
            // SAFETY: the call has filled it in.
            0 => Ok(Entry::of(unsafe { stat.assume_init_ref() })),
            _ => last_error(),
        }
    }

    /// An entry in it.
    pub fn look(&self, name: &CStr) -> io::Result<Entry> {
        plain(name)?;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        let flags = libc::AT_SYMLINK_NOFOLLOW;
        // SAFETY: the folder is open, the name outlives the call, and there is room for the
        // answer.
        let done =
            unsafe { libc::fstatat(self.0.as_raw_fd(), name.as_ptr(), stat.as_mut_ptr(), flags) };
        match done {
            // SAFETY: the call has filled it in.
            0 => Ok(Entry::of(unsafe { stat.assume_init_ref() })),
            _ => last_error(),
        }
    }

    pub fn has_file(&self, name: &CStr) -> bool {
        self.look(name).is_ok_and(|entry| entry.sort == Sort::File)
    }

    pub fn has(&self, name: &CStr) -> bool {
        self.look(name).is_ok()
    }

    /// Everything in it, without `.` and `..`.
    pub fn names(&self) -> io::Result<Vec<CString>> {
        // A descriptor of its own, as listing moves a position that `self` would share.
        // SAFETY: the folder is open, and the name is a constant.
        let fd = unsafe { libc::openat(self.0.as_raw_fd(), c".".as_ptr(), OPEN) };
        if fd < 0 {
            return last_error();
        }
        // SAFETY: `fd` is an open folder, which the stream owns from here on.
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            let error = last_error();
            // SAFETY: still ours, as the stream was not made.
            unsafe { libc::close(fd) };
            return error;
        }
        let mut names = Vec::new();
        loop {
            // SAFETY: the stream is open, and used by this thread alone.
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                break;
            }
            // SAFETY: the name ends with a zero, and is copied before the next call.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if plain(name).is_ok() {
                names.push(name.to_owned());
            }
        }
        // SAFETY: the stream is open, and not used after this.
        unsafe { libc::closedir(stream) };
        Ok(names)
    }

    fn file(&self, name: &CStr) -> io::Result<File> {
        plain(name)?;
        // Not blocking, as a pipe could have taken its place.
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        // SAFETY: the folder is open, and the name outlives the call.
        let fd = unsafe { libc::openat(self.0.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return last_error();
        }
        // SAFETY: just opened, and nobody else has it.
        Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Whether cargo builds something in it is for cargo's own locks to say. As long as the
    /// files are kept, a build that starts waits. `None` if one is at work.
    pub fn hold_builds(&self) -> Option<Vec<File>> {
        let mut held = Vec::new();
        for name in CARGO_LOCKS {
            let Ok(file) = self.file(name) else { continue };
            // SAFETY: the file is open.
            let done = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if done != 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock {
                return None;
            }
            held.push(file);
        }
        Some(held)
    }

    /// The first bytes of a file in it.
    pub fn start_of(&self, name: &CStr, most: u64) -> Option<Vec<u8>> {
        let file = self.file(name).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut start = Vec::new();
        file.take(most).read_to_end(&mut start).ok()?;
        Some(start)
    }

    /// Of a link, the link. Of a folder, only an empty one.
    pub fn remove(&self, name: &CStr, folder: bool) -> io::Result<()> {
        plain(name)?;
        let flags = if folder { libc::AT_REMOVEDIR } else { 0 };
        // SAFETY: the folder is open, and the name outlives the call.
        match unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), flags) } {
            0 => Ok(()),
            _ => last_error(),
        }
    }

    /// Lets its owner change what is in it.
    fn unlock(&self) -> io::Result<()> {
        // SAFETY: the folder is open.
        match unsafe { libc::fchmod(self.0.as_raw_fd(), 0o700) } {
            0 => Ok(()),
            _ => last_error(),
        }
    }
}

/// Why a walk has ended before its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stopped {
    /// The daemon stops, or the result is no longer wanted.
    Cancelled,
    /// It took too long, or there was too much.
    TooMuch,
}

/// How much a walk may still do.
pub(super) struct Budget<'a> {
    cancel: &'a CancellationToken,
    until: Instant,
    entries: u64,
}

impl<'a> Budget<'a> {
    pub fn new(cancel: &'a CancellationToken, time: Duration, entries: u64) -> Self {
        Self {
            cancel,
            until: Instant::now() + time,
            entries,
        }
    }

    /// For one more entry.
    pub fn spend(&mut self) -> Result<(), Stopped> {
        if self.cancel.is_cancelled() {
            return Err(Stopped::Cancelled);
        }
        if self.entries == 0 {
            return Err(Stopped::TooMuch);
        }
        self.entries -= 1;
        // The clock is not looked at for every file.
        if self.entries.is_multiple_of(512) && Instant::now() >= self.until {
            self.entries = 0;
        }
        Ok(())
    }
}

/// Adds up what removing entries would free.
pub(super) struct Meter<'a, 'b> {
    budget: &'a mut Budget<'b>,
    disk: u64,
    /// How often a file with several names was met.
    linked: HashMap<(u64, u64), u64>,
    pub bytes: u64,
    /// When a file was last written, or 0.
    pub changed_ms: u64,
}

impl<'a, 'b> Meter<'a, 'b> {
    pub fn new(budget: &'a mut Budget<'b>, disk: u64) -> Self {
        Self {
            budget,
            disk,
            linked: HashMap::new(),
            bytes: 0,
            changed_ms: 0,
        }
    }

    /// One entry of `dir`, with all that is below it.
    pub fn add(&mut self, dir: &Dir, name: &CStr, depth: usize) -> Result<(), Stopped> {
        self.budget.spend()?;
        let Ok(entry) = dir.look(name) else {
            return Ok(());
        };
        if entry.sort != Sort::Folder {
            if entry.sort == Sort::File {
                self.changed_ms = self.changed_ms.max(entry.changed_ms);
            }
            // With a name elsewhere, the content stays when this one goes.
            if entry.links > 1 && self.linked.len() < MAX_LINKED {
                let met = self.linked.entry((entry.disk, entry.inode)).or_default();
                *met += 1;
                if *met < entry.links {
                    return Ok(());
                }
            }
            self.bytes += entry.bytes;
            return Ok(());
        }
        // Another disk is mounted there.
        if entry.disk != self.disk || depth >= MAX_DEPTH {
            return Ok(());
        }
        self.bytes += entry.bytes;
        let Ok(child) = dir.child(name) else {
            return Ok(());
        };
        for name in child.names().unwrap_or_default() {
            self.add(&child, &name, depth + 1)?;
        }
        Ok(())
    }
}

/// Removes entries, and counts what that frees.
pub(super) struct Remover<'a> {
    cancel: &'a CancellationToken,
    disk: u64,
    pub freed: u64,
    /// How many entries are still there.
    pub left: u64,
}

impl<'a> Remover<'a> {
    pub fn new(cancel: &'a CancellationToken, disk: u64) -> Self {
        Self {
            cancel,
            disk,
            freed: 0,
            left: 0,
        }
    }

    /// One entry of `dir`, with all that is below it. A link goes as a link.
    pub fn remove(&mut self, dir: &Dir, name: &CStr, depth: usize) -> Result<(), Stopped> {
        if let Err(error) = self.take(dir, name, depth)? {
            // cargo and others copy folders that cannot be written to.
            let retried = error.kind() == io::ErrorKind::PermissionDenied && dir.unlock().is_ok();
            if !retried || self.take(dir, name, depth)?.is_err() {
                self.left += 1;
            }
        }
        Ok(())
    }

    /// Everything in `dir`, which itself stays.
    pub fn empty(&mut self, dir: &Dir, depth: usize) -> Result<(), Stopped> {
        let Ok(mut names) = dir.names() else {
            self.left += 1;
            return Ok(());
        };
        // Cargo's locks go last, and only once the rest has gone: what is left without them
        // would not be recognised any more, and could never be cleared.
        let is_mark = |name: &CString| CARGO_LOCKS.contains(&name.as_c_str());
        names.sort_by_key(is_mark);
        let before = self.left;
        for name in names {
            if is_mark(&name) && self.left > before {
                break;
            }
            self.remove(dir, &name, depth)?;
        }
        Ok(())
    }

    fn take(&mut self, dir: &Dir, name: &CStr, depth: usize) -> Result<io::Result<()>, Stopped> {
        if self.cancel.is_cancelled() {
            return Err(Stopped::Cancelled);
        }
        let entry = match dir.look(name) {
            Ok(entry) => entry,
            // Somebody else was faster.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Ok(())),
            Err(e) => return Ok(Err(e)),
        };
        if entry.sort != Sort::Folder {
            return Ok(dir.remove(name, false).map(|()| {
                // With another name left, the content is still there.
                if entry.links <= 1 {
                    self.freed += entry.bytes;
                }
            }));
        }
        if entry.disk != self.disk || depth >= MAX_DEPTH {
            return Ok(Err(io::ErrorKind::Unsupported.into()));
        }
        let child = match dir.child(name) {
            Ok(child) => child,
            Err(e) => return Ok(Err(e)),
        };
        // What was opened has to be what was looked at.
        let same = |now: Entry| (now.disk, now.inode) == (entry.disk, entry.inode);
        if !child.entry().is_ok_and(same) {
            return Ok(Err(io::ErrorKind::InvalidData.into()));
        }
        self.empty(&child, depth + 1)?;
        Ok(dir.remove(name, true).map(|()| self.freed += entry.bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        path::PathBuf,
    };

    fn scratch() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        (tmp, root)
    }

    fn name(text: &str) -> CString {
        CString::new(text).unwrap()
    }

    fn disk(path: &Path) -> u64 {
        Dir::open(path).unwrap().entry().unwrap().disk
    }

    fn meter(root: &Path, entry: &str) -> (u64, u64) {
        let cancel = CancellationToken::new();
        let mut budget = Budget::new(&cancel, Duration::from_secs(60), 1_000_000);
        let mut meter = Meter::new(&mut budget, disk(root));
        let dir = Dir::open(root).unwrap();
        meter.add(&dir, &name(entry), 0).unwrap();
        (meter.bytes, meter.changed_ms)
    }

    #[test]
    fn a_folder_is_not_opened_through_a_link() {
        let (_tmp, root) = scratch();
        fs::create_dir_all(root.join("real/inside")).unwrap();
        symlink(root.join("real"), root.join("alias")).unwrap();
        assert!(Dir::open(&root.join("real/inside")).is_ok());
        assert!(Dir::open(&root.join("alias")).is_err());
        assert!(Dir::open(&root.join("alias/inside")).is_err());
        let dir = Dir::open(&root).unwrap();
        assert!(dir.child(c"real").is_ok());
        assert!(dir.child(c"alias").is_err());
        for bad in ["", ".", "..", "real/inside", "../x"] {
            assert!(dir.child(&name(bad)).is_err(), "{bad:?}");
            assert!(dir.look(&name(bad)).is_err(), "{bad:?}");
            assert!(dir.remove(&name(bad), true).is_err(), "{bad:?}");
        }
        assert_eq!(dir.look(c"alias").unwrap().sort, Sort::Other);
        let mut names = dir.names().unwrap();
        names.sort();
        assert_eq!(names, [name("alias"), name("real")]);
    }

    #[test]
    fn files_are_read_only_as_files() {
        let (_tmp, root) = scratch();
        fs::write(root.join("file"), "contents").unwrap();
        symlink(root.join("file"), root.join("link")).unwrap();
        fs::create_dir(root.join("folder")).unwrap();
        let dir = Dir::open(&root).unwrap();
        assert_eq!(dir.start_of(c"file", 4).unwrap(), b"cont");
        assert_eq!(dir.start_of(c"link", 4), None);
        assert_eq!(dir.start_of(c"folder", 4), None);
        assert_eq!(dir.start_of(c"missing", 4), None);
        assert!(dir.has_file(c"file") && !dir.has_file(c"link") && !dir.has_file(c"folder"));
        assert!(dir.has(c"link") && !dir.has(c"missing"));
    }

    #[test]
    fn counts_what_is_there_and_files_with_two_names_once() {
        let (_tmp, root) = scratch();
        fs::create_dir_all(root.join("item/deep/er")).unwrap();
        fs::write(root.join("item/deep/er/a"), vec![1; 300_000]).unwrap();
        fs::write(root.join("item/b"), vec![1; 100_000]).unwrap();
        let (bytes, changed) = meter(&root, "item");
        assert!((400_000..600_000).contains(&bytes), "{bytes}");
        assert!(changed > 1_600_000_000_000);

        // Both names are inside: counted once.
        fs::hard_link(root.join("item/b"), root.join("item/deep/b2")).unwrap();
        let again = meter(&root, "item").0;
        assert!(again.abs_diff(bytes) < 50_000, "{again} {bytes}");
        // A name outside keeps the content, so removing the item frees nothing of it.
        fs::hard_link(root.join("item/deep/er/a"), root.join("kept")).unwrap();
        let less = meter(&root, "item").0;
        assert!((100_000..250_000).contains(&less), "{less}");

        // What a link leads to is not counted.
        fs::create_dir(root.join("big")).unwrap();
        fs::write(root.join("big/file"), vec![1; 900_000]).unwrap();
        symlink(root.join("big"), root.join("item/link")).unwrap();
        assert!(meter(&root, "item").0 < 250_000);
        assert_eq!(meter(&root, "missing"), (0, 0));
    }

    #[test]
    fn a_walk_ends_when_told_or_when_it_is_too_much() {
        let (_tmp, root) = scratch();
        fs::create_dir(root.join("item")).unwrap();
        for n in 0..20 {
            fs::write(root.join(format!("item/{n}")), "x").unwrap();
        }
        let dir = Dir::open(&root).unwrap();
        let cancel = CancellationToken::new();
        let mut budget = Budget::new(&cancel, Duration::from_secs(60), 5);
        let mut meter = Meter::new(&mut budget, disk(&root));
        assert_eq!(meter.add(&dir, c"item", 0), Err(Stopped::TooMuch));
        assert_eq!(budget.spend(), Err(Stopped::TooMuch));

        let mut late = Budget::new(&cancel, Duration::ZERO, 2_000);
        let mut met = 0;
        while late.spend().is_ok() {
            met += 1;
        }
        assert!(met < 1_000, "{met}");

        cancel.cancel();
        let mut budget = Budget::new(&cancel, Duration::from_secs(60), 1_000);
        let mut meter = Meter::new(&mut budget, disk(&root));
        assert_eq!(meter.add(&dir, c"item", 0), Err(Stopped::Cancelled));
        let mut remover = Remover::new(&cancel, disk(&root));
        assert_eq!(remover.remove(&dir, c"item", 0), Err(Stopped::Cancelled));
        assert_eq!(fs::read_dir(root.join("item")).unwrap().count(), 20);
    }

    #[test]
    fn removes_links_as_links_and_nothing_they_lead_to() {
        let (_tmp, root) = scratch();
        fs::create_dir_all(root.join("keep/folder")).unwrap();
        fs::write(root.join("keep/folder/file"), "stays").unwrap();
        fs::write(root.join("keep/other"), "stays too").unwrap();
        fs::create_dir_all(root.join("item/sub")).unwrap();
        fs::write(root.join("item/sub/own"), vec![1; 200_000]).unwrap();
        symlink(root.join("keep/folder"), root.join("item/to-folder")).unwrap();
        symlink(root.join("keep/other"), root.join("item/sub/to-file")).unwrap();
        symlink("../../keep", root.join("item/sub/relative")).unwrap();
        symlink(root.join("nowhere"), root.join("item/dangling")).unwrap();
        fs::hard_link(root.join("keep/other"), root.join("item/second-name")).unwrap();

        let cancel = CancellationToken::new();
        let mut remover = Remover::new(&cancel, disk(&root));
        let dir = Dir::open(&root).unwrap();
        remover.remove(&dir, c"item", 0).unwrap();
        assert_eq!(remover.left, 0);
        // The file with a second name outside is not counted as freed.
        assert!(
            (200_000..300_000).contains(&remover.freed),
            "{}",
            remover.freed
        );
        assert!(!root.join("item").exists());
        assert_eq!(
            fs::read_to_string(root.join("keep/folder/file")).unwrap(),
            "stays"
        );
        assert_eq!(
            fs::read_to_string(root.join("keep/other")).unwrap(),
            "stays too"
        );
        // Gone already is no failure.
        remover.remove(&dir, c"item", 0).unwrap();
        assert_eq!(remover.left, 0);
    }

    #[test]
    fn emptying_keeps_the_folder_and_opens_locked_ones() {
        let (_tmp, root) = scratch();
        fs::create_dir_all(root.join("item/locked/deeper")).unwrap();
        fs::write(root.join("item/locked/deeper/file"), "x").unwrap();
        fs::write(root.join("item/locked/file"), "x").unwrap();
        let lock = |path: &str, mode| {
            fs::set_permissions(root.join(path), fs::Permissions::from_mode(mode)).unwrap();
        };
        lock("item/locked/deeper", 0o555);
        lock("item/locked", 0o555);

        let cancel = CancellationToken::new();
        let mut remover = Remover::new(&cancel, disk(&root));
        let item = Dir::open(&root.join("item")).unwrap();
        remover.empty(&item, 0).unwrap();
        assert_eq!(remover.left, 0);
        assert!(root.join("item").is_dir());
        assert_eq!(fs::read_dir(root.join("item")).unwrap().count(), 0);
    }

    #[test]
    fn a_build_that_goes_only_in_part_keeps_its_mark() {
        let (_tmp, root) = scratch();
        fs::create_dir_all(root.join("debug/deps/deep")).unwrap();
        for file in [".cargo-lock", "app", "zlast"] {
            fs::write(root.join("debug").join(file), "x").unwrap();
        }
        let cancel = CancellationToken::new();
        let dir = Dir::open(&root).unwrap();
        // What is in `deps` is too deep to go.
        let mut remover = Remover::new(&cancel, disk(&root));
        remover.remove(&dir, c"debug", MAX_DEPTH - 1).unwrap();
        assert!(remover.left > 0);
        assert!(!root.join("debug/app").exists() && !root.join("debug/zlast").exists());
        assert!(root.join("debug/.cargo-lock").is_file());
        let mut remover = Remover::new(&cancel, disk(&root));
        remover.remove(&dir, c"debug", 0).unwrap();
        assert!(remover.left == 0 && !root.join("debug").exists());
    }

    #[test]
    fn builds_of_cargo_are_held_back_and_noticed() {
        let (_tmp, root) = scratch();
        fs::write(root.join(".cargo-lock"), "").unwrap();
        fs::write(root.join(".cargo-build-lock"), "").unwrap();
        let dir = Dir::open(&root).unwrap();
        let cargo = File::open(root.join(".cargo-build-lock")).unwrap();
        // As cargo does, also where several builds share it.
        cargo.try_lock_shared().unwrap();
        assert!(dir.hold_builds().is_none());
        cargo.unlock().unwrap();
        let held = dir.hold_builds().unwrap();
        assert_eq!(held.len(), 2);
        assert!(cargo.try_lock_shared().is_err());
        drop(held);
        cargo.try_lock_shared().unwrap();
    }

    #[test]
    fn what_cannot_go_is_counted_and_the_rest_still_goes() {
        let (_tmp, root) = scratch();
        fs::create_dir_all(root.join("item/a")).unwrap();
        fs::create_dir_all(root.join("item/b")).unwrap();
        fs::write(root.join("item/a/file"), "x").unwrap();
        fs::write(root.join("item/b/file"), "x").unwrap();
        let cancel = CancellationToken::new();
        // As if the folders were on another disk.
        let mut remover = Remover::new(&cancel, disk(&root) + 1);
        let item = Dir::open(&root.join("item")).unwrap();
        remover.empty(&item, 0).unwrap();
        assert_eq!(remover.left, 2);
        assert!(root.join("item/a/file").exists());

        let mut remover = Remover::new(&cancel, disk(&root));
        remover.empty(&item, MAX_DEPTH).unwrap();
        assert_eq!(remover.left, 2);
        remover.left = 0;
        remover.empty(&item, 0).unwrap();
        assert_eq!((remover.left, item.names().unwrap().len()), (0, 0));
    }
}
