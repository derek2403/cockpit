//! Taking in files. Each is written beside its place under a name of its own, so that a cut
//! off one never looks like the file.

use std::{
    fs,
    future::poll_fn,
    path::{Path, PathBuf},
    pin::Pin,
    time::{Duration, SystemTime},
};

use axum::{
    Json,
    body::{Body, HttpBody},
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode, header},
};
use protocol::{MAX_FILE_UPLOAD, StoredFile};
use serde::Deserialize;
use tokio::{io::AsyncWriteExt, sync::Semaphore, time::timeout};
use uuid::Uuid;

use super::{Area, check_name, failed, move_to_free, work};
use crate::{
    routes::{ApiFailure, bad_request, parsed},
    safe_fs,
    state::Shared,
};

pub(super) const TEMPORARY: &str = ".cockpit-upload-";
/// What a killed daemon leaves behind goes at the next upload into the folder.
const MAX_TEMPORARY_AGE: Duration = Duration::from_secs(3600);
/// How long a client may send nothing.
const STALL: Duration = Duration::from_secs(30);

static SLOTS: Semaphore = Semaphore::const_new(4);

#[derive(Deserialize)]
pub struct UploadQuery {
    path: PathBuf,
    name: String,
}

/// Gone with its last owner, unless it has been moved to its place.
pub(super) struct Temporary(pub(super) PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = safe_fs::remove_file(&self.0);
    }
}

/// `POST /api/files/upload`
pub async fn upload(
    State(state): State<Shared>,
    query: Result<Query<UploadQuery>, QueryRejection>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<StoredFile>), ApiFailure> {
    let UploadQuery { path, name } = parsed(query)?;
    check_name(&name)?;
    let announced = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    if announced.is_some_and(|len| len > MAX_FILE_UPLOAD) {
        return Err(too_large());
    }
    let _slot = SLOTS.try_acquire().map_err(|_| {
        ApiFailure(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many uploads at once".into(),
        )
    })?;

    let host = state.config.host;
    let shared = state.clone();
    let (folder, temporary, file) = work(host, move || {
        let folder = Area::new(&state).folder(&path)?;
        let _role = state.work_blocking()?;
        clean_up(&folder);
        let temporary = Temporary(folder.join(format!("{TEMPORARY}{}", Uuid::new_v4())));
        let file = safe_fs::create_new(&temporary.0, 0o666).map_err(|e| failed(&e))?;
        Ok((folder, temporary, file))
    })
    .await?;
    receive(body, tokio::fs::File::from_std(file))
        .await
        .map_err(|e| super::file_error(host, e))?;
    let name = work(host, move || {
        let _role = shared.work_blocking()?;
        move_to_free(&temporary.0, &folder, &name).map_err(|e| failed(&e))
    })
    .await?;
    Ok((StatusCode::CREATED, Json(StoredFile { name })))
}

fn too_large() -> ApiFailure {
    let text = format!("A file can have at most {} GB", MAX_FILE_UPLOAD >> 30);
    ApiFailure(StatusCode::PAYLOAD_TOO_LARGE, text)
}

async fn receive(mut body: Body, mut file: tokio::fs::File) -> Result<(), ApiFailure> {
    let mut len = 0;
    loop {
        let next = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx));
        let frame = timeout(STALL, next).await.map_err(|_| {
            ApiFailure(StatusCode::REQUEST_TIMEOUT, "The upload has stalled".into())
        })?;
        let Some(frame) = frame else { break };
        let frame = frame.map_err(|_| bad_request("The upload was cut off"))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        len += data.len() as u64;
        if len > MAX_FILE_UPLOAD {
            return Err(too_large());
        }
        file.write_all(&data).await.map_err(|e| failed(&e))?;
    }
    // Errors of the last write only show here.
    file.flush().await.map_err(|e| failed(&e))
}

pub fn is_temporary(name: &str) -> bool {
    name.strip_prefix(TEMPORARY)
        .is_some_and(|id| Uuid::parse_str(id).is_ok())
}

fn clean_up(folder: &Path) {
    let old = |entry: &fs::DirEntry| {
        let modified = entry.metadata().ok()?.modified().ok()?;
        let age = SystemTime::now().duration_since(modified).ok()?;
        Some(age > MAX_TEMPORARY_AGE)
    };
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry.file_name().to_str().is_some_and(is_temporary) && old(&entry) == Some(true) {
            let _ = safe_fs::remove_file(&entry.path());
        }
    }
}
