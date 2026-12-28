//! The files of the Mac, for a device that has none of its own: everything in the home folder,
//! except what belongs to the daemon itself. Nothing is ever replaced or deleted for good.
//!
//! Every path from a client goes through [`Area`]. Names of files are not logged.

pub mod picture;
mod serve;
mod sheets;
pub mod text;
pub mod trash;
mod upload;

use std::{
    ffi::CString,
    fs, io,
    os::{
        macos::fs::MetadataExt as _,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use axum::{
    Json,
    extract::{Query, State, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
};
use protocol::{
    FileEntry, FileKind, FileName, FolderListing, PlaceFile, StoredFile, TrashFile, is_document,
};
use serde::Deserialize;
use tokio::{sync::Semaphore, time::timeout};

pub use serve::{Framed, Tickets, preview, serve, ticket};
pub use upload::upload;

use crate::{
    routes::{ApiFailure, Reply, bad_request, blocking, parsed},
    state::{AppState, Shared, millis},
};

/// More is of no use on a screen.
const MAX_ENTRIES: usize = 5_000;
const MAX_SCANNED: usize = 100_000;
const MAX_NAME: usize = 255;
/// While macOS asks the user about a folder, whoever looks into it is kept waiting. These
/// limits keep that from using up all threads.
const PATIENCE: Duration = Duration::from_secs(12);
static SLOTS: Semaphore = Semaphore::const_new(8);
/// Workbooks take the most time and memory, so they wait only for each other.
static WORKBOOKS: Semaphore = Semaphore::const_new(2);

/// Agents work in these. Only pictures and documents are read from them.
const TEMPORARY: [&str; 2] = ["/private/tmp", "/private/var/folders"];

/// What macOS puts into a home folder, and what holds the settings of everything else.
const SYSTEM_FOLDERS: [&str; 14] = [
    "Applications",
    "Desktop",
    "Documents",
    "Downloads",
    "Library",
    "Movies",
    "Music",
    "Pictures",
    "Public",
    "Sites",
    ".Trash",
    ".cockpit",
    ".config",
    ".ssh",
];

/// `<sys/fcntl.h>`, `<sys/stdio.h>` and `<sys/stat.h>`; not all of them are in `libc`.
const RENAME_SWAP: libc::c_uint = 0x2;
const RENAME_EXCL: libc::c_uint = 0x4;
const RENAME_NOFOLLOW_ANY: libc::c_uint = 0x10;
const UF_HIDDEN: u32 = 0x8000;

// ---------------------------------------------------------------- HTTP

#[derive(Deserialize)]
pub struct ListQuery {
    path: Option<PathBuf>,
    #[serde(default)]
    hidden: bool,
}

/// `GET /api/files`
pub async fn list(
    State(state): State<Shared>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Reply<FolderListing> {
    let ListQuery { path, hidden } = parsed(query)?;
    work(move || {
        let area = Area::new(&state);
        let folder = area.folder(path.as_deref().unwrap_or(&state.config.home))?;
        area.list(&folder, hidden)
    })
    .await
    .map(Json)
}

/// `POST /api/files/folder`
pub async fn new_folder(
    State(state): State<Shared>,
    body: Result<Json<FileName>, JsonRejection>,
) -> Reply<StoredFile> {
    let FileName { path, name } = json(body)?;
    work(move || {
        check_name(&name)?;
        let folder = Area::new(&state).folder(Path::new(&path))?;
        fs::create_dir(folder.join(&name)).map_err(|e| failed(&e))?;
        Ok(Json(StoredFile { name }))
    })
    .await
}

/// `POST /api/files/rename`
pub async fn rename(
    State(state): State<Shared>,
    body: Result<Json<FileName>, JsonRejection>,
) -> Reply<StoredFile> {
    let FileName { path, name } = json(body)?;
    work(move || {
        check_name(&name)?;
        let from = Area::new(&state).movable(Path::new(&path))?;
        let to = from.with_file_name(&name);
        move_to(&from, &to)
            .or_else(|e| {
                // Only the case differs, which most Macs take for the same name.
                let same = |a: &Path, b: &Path| Some(id(a)? == id(b)?);
                let old = from.file_name().unwrap_or_default().to_string_lossy();
                if e.kind() == io::ErrorKind::AlreadyExists
                    && old.to_lowercase() == name.to_lowercase()
                    && same(&from, &to) == Some(true)
                {
                    return fs::rename(&from, &to);
                }
                Err(e)
            })
            .map_err(|e| failed(&e))?;
        Ok(Json(StoredFile { name }))
    })
    .await
}

/// `POST /api/files/move`
pub async fn move_into(
    State(state): State<Shared>,
    body: Result<Json<PlaceFile>, JsonRejection>,
) -> Reply<StoredFile> {
    let wanted = json(body)?;
    work(move || {
        let (from, into, name) = Area::new(&state).pair(&wanted)?;
        move_to(&from, &into.join(&name)).map_err(|e| match e.raw_os_error() {
            Some(libc::EXDEV) => bad_request("This is on another disk. Copy it on the Mac."),
            _ => failed(&e),
        })?;
        Ok(Json(StoredFile { name }))
    })
    .await
}

/// `POST /api/files/copy`
pub async fn copy_into(
    State(state): State<Shared>,
    body: Result<Json<PlaceFile>, JsonRejection>,
) -> Reply<StoredFile> {
    let wanted = json(body)?;
    work(move || {
        let (from, into, name) = Area::new(&state).pair(&wanted)?;
        let is_duplicate = from.parent() == Some(&into);
        let name = clone_to_free(&from, &into, &name, is_duplicate).map_err(|e| {
            match e.raw_os_error() {
                Some(libc::EXDEV | libc::ENOTSUP) => bad_request(
                    "This disk cannot copy it at once, so nothing was copied. Copy it on the Mac.",
                ),
                _ => failed(&e),
            }
        })?;
        Ok(Json(StoredFile { name }))
    })
    .await
}

/// `POST /api/files/trash`
pub async fn trash(
    State(state): State<Shared>,
    body: Result<Json<TrashFile>, JsonRejection>,
) -> Result<StatusCode, ApiFailure> {
    let TrashFile { path } = json(body)?;
    work(move || {
        let path = Area::new(&state).movable(Path::new(&path))?;
        let home = &state.config.home;
        if path.starts_with(home.join(".Trash")) {
            return Err(bad_request("This is in the Trash already"));
        }
        trash::put(&path, home).map_err(|e| failed(&e))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

fn json<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiFailure> {
    body.map(|Json(body)| body)
        .map_err(|e| ApiFailure(e.status(), e.body_text()))
}

/// Runs what touches the disk, but does not wait for it forever.
async fn work<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, ApiFailure> + Send + 'static,
) -> Result<T, ApiFailure> {
    work_in(&SLOTS, task).await
}

async fn work_in<T: Send + 'static>(
    slots: &'static Semaphore,
    task: impl FnOnce() -> Result<T, ApiFailure> + Send + 'static,
) -> Result<T, ApiFailure> {
    let done = timeout(PATIENCE, async {
        let slot = slots.acquire().await;
        blocking(move || {
            let _slot = slot;
            task()
        })
        .await?
    });
    done.await.unwrap_or_else(|_| {
        Err(ApiFailure(
            StatusCode::GATEWAY_TIMEOUT,
            "The Mac takes too long. It may be showing a question whether cockpit may use this \
             folder: allow it there, then try again."
                .into(),
        ))
    })
}

// ---------------------------------------------------------------- what can be reached

fn missing() -> ApiFailure {
    bad_request("There is no such file or folder in your home folder")
}

fn failed(e: &io::Error) -> ApiFailure {
    tracing::debug!("a file operation failed: {e}");
    let (status, text) = match e.raw_os_error() {
        // How macOS says that the user has not allowed it, for Documents and the like.
        Some(libc::EPERM) => (
            StatusCode::FORBIDDEN,
            "macOS does not let cockpit do this. On the Mac, open System Settings, Privacy & \
             Security, Files & Folders and allow cockpit there, or add it to Full Disk Access. \
             Then try again."
                .into(),
        ),
        Some(libc::EACCES) => (
            StatusCode::FORBIDDEN,
            "Your user on the Mac has no permission for this".into(),
        ),
        Some(libc::EEXIST | libc::ENOTEMPTY) => (
            StatusCode::CONFLICT,
            "There is already something with this name".into(),
        ),
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP) => return missing(),
        Some(libc::ENAMETOOLONG) => return bad_request("This name is too long"),
        Some(libc::ENOSPC | libc::EDQUOT) => (
            StatusCode::INSUFFICIENT_STORAGE,
            "The disk of the Mac is full".into(),
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("The Mac could not do this: {e}"),
        ),
    };
    ApiFailure(status, text)
}

fn check_name(name: &str) -> Result<(), ApiFailure> {
    let is_bad = name.trim().is_empty()
        || matches!(name, "." | "..")
        || name.contains(|c: char| c == '/' || c.is_control());
    if is_bad {
        return Err(bad_request("This name cannot be used"));
    }
    if name.len() > MAX_NAME {
        return Err(bad_request("This name is too long"));
    }
    Ok(())
}

/// What a file is, whatever it is called: names can differ in case and still be the same.
pub(crate) type Id = (u64, u64);

pub(crate) fn id_of(meta: &fs::Metadata) -> Id {
    (meta.dev(), meta.ino())
}

/// Of the entry itself, not of what a link leads to.
fn id(path: &Path) -> Option<Id> {
    path.symlink_metadata().ok().map(|meta| id_of(&meta))
}

/// What no view of the files may show, whatever it is called there.
pub(crate) fn closed_files(state: &AppState) -> Vec<Id> {
    Area::new(state).secret
}

struct Area<'a> {
    state: &'a AppState,
    /// Files with keys in them: the daemon's own, and those of the CLI.
    secret: Vec<Id>,
}

impl<'a> Area<'a> {
    fn new(state: &'a AppState) -> Self {
        let config = &state.config;
        let secret = [
            config.home.join(".cockpit"),
            config.state_dir.clone(),
            config.claude_json.clone(),
            config.claude_dir.join(".credentials.json"),
        ];
        let secret = secret.iter().chain(&config.env_file);
        // A link and what it leads to.
        let secret = secret.flat_map(|path| [id(path), path.metadata().ok().map(|m| id_of(&m))]);
        Self {
            state,
            secret: secret.flatten().collect(),
        }
    }

    /// The real path of something in the home folder, or of that itself.
    fn reach(&self, path: &Path) -> Result<PathBuf, ApiFailure> {
        if !path.is_absolute() {
            return Err(missing());
        }
        let real = path.canonicalize().map_err(|e| match e.kind() {
            io::ErrorKind::PermissionDenied => failed(&e),
            _ => missing(),
        })?;
        if !real.starts_with(&self.state.config.home) {
            return Err(missing());
        }
        self.refuse_secret(&real)?;
        Ok(real)
    }

    /// The same for what is only read, which can also be a document that an agent has left in a
    /// temporary folder.
    fn readable(&self, path: &Path) -> Result<PathBuf, ApiFailure> {
        if let Ok(real) = path.canonicalize()
            && path.is_absolute()
            && is_document(&real.to_string_lossy())
            && TEMPORARY.iter().any(|dir| real.starts_with(dir))
        {
            self.refuse_secret(&real)?;
            // A hard link can give keys any name.
            if id(&real).is_some_and(|id| self.secret.contains(&id)) {
                return Err(missing());
            }
            return Ok(real);
        }
        self.reach(path)
    }

    fn refuse_secret(&self, path: &Path) -> Result<(), ApiFailure> {
        let home = &self.state.config.home;
        let mut parts = path.ancestors().take_while(|part| part.starts_with(home));
        if parts.any(|part| id(part).is_some_and(|id| self.secret.contains(&id))) {
            return Err(ApiFailure(
                StatusCode::FORBIDDEN,
                "This holds keys and settings of cockpit or Claude Code, so it stays closed here"
                    .into(),
            ));
        }
        Ok(())
    }

    fn folder(&self, path: &Path) -> Result<PathBuf, ApiFailure> {
        self.reach(path).and_then(|real| {
            let is_folder = real.is_dir();
            is_folder.then_some(real).ok_or_else(missing)
        })
    }

    /// Something that may get another name or go to the Trash. Of a link, that is the link.
    fn movable(&self, path: &Path) -> Result<PathBuf, ApiFailure> {
        let fixed = || {
            ApiFailure(
                StatusCode::FORBIDDEN,
                "This folder has to stay as it is: macOS, cockpit or an open project needs it"
                    .into(),
            )
        };
        let config = &self.state.config;
        if path.canonicalize().is_ok_and(|real| real == config.home) {
            return Err(fixed());
        }
        let (parent, name) = path.parent().zip(path.file_name()).ok_or_else(missing)?;
        let entry = self.reach(parent)?.join(name);
        self.refuse_secret(&entry)?;
        let entry_id = id_of(&entry.symlink_metadata().map_err(|e| failed(&e))?);

        let mut needed = self.state.opened.paths();
        needed.extend(SYSTEM_FOLDERS.map(|name| config.home.join(name)));
        needed
            .extend([&config.watch_root, &config.claude_dir, &config.state_dir].map(Clone::clone));
        needed.extend(config.env_file.clone());
        // With all folders above them.
        let mut needed = needed.iter().flat_map(|path| {
            let above = path.ancestors();
            above.take_while(|part| part.starts_with(&config.home))
        });
        if needed.any(|part| id(part) == Some(entry_id)) {
            return Err(fixed());
        }
        Ok(entry)
    }

    /// What is to go into a folder, that folder, and the name it has.
    fn pair(&self, wanted: &PlaceFile) -> Result<(PathBuf, PathBuf, String), ApiFailure> {
        let from = self.movable(Path::new(&wanted.path))?;
        let into = self.folder(Path::new(&wanted.into))?;
        // By what it is, as the case of names can differ.
        let from_id = id(&from);
        if from_id.is_some() && into.ancestors().any(|part| id(part) == from_id) {
            return Err(bad_request("A folder cannot go into itself"));
        }
        let name = from.file_name().and_then(|name| name.to_str());
        let name = name.ok_or_else(missing)?.to_owned();
        Ok((from, into, name))
    }

    fn list(&self, folder: &Path, hidden: bool) -> Result<FolderListing, ApiFailure> {
        let found = fs::read_dir(folder).map_err(|e| failed(&e))?;
        let mut entries: Vec<FileEntry> = found
            .take(MAX_SCANNED)
            .flatten()
            .filter_map(|entry| self.describe(&entry))
            .filter(|entry| hidden || !entry.hidden)
            .collect();
        entries.sort_by_cached_key(|e| (e.kind != FileKind::Folder, e.name.to_lowercase()));
        let total = entries.len() as u32;
        entries.truncate(MAX_ENTRIES);
        let text = |path: &Path| path.to_string_lossy().into_owned();
        Ok(FolderListing {
            home: text(&self.state.config.home),
            path: text(folder),
            entries,
            total,
        })
    }

    /// `None` for what is not to be seen here at all.
    fn describe(&self, entry: &fs::DirEntry) -> Option<FileEntry> {
        let name = entry.file_name().into_string().ok()?;
        let mut meta = entry.metadata().ok()?;
        if self.secret.contains(&id_of(&meta)) || upload::is_temporary(&name) {
            return None;
        }
        let hidden = name.starts_with('.') || meta.st_flags() & UF_HIDDEN != 0;
        let is_link = meta.is_symlink();
        let mut leads_out = false;
        if is_link {
            let target = self.reach(&entry.path()).ok();
            match target.and_then(|real| real.metadata().ok()) {
                Some(target) => meta = target,
                None => leads_out = true,
            }
        }
        Some(FileEntry {
            name,
            kind: match () {
                () if leads_out => FileKind::Other,
                () if meta.is_dir() => FileKind::Folder,
                () if meta.is_file() => FileKind::File,
                () => FileKind::Other,
            },
            size: if meta.is_file() { meta.len() } else { 0 },
            modified_ms: meta.modified().map_or(0, millis),
            hidden,
        })
    }
}

pub(crate) fn project_area(state: &AppState, path: &Path) -> Result<(), ApiFailure> {
    let area = Area::new(state);
    for name in ["CLAUDE.md", "AGENTS.md"] {
        area.refuse_secret(&path.join(name))?;
    }
    Ok(())
}

/// Never replaces anything, and follows no link that has appeared meanwhile.
pub(crate) fn move_to(from: &Path, to: &Path) -> io::Result<()> {
    rename_safely(from, to, RENAME_EXCL)
}

/// Keep both versions when exchanging project instructions with a prepared file.
pub(crate) fn swap(from: &Path, to: &Path) -> io::Result<()> {
    rename_safely(from, to, RENAME_SWAP)
}

fn rename_safely(from: &Path, to: &Path, operation: libc::c_uint) -> io::Result<()> {
    let text = |path: &Path| CString::new(path.as_os_str().as_bytes());
    let (from, to) = (text(from)?, text(to)?);
    let flags = operation | RENAME_NOFOLLOW_ANY;
    // SAFETY: both are strings that outlive the call.
    match unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Moves something to a name that is free, such as `a 2.txt`, and returns that.
fn move_to_free(from: &Path, folder: &Path, name: &str) -> io::Result<String> {
    for n in 1.. {
        let free = numbered(name, n);
        match move_to(from, &folder.join(&free)) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 10_000 => {}
            result => return result.map(|()| free),
        }
    }
    unreachable!()
}

/// A copy that shares its content with the original until one of them changes, so that even a
/// large folder takes no time and no room. Of a link, it copies the link.
fn clone_to_free(from: &Path, folder: &Path, name: &str, is_duplicate: bool) -> io::Result<String> {
    const CLONE_NOFOLLOW: u32 = 1;
    let text = |path: &Path| CString::new(path.as_os_str().as_bytes());
    let source = text(from)?;
    for n in 1.. {
        let free = match is_duplicate {
            true => duplicate(name, n),
            false => numbered(name, n),
        };
        let to = text(&folder.join(&free))?;
        // SAFETY: both are strings that outlive the call.
        if unsafe { libc::clonefile(source.as_ptr(), to.as_ptr(), CLONE_NOFOLLOW) } == 0 {
            return Ok(free);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::AlreadyExists || n >= 10_000 {
            return Err(e);
        }
    }
    unreachable!()
}

/// `a copy.txt`, `a copy 2.txt` and so on, as in the Finder.
fn duplicate(name: &str, n: u32) -> String {
    let end = if n < 2 {
        " copy".to_owned()
    } else {
        format!(" copy {n}")
    };
    with_end(name, &end)
}

/// `a.txt`, `a 2.txt`, `a 3.txt` and so on, as in the Finder.
fn numbered(name: &str, n: u32) -> String {
    if n < 2 {
        return name.to_owned();
    }
    with_end(name, &format!(" {n}"))
}

/// Puts something between a name and its extension.
fn with_end(name: &str, end: &str) -> String {
    let (stem, extension) = match name.rfind('.') {
        Some(at) if at > 0 && name.len() - at <= 16 => name.split_at(at),
        _ => (name, ""),
    };
    let end = format!("{end}{extension}");
    let room = stem.floor_char_boundary(MAX_NAME - end.len());
    format!("{}{end}", &stem[..room])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_names() {
        for (name, second) in [
            ("a.txt", "a 2.txt"),
            ("a", "a 2"),
            (".env", ".env 2"),
            ("a.tar.gz", "a.tar 2.gz"),
            ("Vol. 1 of the long story", "Vol. 1 of the long story 2"),
        ] {
            assert_eq!(numbered(name, 1), name);
            assert_eq!(numbered(name, 2), second);
        }
        assert_eq!(duplicate("a.txt", 1), "a copy.txt");
        assert_eq!(duplicate("a", 3), "a copy 3");
        let long = format!("{}.txt", "\u{e9}".repeat(125));
        let next = numbered(&long, 12);
        assert!(next.len() <= MAX_NAME && next.ends_with("\u{e9} 12.txt"));
    }

    #[test]
    fn names() {
        for bad in ["", " ", ".", "..", "a/b", "/", "a\0", "a\nb"] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
        assert!(check_name(&"a".repeat(256)).is_err());
        for good in ["a", ".env", "...", "a b", "caf\u{e9}.txt", "a%2Fb"] {
            assert!(check_name(good).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn moving_never_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        for name in ["a.txt", "b.txt"] {
            fs::write(dir.join(name), name).unwrap();
        }
        assert!(move_to(&dir.join("a.txt"), &dir.join("b.txt")).is_err());
        let name = move_to_free(&dir.join("a.txt"), &dir, "b.txt").unwrap();
        assert_eq!(name, "b 2.txt");
        assert_eq!(fs::read(dir.join("b.txt")).unwrap(), b"b.txt");
        assert_eq!(fs::read(dir.join(name)).unwrap(), b"a.txt");
    }
}
