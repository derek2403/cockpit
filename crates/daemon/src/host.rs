//! The copy process and cockpit coordinate via flock on a stable sibling of
//! the role file. The role itself is replaced, so locking its inode would race.

pub mod alert;
pub(crate) mod returning;
pub(crate) mod takeover;

use std::{
    fs::{self, File},
    io,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::Duration,
};

use axum::{Json, extract::State, http::StatusCode};
use protocol::HostKind;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    routes::{ApiFailure, Reply, blocking},
    state::{Web, WebState, now_ms, write_durable},
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Active,
    Returning,
    Split,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Role {
    pub active: HostKind,
    pub switch: String,
    pub parent: Option<String>,
    pub base: Option<String>,
    pub phase: Phase,
    pub at_ms: u64,
    pub earlier: Vec<String>,
    /// The other branch is not an ancestor until the user resolves the split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_with: Option<String>,
}

impl WebState {
    /// Keep the shared lock through the actual admission (spawn, enqueue or
    /// mutation), never while waiting for a running turn to finish.
    pub(crate) async fn work(&self) -> Result<Option<Locked>, ApiFailure> {
        let Some(path) = &self.config.role_file else {
            return Ok(None);
        };
        let file = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(refused()),
            result = read(Some(path.clone())) => result,
        };
        self.confirm(file)
    }

    /// Same gate for work already on a blocking thread.
    pub(crate) fn work_blocking(&self) -> Result<Option<Locked>, ApiFailure> {
        let Some(path) = &self.config.role_file else {
            return Ok(None);
        };
        if self.retired() || self.shutdown.is_cancelled() {
            return Err(refused());
        }
        self.confirm(locked(path, false).map(Some))
    }

    fn confirm(&self, next: io::Result<Option<Locked>>) -> Result<Option<Locked>, ApiFailure> {
        match next {
            Ok(Some(file)) if file.role == self.role && self.working() => {
                if !self.retired() && !self.shutdown.is_cancelled() {
                    return Ok(Some(file));
                }
            }
            Ok(_) => self.retire(),
            Err(e) => {
                tracing::error!("cannot confirm host role: {e}");
                self.retire();
            }
        }
        Err(refused())
    }

    // Only after reading the replacement under lock. Latch refusal before
    // waking cancellation handlers, which may themselves try to queue work.
    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        self.shutdown.cancel();
    }

    pub(crate) fn retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    pub(crate) fn working(&self) -> bool {
        self.active() == self.config.host
            && self.role.as_ref().is_none_or(|r| r.phase == Phase::Active)
    }

    pub(crate) async fn return_guard(&self) -> Result<Option<Locked>, ApiFailure> {
        let current = read(self.config.role_file.clone())
            .await
            .map_err(|_| refused())?;
        if self.shutdown.is_cancelled()
            || self.config.host != HostKind::Mac
            || self.active() != HostKind::Server
            || self.split()
            || current.as_ref().and_then(|l| l.role.as_ref()) != self.role.as_ref()
        {
            return Err(refused());
        }
        Ok(current)
    }

    pub(crate) fn split(&self) -> bool {
        self.role.as_ref().is_some_and(|r| r.phase == Phase::Split)
    }

    pub fn active(&self) -> HostKind {
        match &self.role {
            Some(role) => role.active,
            None if self.config.role_file.is_some() => HostKind::Mac,
            None => self.config.host,
        }
    }
}

fn refused() -> ApiFailure {
    ApiFailure(
        StatusCode::CONFLICT,
        "This host is stopping. Reconnect to the active host.".into(),
    )
}

pub(crate) struct Locked {
    _lock: File,
    pub role: Option<Role>,
}

fn locked(path: &Path, write: bool) -> io::Result<Locked> {
    lock_role(path, write, false)
}
fn lock_role(path: &Path, write: bool, immediate: bool) -> io::Result<Locked> {
    if matches!(
        path.file_name().and_then(|s| s.to_str()),
        None | Some("lock" | "status.json")
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid COCKPIT_ROLE_FILE",
        ));
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path.parent().unwrap())?;
    let lock = File::options()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path.with_file_name("lock"))?;
    if immediate {
        lock.try_lock()?;
    } else if write {
        lock.lock()?;
    } else {
        lock.lock_shared()?;
    }
    let role = read_json::<Role>(path)?;
    if role.as_ref().is_some_and(|r| r.switch.is_empty()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty switch id",
        ));
    }
    Ok(Locked { _lock: lock, role })
}

/// Only absence has a default. A dangling link or pipe must not make the
/// Mac active or stall the role monitor.
fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular file",
        ));
    }
    serde_json::from_reader(io::BufReader::new(file))
        .map(Some)
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid JSON in {}: {e}", path.display()),
            )
        })
}

/// Compare and replace under one exclusive lock. A stale decision must never
/// overwrite a switch made by the other host.
pub fn switch(
    path: &Path,
    expected: Option<&str>,
    active: HostKind,
    phase: Phase,
    base: Option<String>,
) -> io::Result<Role> {
    let current = locked(path, true)?;
    let parent = current.role.as_ref().map(|r| r.switch.clone());
    if parent.as_deref() != expected {
        return Err(io::Error::other("the active host changed meanwhile"));
    }
    let mut earlier = current.role.map(|r| r.earlier).unwrap_or_default();
    earlier.extend(parent.iter().cloned());
    let role = Role {
        active,
        switch: Uuid::new_v4().to_string(),
        parent,
        base,
        phase,
        at_ms: now_ms(),
        earlier,
        split_with: None,
    };
    replace(path, &role)?;
    Ok(role)
}

fn replace(path: &Path, role: &Role) -> io::Result<()> {
    write_durable(path, &serde_json::to_vec(role)?)
}

/// Check the exact role seen before any network request under the writer lock.
/// Never hold this lock across a round trip.
fn update(state: &WebState, next: &Role) -> Result<Locked, ApiFailure> {
    let Some(path) = &state.config.role_file else {
        return Err(ApiFailure(
            StatusCode::CONFLICT,
            "No role file configured".into(),
        ));
    };
    let failed = |e: io::Error| {
        tracing::error!("Cannot switch hosts: {e}");
        ApiFailure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cannot update host role".into(),
        )
    };
    let current = locked(path, true).map_err(failed)?;
    if state.shutdown.is_cancelled() || state.role != current.role {
        return Err(ApiFailure(
            StatusCode::CONFLICT,
            "The host role has changed".into(),
        ));
    }
    replace(path, next).map_err(failed)?;
    Ok(current)
}

pub(crate) async fn adopt(state: &Web, next: Role) -> Result<(), ApiFailure> {
    let state = state.clone();
    blocking(move || {
        let _lock = update(&state, &next)?;
        state.retire();
        Ok(())
    })
    .await?
}

/// A peer may only move us to standby. In a split the losing host is
/// recorded first, with its switch as parent and both branches in history.
pub(crate) fn step_down(state: &WebState, next: &Role) -> Result<Locked, ApiFailure> {
    let parent = state.role.as_ref().map(|r| &r.switch);
    let freeze = next.phase == Phase::Returning
        && next.active == HostKind::Server
        && state.config.host == HostKind::Server
        && state.working()
        && next.base.is_some()
        && next.base == state.role.as_ref().and_then(|r| r.base.clone());
    if (next.phase != Phase::Active && !freeze)
        || next.parent.as_ref() != parent
        || (!state.split() && state.active() != state.config.host)
        || (next.active == state.config.host && !freeze)
    {
        return Err(ApiFailure(
            StatusCode::CONFLICT,
            "Can only step down the active host".into(),
        ));
    }
    let history = state.role.iter().flat_map(|r| &r.earlier).chain(parent);
    let valid = if state.split() {
        next.phase == Phase::Active
            && state
                .role
                .as_ref()
                .and_then(|r| r.split_with.as_ref())
                .is_some_and(|other| next.earlier.contains(other))
            && next
                .earlier
                .starts_with(&history.cloned().collect::<Vec<_>>())
    } else {
        history.eq(&next.earlier)
    };
    if next.switch.trim().is_empty()
        || next.earlier.contains(&next.switch)
        || !valid
        || next.split_with.is_some()
    {
        return Err(ApiFailure(
            StatusCode::CONFLICT,
            "Invalid switch history".into(),
        ));
    }
    update(state, next)
}

pub(crate) async fn read(path: Option<PathBuf>) -> io::Result<Option<Locked>> {
    let Some(path) = path else { return Ok(None) };
    tokio::task::spawn_blocking(move || locked(&path, false))
        .await?
        .map(Some)
}

/// What the Mac was before a live Take over. It is on disk until the last
/// copy has arrived, and only then does the server hear that it may start.
#[derive(Serialize, Deserialize)]
struct Handover {
    previous: Option<Role>,
    switch: String,
}

const HANDOVER: &str = "handover.json";

pub(crate) fn begin_handover(state: &WebState, next: &Role) -> io::Result<()> {
    let path = state.config.role_file.as_ref().unwrap();
    let note = Handover {
        previous: state.role.clone(),
        switch: next.switch.clone(),
    };
    write_durable(&path.with_file_name(HANDOVER), &serde_json::to_vec(&note)?)
}

pub(crate) fn finish_handover(state: &WebState) -> io::Result<()> {
    let path = state.config.role_file.as_ref().unwrap();
    match fs::remove_file(path.with_file_name(HANDOVER)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => File::open(path.parent().unwrap())?.sync_all(),
    }
}

/// The last copy broke off, so the server was never told to start. The Mac
/// goes back to the role it had, as if nobody had asked.
pub(crate) fn undo_handover(config: &crate::config::Config) -> io::Result<()> {
    let Some(path) = config
        .role_file
        .as_ref()
        .filter(|_| config.host == HostKind::Mac)
    else {
        return Ok(());
    };
    let note = path.with_file_name(HANDOVER);
    if !note.exists() {
        return Ok(());
    }
    let current = locked(path, true)?;
    if let Some(Handover { previous, switch }) = read_json(&note)?
        && current.role.is_some_and(|r| r.switch == switch)
    {
        tracing::warn!("the last copy did not reach the server; this Mac goes on working");
        match previous {
            Some(role) => replace(path, &role)?,
            None => fs::remove_file(path)?,
        }
    }
    fs::remove_file(note)
}

/// The supervisor restarts us. Never promote a running standby in place.
pub(crate) async fn watch(state: Web) {
    loop {
        tokio::select! {
            () = state.shutdown.cancelled() => return,
            () = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
        let next = tokio::select! {
            () = state.shutdown.cancelled() => return,
            next = read(state.config.role_file.clone()) => next,
        };
        match next {
            Ok(Some(file)) if file.role == state.role => continue,
            Ok(_) => tracing::info!("host role changed"),
            Err(e) => tracing::error!("cannot confirm host role: {e}"),
        }
        state.retire();
        return;
    }
}

pub(crate) async fn get(State(state): State<Web>) -> Reply<Value> {
    // The copy process updates status independently, without switching roles.
    let (status, warning) = if let Some(path) = &state.config.role_file {
        let path = path.with_file_name("status.json");
        let active_server =
            state.config.host == HostKind::Server && state.active() == HostKind::Server;
        blocking(move || {
            let status = read_json::<Value>(&path)?;
            let warning = if active_server {
                read_json::<Value>(&path.with_file_name("home.json"))
                    .ok()
                    .flatten()
                    .and_then(|home| {
                        takeover::warning(&home, status.as_ref().unwrap_or(&Value::Null))
                    })
            } else {
                None
            };
            Ok::<_, io::Error>((status, warning))
        })
        .await?
        .map_err(|_| {
            ApiFailure(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Cannot read the copy status".into(),
            )
        })?
    } else {
        (None, None)
    };
    let role = state.role.as_ref();
    let mut info = json!({
        "host": state.config.host,
        "active": state.active(),
        "phase": role.map_or(Phase::Active, |r| r.phase),
        "at_ms": role.map(|r| r.at_ms),
        "status": status,
    });
    if let Some(peer) = &state.config.peer {
        returning::describe(&state, &mut info).await?;
        let (seen, note) = state.peer.status();
        info["note"] = json!(note.map(str::to_owned).or(warning));
        if state.config.host == HostKind::Server && state.active() == HostKind::Mac {
            info["take_over"] = json!(state.config.take_over);
            info["alert"] = json!(alert::describe(&state));
        }
        if state.split() {
            info["switch"] = json!(role.map(|r| &r.switch));
            info["split_with"] = json!(role.and_then(|r| r.split_with.as_ref()));
        }
        info["peer_url"] = json!(peer.url);
        info["peer_last_seen_ms"] = json!((seen != 0).then_some(seen));
    }
    Ok(Json(info))
}

pub(crate) async fn standby(State(state): State<Web>) -> ApiFailure {
    if state.split() {
        return ApiFailure(
            StatusCode::CONFLICT,
            "The hosts disagree. Choose which host should continue.".into(),
        );
    }
    let active = match state.active() {
        HostKind::Mac => "the Mac",
        HostKind::Server => "the server",
    };
    ApiFailure(
        StatusCode::CONFLICT,
        format!("This host is on standby because {active} is active."),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn switches_replace_the_file_and_keep_the_whole_ancestry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("role.json");
        let first = switch(
            &path,
            None,
            HostKind::Server,
            Phase::Active,
            Some("copy".into()),
        )
        .unwrap();
        assert!(first.parent.is_none() && first.earlier.is_empty());
        assert_eq!(first.base.as_deref(), Some("copy"));
        let old = File::open(&path).unwrap();
        let second = switch(
            &path,
            Some(&first.switch),
            HostKind::Server,
            Phase::Returning,
            first.base.clone(),
        )
        .unwrap();
        assert_ne!(
            old.metadata().unwrap().ino(),
            path.metadata().unwrap().ino()
        );
        assert_ne!(first.switch, second.switch);
        // A stale writer cannot overwrite a newer switch.
        assert!(
            switch(
                &path,
                Some(&first.switch),
                HostKind::Mac,
                Phase::Active,
                None
            )
            .is_err()
        );
        let third = switch(
            &path,
            Some(&second.switch),
            HostKind::Mac,
            Phase::Active,
            None,
        )
        .unwrap();
        assert_eq!(third.parent.as_ref(), Some(&second.switch));
        assert_eq!(third.earlier, [first.switch, second.switch]);
        assert_eq!(locked(&path, false).unwrap().role, Some(third));
    }

    #[test]
    fn readers_and_writers_lock_the_sibling_and_bad_roles_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("role.json");
        let reader = locked(&path, false).unwrap();
        assert!(reader.role.is_none());
        let other = File::open(dir.path().join("lock")).unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(reader);
        let writer = locked(&path, true).unwrap();
        assert!(matches!(
            other.try_lock_shared(),
            Err(fs::TryLockError::WouldBlock)
        ));
        std::os::unix::fs::symlink("missing", &path).unwrap();
        drop(writer);
        assert!(locked(&path, false).is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"invalid").unwrap();
        assert!(locked(&path, false).is_err());
        assert!(switch(&path, None, HostKind::Mac, Phase::Active, None).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"invalid");
    }
}
