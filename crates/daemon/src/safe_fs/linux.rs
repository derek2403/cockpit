//! Resolve parents once. All further operations use directory descriptors and single names.

use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::{File, Metadata, Permissions},
    io,
    os::{
        fd::AsFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
};

use rustix::{
    fs::{self, AtFlags, CWD, Dir, Mode, OFlags, RenameFlags, ResolveFlags, Timespec, Timestamps},
    io::Errno,
};
use uuid::Uuid;

const READ: OFlags = OFlags::RDONLY.union(OFlags::NONBLOCK);
const CREATE: OFlags = OFlags::WRONLY.union(OFlags::CREATE).union(OFlags::EXCL);
const PARENT: OFlags = OFlags::PATH.union(OFlags::DIRECTORY);

fn open_at(dir: impl AsFd, path: &Path, flags: OFlags, mode: u32) -> io::Result<File> {
    // Propagate refusal of openat2. No earlier check can protect the open.
    let fd = fs::openat2(
        dir,
        path,
        flags | OFlags::CLOEXEC,
        Mode::from_raw_mode(mode),
        ResolveFlags::NO_SYMLINKS,
    )?;
    Ok(File::from(fd))
}

pub fn open(path: &Path) -> io::Result<File> {
    open_at(CWD, path, READ, 0)
}

pub fn open_for_trim(path: &Path) -> io::Result<File> {
    open_at(CWD, path, OFlags::RDWR | OFlags::NONBLOCK, 0)
}

pub fn open_folder(path: &Path) -> io::Result<File> {
    open_at(CWD, path, PARENT, 0)
}

pub fn create_new(path: &Path, mode: u32) -> io::Result<File> {
    open_at(CWD, path, CREATE, mode)
}

pub fn flags(_: &Metadata) -> u32 {
    0
}

fn parent(dir: impl AsFd, path: &Path) -> io::Result<(File, &OsStr)> {
    let (folder, name) = path
        .parent()
        .zip(path.file_name())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let folder = if folder.as_os_str().is_empty() {
        Path::new(".")
    } else {
        folder
    };
    Ok((open_at(dir, folder, PARENT, 0)?, name))
}

pub fn move_to(from: &Path, to: &Path) -> io::Result<()> {
    let (src, old) = parent(CWD, from)?;
    let (dst, new) = parent(CWD, to)?;
    // renameat2 reports EEXIST even for a move to the very same directory entry.
    match fs::renameat_with(&src, old, &dst, new, RenameFlags::NOREPLACE) {
        Err(Errno::EXIST)
            if old == new && identity(&src.metadata()?) == identity(&dst.metadata()?) =>
        {
            Ok(())
        }
        result => Ok(result?),
    }
}

pub fn swap(from: &Path, to: &Path) -> io::Result<()> {
    let (src, old) = parent(CWD, from)?;
    let (dst, new) = parent(CWD, to)?;
    Ok(fs::renameat_with(
        src,
        old,
        dst,
        new,
        RenameFlags::EXCHANGE,
    )?)
}

fn identity(meta: &Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

/// Linux exposes POSIX access and default ACLs as system.posix_acl_* xattrs.
pub(super) fn copy_xattrs(from: &File, to: &File) -> io::Result<()> {
    fn names(file: &File) -> io::Result<Vec<u8>> {
        let mut list = vec![0; fs::flistxattr_query(file)?.max(1)];
        let len = fs::flistxattr(file, &mut list)?;
        list.truncate(len);
        Ok(list)
    }
    let source = names(from)?;
    // Discard inherited ACLs absent on the source, including directory defaults.
    for acl in names(to)?.split(|&b| b == 0) {
        if (acl == b"system.posix_acl_access" || acl == b"system.posix_acl_default")
            && !source.split(|&b| b == 0).any(|name| name == acl)
        {
            fs::fremovexattr(to, acl)?;
        }
    }
    let mut value = Vec::new();
    for name in source.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        value.resize(fs::fgetxattr_query(from, name)?.max(1), 0);
        let len = fs::fgetxattr(from, name, &mut value)?;
        fs::fsetxattr(to, name, &value[..len], fs::XattrFlags::empty())?;
    }
    Ok(())
}

/// Build once in a private directory on the destination filesystem. A collision
/// only retries the final renameat2, never the copy.
pub fn copy_to_free(
    from: &Path,
    folder: &Path,
    name: impl Fn(u32) -> String,
) -> io::Result<String> {
    let (source, leaf) = parent(CWD, from)?;
    let destination = open_at(CWD, folder, PARENT, 0)?;
    let temporary = format!(".cockpit-copy-{}", Uuid::new_v4());
    fs::mkdirat(&destination, &temporary, Mode::RWXU)?;
    let mut stage = Stage {
        parent: &destination,
        name: temporary,
        root: None,
    };
    let root: &File = stage.root.insert(open_at(
        &destination,
        Path::new(&stage.name),
        READ | OFlags::DIRECTORY,
        0,
    )?);
    let mut tree = Tree {
        root,
        stage_id: identity(&root.metadata()?),
        links: HashMap::new(),
        read_only: None,
    };
    tree.copy(&source, leaf, root, Path::new("item"))?;
    let published = super::first_free(name, |free| {
        Ok(fs::renameat_with(
            root,
            "item",
            &destination,
            free,
            RenameFlags::NOREPLACE,
        )?)
    })?;
    let read_only = tree.read_only;
    stage.root = None;
    if let Some((folder, permissions)) = read_only {
        folder.set_permissions(permissions)?;
    }
    Ok(published)
}

struct Stage<'a> {
    parent: &'a File,
    name: String,
    root: Option<File>,
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        // Only descend through the original descriptor, even if the hidden
        // directory was renamed or replaced during the copy.
        if let Some(root) = &self.root
            && let Err(error) = remove(root, OsStr::new("item"))
        {
            tracing::warn!(%error, "could not remove temporary copy");
        }
        if let Err(error) = fs::unlinkat(self.parent, &self.name, AtFlags::REMOVEDIR) {
            tracing::warn!(%error, "could not remove temporary copy directory");
        }
    }
}

fn remove(parent: &File, name: &OsStr) -> io::Result<()> {
    match fs::unlinkat(parent, name, AtFlags::empty()) {
        Err(Errno::NOENT) => return Ok(()),
        Err(Errno::ISDIR) => {}
        result => return Ok(result?),
    }
    let dir = open_at(parent, Path::new(name), READ | OFlags::DIRECTORY, 0)?;
    // A completed subtree may already have its original read-only mode.
    fs::fchmod(&dir, Mode::RWXU)?;
    children(&dir, |child| remove(&dir, child))?;
    Ok(fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?)
}

fn children(dir: &File, mut visit: impl FnMut(&OsStr) -> io::Result<()>) -> io::Result<()> {
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if bytes != b"." && bytes != b".." {
            visit(OsStr::from_bytes(bytes))?;
        }
    }
    Ok(())
}

struct Tree<'a> {
    root: &'a File,
    stage_id: (u64, u64),
    // Store paths relative to the staging directory, not an open fd per file.
    links: HashMap<(u64, u64), PathBuf>,
    /// The copied folder itself, if its owner may not write to it, and the permissions it is
    /// to have. Only a writable folder can be moved to another parent.
    read_only: Option<(File, Permissions)>,
}

impl Tree<'_> {
    fn copy(&mut self, src: &File, name: &OsStr, dst: &File, relative: &Path) -> io::Result<()> {
        let target = relative.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        // O_PATH with NOFOLLOW and RESOLVE_NO_SYMLINKS returns a descriptor
        // for the link itself, including a dangling one.
        let entry = open_at(src, Path::new(name), OFlags::PATH | OFlags::NOFOLLOW, 0)?;
        let meta = entry.metadata()?;
        let id = identity(&meta);
        if id == self.stage_id {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if !meta.is_dir() && meta.nlink() > 1 {
            if let Some(first) = self.links.get(&id) {
                let (dir, existing) = parent(self.root, first)?;
                return Ok(fs::linkat(dir, existing, dst, target, AtFlags::empty())?);
            }
            self.links.insert(id, relative.to_owned());
        }
        let times = Timestamps {
            last_access: Timespec {
                tv_sec: meta.atime(),
                tv_nsec: meta.atime_nsec(),
            },
            last_modification: Timespec {
                tv_sec: meta.mtime(),
                tv_nsec: meta.mtime_nsec(),
            },
        };
        if meta.is_symlink() {
            let link = fs::readlinkat(&entry, "", Vec::new())?;
            fs::symlinkat(link, dst, target)?;
            return Ok(fs::utimensat(
                dst,
                target,
                &times,
                AtFlags::SYMLINK_NOFOLLOW,
            )?);
        }
        if !meta.is_file() && !meta.is_dir() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let mut input = open_at(src, Path::new(name), READ, 0)?;
        if identity(&input.metadata()?) != id {
            return Err(io::Error::other("copy source changed"));
        }
        let output = if meta.is_dir() {
            fs::mkdirat(dst, target, Mode::RWXU)?;
            let dir = open_at(dst, Path::new(target), READ | OFlags::DIRECTORY, 0)?;
            children(&input, |child| {
                self.copy(&input, child, &dir, &relative.join(child))
            })?;
            dir
        } else {
            let mut file = open_at(dst, Path::new(target), CREATE, 0o600)?;
            io::copy(&mut input, &mut file)?;
            file
        };
        copy_xattrs(&input, &output)?;
        let mut permissions = meta.permissions();
        let is_moved = relative.parent() == Some(Path::new(""));
        let is_read_only = meta.is_dir() && is_moved && permissions.mode() & 0o200 == 0;
        if is_read_only {
            permissions.set_mode(permissions.mode() | 0o200);
        }
        output.set_permissions(permissions)?;
        fs::futimens(&output, &times)?;
        if is_read_only {
            self.read_only = Some((output, meta.permissions()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs as files, os::unix::net::UnixListener};

    #[test]
    fn hard_links_share_a_new_inode_with_the_original_attributes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let source = root.join("source");
        files::create_dir_all(source.join("nested")).unwrap();
        let original = create_new(&source.join("one"), 0o600).unwrap();
        fs::fsetxattr(&original, "user.test", b"value", fs::XattrFlags::empty()).unwrap();
        files::hard_link(source.join("one"), source.join("nested/two")).unwrap();

        copy_to_free(&source, &root, |_| "copy".to_owned()).unwrap();
        let first = open(&root.join("copy/one")).unwrap();
        let second = open(&root.join("copy/nested/two")).unwrap();
        let id = |file: &File| identity(&file.metadata().unwrap());
        assert_eq!(id(&first), id(&second));
        assert_ne!(id(&first), id(&original));
        let mut value = [0; 5];
        fs::fgetxattr(&second, "user.test", &mut value).unwrap();
        assert_eq!(&value, b"value");
    }

    #[test]
    fn unsupported_entry_discards_the_partial_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let source = root.join("source");
        files::create_dir_all(source.join("nested")).unwrap();
        let _socket = UnixListener::bind(source.join("nested/socket")).unwrap();
        let error = copy_to_free(&source, &root, |_| "copy".to_owned()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(files::read_dir(&root).unwrap().count(), 1);
        assert!(source.join("nested/socket").exists());
    }
}
