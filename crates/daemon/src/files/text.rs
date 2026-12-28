//! Editing a text file. What is saved takes the place of the file at once and only if nobody
//! has changed that since it was read.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        macos::fs::MetadataExt as _,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};

use axum::{
    Json,
    extract::{Query, State, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
};
use protocol::{LineEnding, MAX_TEXT_FILE, SaveText, SavedText, TextFile};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    Area, check_name, failed, json, missing, move_to,
    serve::open,
    swap,
    upload::{TEMPORARY, Temporary},
    work,
};
use crate::{
    routes::{ApiFailure, Reply, bad_request, parsed},
    state::Shared,
};

/// JSON can take six bytes for one.
pub const MAX_BODY: usize = 6 * MAX_TEXT_FILE + (64 << 10);
const MARK: &[u8] = "\u{feff}".as_bytes();
/// `<sys/stat.h>`: locked in the Finder, or only to be written at its end.
const FIXED: u32 = 0x2 | 0x4 | 0x2_0000 | 0x4_0000;

#[derive(Deserialize)]
pub struct TextQuery {
    path: PathBuf,
    known: Option<String>,
}

/// `GET /api/files/text`
pub async fn read(
    State(state): State<Shared>,
    query: Result<Query<TextQuery>, QueryRejection>,
) -> Reply<TextFile> {
    let TextQuery { path, known } = parsed(query)?;
    work(move || {
        let area = Area::new(&state);
        let Some(real) = existing(&area, &path)? else {
            return Ok(Json(TextFile::default()));
        };
        let (file, meta) = open(&real)?;
        let bytes = all(&file)?;
        let version = version(&bytes);
        if known.as_ref() == Some(&version) {
            return Ok(Json(TextFile {
                version: Some(version),
                ..TextFile::default()
            }));
        }
        let text = decode(&bytes)?;
        Ok(Json(TextFile {
            version: Some(version),
            ending: LineEnding::of(text),
            text: Some(text.to_owned()),
            locked: locked(&real, &meta).map(str::to_owned),
        }))
    })
    .await
}

/// `PUT /api/files/text`
pub async fn save(
    State(state): State<Shared>,
    body: Result<Json<SaveText>, JsonRejection>,
) -> Reply<SavedText> {
    let wanted = json(body)?;
    if wanted.text.len() > MAX_TEXT_FILE {
        return Err(too_large());
    }
    work(move || {
        let area = Area::new(&state);
        let path = Path::new(&wanted.path);
        let real = existing(&area, path)?;
        let version = match (real, &wanted.version) {
            (Some(real), Some(known)) => replace(&real, known, &wanted.text)?,
            (None, None) => create(&area, path, &wanted.text)?,
            _ => return Err(changed()),
        };
        Ok(Json(SavedText { version }))
    })
    .await
}

fn changed() -> ApiFailure {
    let text = "The file has been changed meanwhile, so nothing was saved";
    ApiFailure(StatusCode::CONFLICT, text.into())
}

fn too_large() -> ApiFailure {
    let text = format!("Files up to {} MB can be edited here", MAX_TEXT_FILE >> 20);
    ApiFailure(StatusCode::PAYLOAD_TOO_LARGE, text)
}

/// The real path of the file, or `None` if only its folder is there.
fn existing(area: &Area, path: &Path) -> Result<Option<PathBuf>, ApiFailure> {
    if path.is_absolute() && path.symlink_metadata().is_err_and(is_missing) {
        let (folder, name) = path.parent().zip(path.file_name()).ok_or_else(missing)?;
        // The folder can have gone with it.
        if folder.symlink_metadata().is_err_and(is_missing) {
            return Err(missing());
        }
        area.folder(folder)?;
        check_name(name.to_str().ok_or_else(missing)?)?;
        return Ok(None);
    }
    if area.readable(path).is_ok() && area.reach(path).is_err() {
        return Err(bad_request(
            "Only files in your home folder can be edited here",
        ));
    }
    area.reach(path).map(Some)
}

fn is_missing(e: io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
}

fn all(file: &File) -> Result<Vec<u8>, ApiFailure> {
    let mut bytes = Vec::new();
    let mut limited = file.take((MAX_TEXT_FILE + MARK.len()) as u64 + 1);
    limited.read_to_end(&mut bytes).map_err(|e| failed(&e))?;
    let text = bytes.strip_prefix(MARK).unwrap_or(&bytes);
    if text.len() > MAX_TEXT_FILE {
        return Err(too_large());
    }
    Ok(bytes)
}

fn version(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Exactly, or not at all: what is not shown as it is would be saved as something else.
fn decode(bytes: &[u8]) -> Result<&str, ApiFailure> {
    let text = std::str::from_utf8(bytes.strip_prefix(MARK).unwrap_or(bytes));
    text.ok()
        .filter(|text| !text.contains('\0'))
        .ok_or_else(|| {
            bad_request("This file is not plain text in UTF-8, so it cannot be edited here")
        })
}

/// Why this file cannot be saved.
fn locked(path: &Path, meta: &fs::Metadata) -> Option<&'static str> {
    // SAFETY: it only reads the string.
    let may_write = |path: &Path| {
        std::ffi::CString::new(path.as_os_str().as_bytes())
            .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::W_OK) } == 0)
    };
    // SAFETY: it has no arguments and cannot fail.
    let me = unsafe { libc::geteuid() };
    if meta.st_flags() & FIXED != 0 {
        return Some("This file is locked on the Mac, so it can only be read");
    }
    if meta.uid() != me {
        return Some("This file belongs to another user of the Mac, so it can only be read");
    }
    if !may_write(path) {
        return Some("This file is read-only on the Mac, so it can only be read");
    }
    let is_open = path.parent().is_some_and(may_write);
    (!is_open).then_some("The folder of this file is read-only on the Mac")
}

/// A new file beside the one that it is for.
fn beside(path: &Path, mode: u32) -> io::Result<(Temporary, File)> {
    let name = format!("{TEMPORARY}{}", Uuid::new_v4());
    let temporary = Temporary(path.with_file_name(name));
    let file = File::options()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW_ANY)
        .open(&temporary.0)?;
    Ok((temporary, file))
}

fn create(area: &Area, path: &Path, text: &str) -> Result<String, ApiFailure> {
    let (folder, name) = path.parent().zip(path.file_name()).ok_or_else(missing)?;
    let path = area.folder(folder)?.join(name);
    let write = || {
        let (temporary, mut file) = beside(&path, 0o666)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        move_to(&temporary.0, &path)
    };
    write().map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => changed(),
        _ => failed(&e),
    })?;
    Ok(version(text.as_bytes()))
}

fn replace(path: &Path, known: &str, text: &str) -> Result<String, ApiFailure> {
    let (before, meta) = open(path)?;
    let old = all(&before)?;
    if version(&old) != known {
        return Err(changed());
    }
    decode(&old)?;
    if let Some(why) = locked(path, &meta) {
        return Err(ApiFailure(StatusCode::FORBIDDEN, why.into()));
    }
    let mark = if old.starts_with(MARK) { MARK } else { &[] };
    let new = [mark, text.as_bytes()].concat();
    if new == old {
        return Ok(version(&new));
    }
    let (temporary, mut file) = beside(path, 0o600).map_err(|e| failed(&e))?;
    let write = |file: &mut File| {
        file.write_all(&new)?;
        copy_attributes(&before, &meta, file)?;
        file.sync_all()
    };
    write(&mut file).map_err(|e| failed(&e))?;
    exchange(&temporary, path, known)?;
    Ok(version(&new))
}

/// Mode, group, access list and extended attributes, such as the tags of the Finder.
fn copy_attributes(from: &File, meta: &fs::Metadata, to: &File) -> io::Result<()> {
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
    if to.metadata()?.gid() != meta.gid() {
        std::os::unix::fs::fchown(to, None, Some(meta.gid()))?;
    }
    // Last, as a change of the group takes bits away.
    to.set_permissions(meta.permissions())
}

/// Changes places with the file, so that a version that has come meanwhile is in hand and can go
/// back.
fn exchange(new: &Temporary, path: &Path, known: &str) -> Result<(), ApiFailure> {
    let gone = |e: io::Error| match e.kind() {
        io::ErrorKind::NotFound => changed(),
        _ => failed(&e),
    };
    swap(&new.0, path).map_err(gone)?;
    let is_known = open(&new.0)
        .and_then(|(file, _)| all(&file))
        .is_ok_and(|bytes| version(&bytes) == known);
    if is_known {
        return Ok(());
    }
    swap(&new.0, path).map_err(|e| {
        // The other version stays beside the file rather than going with the temporary one.
        let kept = path.with_file_name(format!("{}.changed", Uuid::new_v4()));
        let _ = move_to(&new.0, &kept);
        failed(&e)
    })?;
    Err(changed())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        (dir, path)
    }

    #[test]
    fn a_version_that_comes_in_between_goes_back() {
        let (_dir, dir) = folder();
        let path = dir.join("a.txt");
        fs::write(&path, "theirs").unwrap();
        let (temporary, mut file) = beside(&path, 0o600).unwrap();
        file.write_all(b"mine").unwrap();
        let failure = exchange(&temporary, &path, &version(b"before")).unwrap_err();
        assert_eq!(failure.0, StatusCode::CONFLICT);
        drop(temporary);
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn only_exact_text() {
        assert_eq!(decode(b"\xef\xbb\xbfa\r\n").unwrap(), "a\r\n");
        assert_eq!(decode(b"").unwrap(), "");
        for odd in [&b"caf\xe9"[..], b"a\0b", b"\xff\xfea\0"] {
            assert!(decode(odd).is_err(), "{odd:?}");
        }
    }
}
