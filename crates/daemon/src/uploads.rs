//! Attachments to prompts are short-lived files that agents open by path.
//!
//! A client only ever names an image by its id. The prompt that reaches Claude ends with a
//! block that [`split`] recognises in the transcript, so the chat shows pictures, not paths.

use std::{
    fs::{self, File},
    future::poll_fn,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Mutex,
    time::{Duration, SystemTime},
};

use axum::{
    Json,
    body::{Body, HttpBody},
    extract::{self, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use protocol::{ImageKind, MAX_PROMPT_IMAGES, MAX_UPLOAD_BYTES, Upload};
use tokio::{process::Command, sync::Semaphore, time::timeout};
use uuid::Uuid;

use crate::{
    routes::ApiFailure,
    state::{Shared, lock},
};

/// No network references or active formats from a tool. Limit inline pictures to
/// one upload's worth per result, in addition to the normal text budget.
pub(crate) fn picture(pictures: &mut Vec<String>, data: &str) {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let raw = data.split_once(";base64,").map_or(data, |(_, raw)| raw);
    if pictures.len() >= MAX_PROMPT_IMAGES
        || raw.len() + pictures.iter().map(String::len).sum::<usize>() > MAX_UPLOAD_BYTES
    {
        return;
    }
    if let Ok(bytes) = STANDARD.decode(raw)
        && let Some(kind) = ImageKind::sniff(&bytes)
    {
        pictures.push(format!("data:{};base64,{raw}", kind.mime()));
    }
}

const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_TOTAL: u64 = 500 << 20;
/// What a write that was cut off leaves behind goes sooner.
const MAX_TEMPORARY_AGE: Duration = Duration::from_secs(3600);
const TEMPORARY: &str = "tmp";
/// How long a client may send nothing.
const STALL: Duration = Duration::from_secs(30);

/// Each upload is held in memory until it is complete.
static SLOTS: Semaphore = Semaphore::const_new(4);
/// Held while files are added and old ones removed.
static WRITING: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------- HTTP

#[derive(serde::Deserialize)]
pub struct Options {
    name: Option<String>,
}

/// Named uploads are files. The original endpoint still verifies every image.
pub async fn create(
    State(state): State<Shared>,
    extract::Query(options): extract::Query<Options>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<Upload>), ApiFailure> {
    let host = state.config.host;
    let _slot = SLOTS.acquire().await.map_err(|_| storage_failed(host))?;
    let too_large = format!("a file can have at most {} MB", MAX_UPLOAD_BYTES >> 20);
    let image = receive(&headers, body, MAX_UPLOAD_BYTES, &too_large).await?;
    let ext = if let Some(name) = options.name {
        format!("file.{}", safe_name(&name))
    } else {
        ImageKind::sniff(&image)
            .ok_or_else(|| {
                ApiFailure(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "only PNG, JPEG, GIF and WebP images can be attached".into(),
                )
            })?
            .extension()
            .to_owned()
    };
    let role = state.work().await?;
    let id = blocking(state.config.host, move || {
        let _role = role;
        store(&folder(&state.config.state_dir), &ext, &image)
    })
    .await?
    .map_err(|e| {
        tracing::error!("cannot store an image: {e}");
        storage_failed(host)
    })?;
    Ok((StatusCode::CREATED, Json(Upload { id })))
}

/// `GET /api/uploads/{id}`
pub async fn read(
    State(state): State<Shared>,
    extract::Path(id): extract::Path<String>,
) -> Result<Response, ApiFailure> {
    if is_document(&id) {
        let bytes = blocking(state.config.host, move || {
            let path = find_upload(&folder(&state.config.state_dir), &id)?;
            fs::read(path).ok()
        })
        .await?
        .ok_or_else(gone)?;
        return Ok((
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CONTENT_DISPOSITION, "attachment"),
            ],
            bytes,
        )
            .into_response());
    }
    let id = parse_id(&id)?;
    let found = blocking(state.config.host, move || {
        let image = fs::read(find(&folder(&state.config.state_dir), id)?).ok()?;
        Some((ImageKind::sniff(&image)?, image))
    });
    let (kind, image) = found.await?.ok_or_else(gone)?;
    let headers = [
        (header::CONTENT_TYPE, kind.mime()),
        // An id never gets other content, but it does expire.
        (header::CACHE_CONTROL, "private, max-age=86400, immutable"),
    ];
    Ok((headers, image).into_response())
}

/// `DELETE /api/uploads/{id}`, for an image removed before it was sent.
pub async fn delete(
    State(state): State<Shared>,
    extract::Path(id): extract::Path<String>,
) -> Result<StatusCode, ApiFailure> {
    if !is_document(&id) {
        parse_id(&id)?;
    }
    let role = state.work().await?;
    let removed = blocking(state.config.host, move || {
        let _role = role;
        let path = find_upload(&folder(&state.config.state_dir), &id)?;
        fs::remove_file(path).ok()
    });
    removed.await?.ok_or_else(gone)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Reads the body, but never keeps more than `limit`. Slightly larger ones are
/// read to the end: a browser that is still sending would not see the answer.
pub(crate) async fn receive(
    headers: &HeaderMap,
    mut body: Body,
    limit: usize,
    too_large: &str,
) -> Result<Vec<u8>, ApiFailure> {
    let too_large = || ApiFailure(StatusCode::PAYLOAD_TOO_LARGE, too_large.to_owned());
    let announced = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok());
    if announced.is_some_and(|len| len > 2 * limit) {
        return Err(too_large());
    }
    let (mut image, mut len) = (Vec::new(), 0);
    loop {
        let next = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx));
        let frame = timeout(STALL, next).await.map_err(|_| {
            ApiFailure(StatusCode::REQUEST_TIMEOUT, "the upload has stalled".into())
        })?;
        let Some(frame) = frame else { break };
        let frame = frame
            .map_err(|_| ApiFailure(StatusCode::BAD_REQUEST, "the upload was cut off".into()))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        len += data.len();
        if len <= limit {
            image.extend_from_slice(&data);
        } else {
            image = Vec::new();
        }
        if len > 2 * limit {
            break;
        }
    }
    if len > limit {
        return Err(too_large());
    }
    Ok(image)
}

fn parse_id(raw: &str) -> Result<Uuid, ApiFailure> {
    known_id(raw).ok_or_else(|| {
        ApiFailure(
            StatusCode::BAD_REQUEST,
            "that is not the id of an image".into(),
        )
    })
}

fn gone() -> ApiFailure {
    ApiFailure(
        StatusCode::NOT_FOUND,
        "the image has expired or was removed".into(),
    )
}

fn storage_failed(host: protocol::HostKind) -> ApiFailure {
    ApiFailure(
        StatusCode::INTERNAL_SERVER_ERROR,
        crate::config::host_text(host, "the image cannot be saved on the Mac"),
    )
}

async fn blocking<T: Send + 'static>(
    host: protocol::HostKind,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiFailure> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| storage_failed(host))
}

// ---------------------------------------------------------------- files

fn folder(state_dir: &Path) -> PathBuf {
    state_dir.join("uploads")
}

/// Accepts the plain lowercase hyphenated form only, which is safe as a file name.
fn known_id(raw: &str) -> Option<Uuid> {
    Uuid::parse_str(raw).ok().filter(|id| id.to_string() == raw)
}

/// Keep the extension without allowing a path or Claude mention syntax.
fn safe_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .rev()
        .take(128)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        "attachment".into()
    } else {
        clean.chars().rev().collect()
    }
}

pub(crate) fn is_document(id: &str) -> bool {
    id.split_once(".file.").is_some_and(|(uuid, name)| {
        known_id(uuid).is_some() && name.len() <= 128 && safe_name(name) == name
    })
}

fn find_upload(dir: &Path, id: &str) -> Option<PathBuf> {
    if is_document(id) {
        let path = dir.join(id);
        return path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
            .then_some(path);
    }
    find(dir, known_id(id)?)
}

fn parse_name(name: &str) -> Option<(Uuid, &str)> {
    let (id, extension) = name.split_once('.')?;
    let known = is_document(name)
        || extension == TEMPORARY
        || ImageKind::ALL.iter().any(|k| k.extension() == extension);
    known_id(id).filter(|_| known).map(|id| (id, extension))
}

/// A local image in an outside chat need not be an upload.
pub(crate) fn image_id(dir: &Path, path: &Path) -> Option<String> {
    if path.parent()? != folder(dir) {
        return None;
    }
    Some(parse_name(path.file_name()?.to_str()?)?.0.to_string())
}

fn find(folder: &Path, id: Uuid) -> Option<PathBuf> {
    ImageKind::ALL
        .iter()
        .map(|kind| folder.join(format!("{id}.{}", kind.extension())))
        .find(|path| path.symlink_metadata().is_ok_and(|meta| meta.is_file()))
}

fn store(folder: &Path, ext: &str, image: &[u8]) -> io::Result<String> {
    let _writing = lock(&WRITING);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)?;
    fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
    let id = Uuid::new_v4();
    let temporary = folder.join(format!("{id}.{TEMPORARY}"));
    let write = || {
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(image)?;
        fs::rename(&temporary, folder.join(format!("{id}.{ext}")))
    };
    write().inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })?;
    prune(folder, SystemTime::now(), MAX_TOTAL);
    Ok(if ext.starts_with("file.") {
        format!("{id}.{ext}")
    } else {
        id.to_string()
    })
}

/// Deletes what has expired. Called when the daemon starts; later, each upload does it.
pub fn clean_up(state_dir: &Path) {
    let _writing = lock(&WRITING);
    prune(&folder(state_dir), SystemTime::now(), MAX_TOTAL);
}

/// Deletes files that are too old, then the oldest until `max_total` bytes are left.
/// Anything not named like an upload is left alone.
fn prune(folder: &Path, now: SystemTime, max_total: u64) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    let mut kept = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((_, extension)) = name.to_str().and_then(parse_name) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else { continue };
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let max_age = if extension == TEMPORARY {
            MAX_TEMPORARY_AGE
        } else {
            MAX_AGE
        };
        // A time in the future gives an error and counts as new.
        if now.duration_since(modified).is_ok_and(|age| age > max_age) {
            let _ = fs::remove_file(entry.path());
        } else {
            kept.push((modified, meta.len(), entry.path()));
        }
    }
    kept.sort();
    let mut total: u64 = kept.iter().map(|(_, len, _)| len).sum();
    for (_, len, path) in kept {
        if total <= max_total {
            break;
        }
        if fs::remove_file(path).is_ok() {
            total -= len;
        }
    }
}

// ---------------------------------------------------------------- prompts

const OPEN: &str = "<cockpit_images>";
const CLOSE: &str = "</cockpit_images>";

/// The files of a prompt's images. Blocking.
pub fn resolve(config: &crate::config::Config, ids: &[String]) -> Result<Vec<PathBuf>, String> {
    if ids.len() > MAX_PROMPT_IMAGES {
        return Err(format!(
            "A message can have at most {MAX_PROMPT_IMAGES} images or files"
        ));
    }
    let folder = folder(&config.state_dir);
    // The CLI compares real paths.
    let folder = folder.canonicalize().unwrap_or(folder);
    ids.iter()
        .map(|id| {
            find_upload(&folder, id).ok_or_else(|| {
                crate::config::host_text(config.host, "An attached image or file is no longer on the Mac; remove it and attach it again")
            })
        })
        .collect()
}

/// The prompt as Claude gets it. For an `@` mention the CLI itself reads the file and
/// attaches the picture, so nothing depends on Claude deciding to open it. The path is
/// there as well, for "put this into the assets folder".
pub fn prompt(text: String, images: &[PathBuf]) -> String {
    if images.is_empty() {
        return text;
    }
    let mut prompt = format!(
        "{}\n\n{OPEN}\nFiles attached by the user, kept in temporary files:\n",
        text.trim_end()
    );
    for path in images {
        prompt += &format!("@\"{}\"\n", path.display());
    }
    prompt + CLOSE
}

/// Undoes [`prompt`]: the user's own text and the ids of the images.
pub fn split(text: &str) -> (&str, Vec<String>) {
    let ids = |list: &str| -> Vec<String> {
        list.lines()
            .filter_map(|line| {
                line.strip_prefix("@\"")?
                    .strip_suffix('"')?
                    .rsplit('/')
                    .next()
            })
            .filter_map(|name| {
                if is_document(name) {
                    Some(name.to_owned())
                } else {
                    Some(parse_name(name)?.0.to_string())
                }
            })
            .collect()
    };
    let parts = text
        .trim_end()
        .strip_suffix(CLOSE)
        .and_then(|rest| rest.rsplit_once(OPEN))
        .map(|(own, list)| (own.trim_end(), ids(list)));
    match parts {
        Some((own, ids)) if !ids.is_empty() => (own, ids),
        _ => (text, Vec::new()),
    }
}

/// Lets Claude reach the images, whatever the permission mode. Not only for prompts with
/// images: a later one may ask to do something with an earlier image.
pub fn allow(command: &mut Command, state_dir: &Path) {
    if let Ok(folder) = folder(state_dir).canonicalize() {
        command.arg("--add-dir").arg(folder);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "2b1f7c3e-0c5e-4d83-9f0a-6a5b1d1c9e10";

    #[test]
    fn files_keep_their_extension_but_never_choose_a_path() {
        let id = format!("{ID}.file.{}", safe_name("../a#b\".pdf"));
        assert!(is_document(&id) && id.ends_with(".pdf") && !id.contains('/'));
        assert!(!is_document(&format!("{ID}.file.../x")));
        let prompt = prompt("inspect".into(), &[PathBuf::from(&id)]);
        assert_eq!(split(&prompt), ("inspect", vec![id]));
    }

    #[test]
    fn prompts_and_back() {
        let path = PathBuf::from(format!("/Users/x y/.cockpit/uploads/{ID}.png"));
        let sent = prompt("look <here>\n".into(), &[path.clone(), path.clone()]);
        assert!(sent.contains(&format!("\n@\"{}\"\n", path.display())));
        assert_eq!(split(&sent), ("look <here>", vec![ID.into(), ID.into()]));
        assert_eq!(
            split(&prompt(String::new(), &[path])),
            ("", vec![ID.into()])
        );
        assert_eq!(prompt("as is \n".into(), &[]), "as is \n");
        for other in [
            "plain",
            "</cockpit_images>",
            "a <cockpit_images>\n@\"/etc/passwd\"\n</cockpit_images>",
            "<cockpit_images> is a tag",
        ] {
            assert_eq!(split(other), (other, vec![]));
        }
    }

    #[test]
    fn names() {
        for good in ["png", "jpg", "gif", "webp", "tmp"] {
            assert!(parse_name(&format!("{ID}.{good}")).is_some());
        }
        for bad in [
            ID.to_owned(),
            format!("{ID}.svg"),
            format!("{ID}.png.png"),
            format!("{}.png", ID.to_uppercase()),
            "../x.png".into(),
            ".png".into(),
        ] {
            assert!(parse_name(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn old_and_surplus_files_go() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let hours = |n: u64| Duration::from_secs(n * 3600);
        let add = |extension: &str, age: Duration| {
            let path = dir.path().join(format!("{}.{extension}", Uuid::new_v4()));
            fs::write(&path, [0; 100]).unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            file.set_modified(now - age).unwrap();
            path
        };
        let expired = add("png", hours(7 * 24 + 1));
        let cut_off = add("tmp", hours(2));
        let [oldest, older, newer] = [30, 20, 10].map(|age| add("jpg", hours(age)));
        let foreign = dir.path().join("notes.png");
        fs::write(&foreign, "x").unwrap();
        let left = || -> Vec<bool> {
            [&expired, &cut_off, &oldest, &older, &newer, &foreign]
                .map(|path| path.exists())
                .into()
        };
        prune(dir.path(), now, 300);
        assert_eq!(left(), [false, false, true, true, true, true]);
        prune(dir.path(), now, 299);
        assert_eq!(left(), [false, false, false, true, true, true]);
        prune(dir.path(), now, 0);
        assert_eq!(left(), [false, false, false, false, false, true]);
        prune(&dir.path().join("missing"), now, 0);
    }
}
