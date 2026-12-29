//! Devices that are signed in. Each has a token of its own, which it gets once in exchange for
//! the main one, so that a lost device can be signed out alone. Only hashes are kept.

use std::{
    io,
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{
    Extension, Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use protocol::{DEVICE_TOKEN_PREFIX, DeviceInfo, DeviceToken, NewDevice};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::{
    auth::Access,
    config::Config,
    routes::{ApiFailure, Reply, bad_request, blocking, internal},
    server::Connection,
    state::{Web, lock, now_ms, read_private, write_private},
};

const MAX_DEVICES: usize = 50;
const MAX_NAME: usize = 60;
/// Room for a name with JSON escapes.
pub const MAX_BODY: usize = 4 << 10;
/// How far the file may lag behind when devices were last seen.
const SAVE_EVERY: Duration = Duration::from_secs(5 * 60);
/// An open page is heard from more often than this.
const ACTIVE_MS: u64 = 90_000;

#[derive(Clone, Serialize, Deserialize)]
struct Device {
    id: Uuid,
    name: String,
    created_ms: u64,
    seen_ms: u64,
    /// SHA-256 of the token, in hex.
    hash: String,
}

/// `devices.json` in the state directory.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Stored {
    /// Fingerprint of the main token. Replacing that one signs out every device.
    token: String,
    devices: Vec<Device>,
}

struct Known {
    devices: Vec<Device>,
    /// Those a device has used. One lock for both, so that no connection slips through while
    /// its device is signed out.
    connections: Vec<Connection>,
    saved: Instant,
}

pub struct Devices {
    path: PathBuf,
    token: String,
    known: Mutex<Known>,
    /// Held while the file is written, which `known` must not be: every request needs it.
    file: Mutex<()>,
}

fn hash(token: &str) -> String {
    hex(&Sha256::digest(token))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Known {
    /// Notes when the devices were last heard from, and forgets connections that have ended.
    fn look(&mut self) {
        let devices = &mut self.devices;
        self.connections.retain(|connection| {
            let seen = connection.seen_ms();
            let last = connection.devices().last().copied();
            if let Some(device) = devices.iter_mut().find(|d| Some(d.id) == last) {
                device.seen_ms = device.seen_ms.max(seen);
            }
            !connection.is_closed()
        });
    }
}

impl Devices {
    pub fn load(config: &Config) -> Self {
        let path = config.state_dir.join("devices.json");
        let stored: Stored = read_private(&path);
        let token = config.token.fingerprint();
        let is_current = stored.token == token;
        Self {
            path,
            token,
            known: Mutex::new(Known {
                devices: if is_current {
                    stored.devices
                } else {
                    Vec::new()
                },
                connections: Vec::new(),
                saved: Instant::now(),
            }),
            file: Mutex::default(),
        }
    }

    pub fn is_known(&self, id: Uuid) -> bool {
        lock(&self.known).devices.iter().any(|d| d.id == id)
    }

    /// The device with this token, which from now on uses the connection.
    pub fn enter(&self, token: &str, connection: Option<&Connection>) -> Option<Uuid> {
        if !token.starts_with(DEVICE_TOKEN_PREFIX) {
            return None;
        }
        let hash = hash(token);
        let mut known = lock(&self.known);
        let mut id = None;
        for device in &mut known.devices {
            if device.hash.as_bytes().ct_eq(hash.as_bytes()).into() {
                device.seen_ms = now_ms();
                id = Some(device.id);
            }
        }
        if let (Some(id), Some(connection)) = (id, connection) {
            known.used(connection, id);
        }
        id
    }

    /// A ticket of the device, if it is still signed in, lets the connection in as well.
    pub fn admit(&self, id: Uuid, connection: Option<&Connection>) -> bool {
        let mut known = lock(&self.known);
        let is_known = known.devices.iter().any(|d| d.id == id);
        if let Some(connection) = connection.filter(|_| is_known) {
            known.used(connection, id);
        }
        is_known
    }

    /// Whether the file is so far behind that it should be written. Says so only once.
    pub fn is_due(&self) -> bool {
        let mut known = lock(&self.known);
        let is_due = known.saved.elapsed() >= SAVE_EVERY;
        if is_due {
            known.saved = Instant::now();
        }
        is_due
    }

    /// Blocking.
    pub fn persist(&self) -> io::Result<()> {
        let _file = lock(&self.file);
        let devices = {
            let mut known = lock(&self.known);
            known.look();
            known.saved = Instant::now();
            known.devices.clone()
        };
        let stored = Stored {
            token: self.token.clone(),
            devices,
        };
        write_private(&self.path, &serde_json::to_vec(&stored)?)
    }

    fn list(&self, this: Option<Uuid>) -> Vec<DeviceInfo> {
        let mut known = lock(&self.known);
        known.look();
        let now = now_ms();
        let devices = known.devices.iter().map(|device| DeviceInfo {
            id: device.id.to_string(),
            name: device.name.clone(),
            created_ms: device.created_ms,
            seen_ms: device.seen_ms,
            is_active: now.saturating_sub(device.seen_ms) < ACTIVE_MS,
            is_this: Some(device.id) == this,
        });
        let mut devices: Vec<_> = devices.collect();
        devices.sort_by_key(|d| (!d.is_this, std::cmp::Reverse(d.seen_ms)));
        devices
    }

    fn add(&self, name: String, token: &str) -> Added {
        let now = now_ms();
        let hash = hash(token);
        let mut known = lock(&self.known);
        known.look();
        if let Some(device) = known.devices.iter_mut().find(|d| d.hash == hash) {
            device.name = name;
            device.seen_ms = now;
            return Added {
                id: device.id,
                is_new: false,
                gone: Vec::new(),
            };
        }
        let device = Device {
            id: Uuid::new_v4(),
            name,
            created_ms: now,
            seen_ms: now,
            hash,
        };
        let id = device.id;
        let mut by_age: Vec<_> = known.devices.iter().map(|d| (d.seen_ms, d.id)).collect();
        by_age.sort_unstable();
        by_age.truncate((by_age.len() + 1).saturating_sub(MAX_DEVICES));
        let gone: Vec<_> = by_age.into_iter().map(|(_, id)| id).collect();
        known.sign_out(&gone, None);
        known.devices.push(device);
        Added {
            id,
            is_new: true,
            gone,
        }
    }
}

struct Added {
    id: Uuid,
    /// Not so when the device asks again, not having got the first answer.
    is_new: bool,
    /// The devices that had to make room.
    gone: Vec<Uuid>,
}

impl Known {
    fn used(&mut self, connection: &Connection, id: Uuid) {
        connection.used_by(id);
        self.look();
        if !self.connections.iter().any(|c| c.is(connection)) {
            self.connections.push(connection.clone());
        }
    }

    /// Ends their connections, other than the one that asks for it: it is waiting for the
    /// answer, so nothing else is under way there.
    fn sign_out(&mut self, gone: &[Uuid], asking: Option<&Connection>) {
        self.devices.retain(|d| !gone.contains(&d.id));
        for connection in &self.connections {
            let is_asking = asking.is_some_and(|asking| asking.is(connection));
            if !is_asking && connection.devices().iter().any(|id| gone.contains(id)) {
                connection.cut();
            }
        }
    }
}

/// Takes away what else would outlive the sign-out. Tickets for files ask for themselves.
async fn clean_up(state: &Web, gone: Vec<Uuid>) -> Result<(), ApiFailure> {
    if let Web::Active(app) = state {
        app.previews.sign_out(&gone);
    }
    let state = state.clone();
    // Goes on if the client leaves.
    blocking(move || {
        // Both, even if one fails.
        let saved = state.devices.persist();
        state.push.sign_out(&gone).and(saved)
    })
    .await?
    .map_err(|e| {
        tracing::error!("cannot save who is signed in: {e}");
        ApiFailure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The devices are signed out, but that could not be saved. Try again.".into(),
        )
    })
}

/// One line that can be shown anywhere.
fn checked(name: &str) -> Result<String, &'static str> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    // Such as those that turn the direction of the text around.
    let is_odd = |c: char| {
        c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    if name.is_empty() {
        Err("The device needs a name")
    } else if name.chars().count() > MAX_NAME {
        Err("The name of the device is too long")
    } else if name.contains(is_odd) {
        Err("The name of the device has characters it cannot have")
    } else {
        Ok(name)
    }
}

fn new_token() -> Result<String, ApiFailure> {
    let mut secret = [0; 32];
    SystemRandom::new()
        .fill(&mut secret)
        .map_err(|_| internal())?;
    Ok(format!("{DEVICE_TOKEN_PREFIX}{}", hex(&secret)))
}

/// As long as those made here.
fn is_token(token: &str) -> bool {
    token.strip_prefix(DEVICE_TOKEN_PREFIX).is_some_and(|rest| {
        rest.len() == 64 && rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// `GET /api/devices`
pub async fn list(
    State(state): State<Web>,
    Extension(access): Extension<Access>,
) -> Json<Vec<DeviceInfo>> {
    Json(state.devices.list(access.device()))
}

/// `POST /api/devices`, only with the main token: a device cannot make itself a second way in
/// that would outlive its sign-out.
pub async fn add(
    State(state): State<Web>,
    Extension(access): Extension<Access>,
    body: Result<Json<NewDevice>, JsonRejection>,
) -> Result<(StatusCode, Json<DeviceToken>), ApiFailure> {
    if access != Access::Main {
        return Err(ApiFailure(
            StatusCode::FORBIDDEN,
            crate::config::host_text(
                state.config.host,
                "Only the access token of the Mac can sign in a device",
            ),
        ));
    }
    let Json(NewDevice { name, token }) =
        body.map_err(|e| ApiFailure(e.status(), e.body_text()))?;
    let name = checked(&name).map_err(bad_request)?;
    let token = match token {
        Some(token) if is_token(&token) && !state.config.is_peer_key(&token) => token,
        Some(_) => return Err(bad_request("That cannot be the token of a device")),
        None => new_token()?,
    };
    let Added { id, is_new, gone } = state.devices.add(name, &token);
    if let Err(e) = clean_up(&state, gone).await {
        if is_new {
            lock(&state.devices.known).sign_out(&[id], None);
        }
        return Err(ApiFailure(e.0, "The device could not be saved".into()));
    }
    let id = id.to_string();
    Ok((StatusCode::CREATED, Json(DeviceToken { id, token })))
}

/// `DELETE /api/devices/{id}`, where `this` is the device that asks.
pub async fn sign_out(
    State(state): State<Web>,
    Extension(access): Extension<Access>,
    connection: Option<Extension<Connection>>,
    Path(id): Path<String>,
) -> Reply<Vec<DeviceInfo>> {
    let id = match id.as_str() {
        "this" => access.device(),
        id => Uuid::parse_str(id).ok(),
    };
    let Some(id) = id.filter(|id| state.devices.is_known(*id)) else {
        // An earlier attempt may have failed to save it.
        clean_up(&state, Vec::new()).await?;
        return Err(ApiFailure(
            StatusCode::NOT_FOUND,
            "That device is not signed in any more".into(),
        ));
    };
    end(&state, access, connection, vec![id]).await
}

/// `DELETE /api/devices`: all but the one that asks.
pub async fn sign_out_others(
    State(state): State<Web>,
    Extension(access): Extension<Access>,
    connection: Option<Extension<Connection>>,
) -> Reply<Vec<DeviceInfo>> {
    let others = {
        let known = lock(&state.devices.known);
        let ids = known.devices.iter().map(|d| d.id);
        ids.filter(|id| Some(*id) != access.device()).collect()
    };
    end(&state, access, connection, others).await
}

async fn end(
    state: &Web,
    access: Access,
    connection: Option<Extension<Connection>>,
    gone: Vec<Uuid>,
) -> Reply<Vec<DeviceInfo>> {
    let connection = connection.map(|Extension(c)| c);
    lock(&state.devices.known).sign_out(&gone, connection.as_ref());
    tracing::info!("signed out {} device(s)", gone.len());
    clean_up(state, gone).await?;
    Ok(Json(state.devices.list(access.device())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devices() -> Devices {
        Devices {
            path: PathBuf::new(),
            token: String::new(),
            known: Mutex::new(Known {
                devices: Vec::new(),
                connections: Vec::new(),
                saved: Instant::now(),
            }),
            file: Mutex::default(),
        }
    }

    #[test]
    fn the_device_unseen_longest_makes_room() {
        let devices = devices();
        let ids: Vec<_> = (0..MAX_DEVICES)
            .map(|i| devices.add("x".into(), &format!("device-{i}")).id)
            .collect();
        for (i, device) in lock(&devices.known).devices.iter_mut().enumerate() {
            device.seen_ms = 1_000 - i as u64;
        }
        assert_eq!(devices.enter("device-49", None), Some(ids[49]));
        let Added { id: new, gone, .. } = devices.add("y".into(), "device-new");
        assert_eq!(gone, [ids[48]]);
        assert_eq!(devices.enter("device-48", None), None);
        assert_eq!(devices.enter("device-new", None), Some(new));
        assert_eq!(lock(&devices.known).devices.len(), MAX_DEVICES);
    }

    #[test]
    fn names() {
        assert_eq!(
            checked("  Mac \u{b7}\n Safari ").unwrap(),
            "Mac \u{b7} Safari"
        );
        for bad in ["", " \n", "a\u{7}b", "a\u{202e}b", &"x".repeat(61)] {
            assert!(checked(bad).is_err(), "{bad:?}");
        }
    }
}
