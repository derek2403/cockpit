//! Notifications on the user's devices when no page is open (Web Push). The endpoint of a
//! device is a secret address: never log more of it than its host.

mod crypto;

use std::{
    fs, io,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Extension, Json,
    body::Body,
    extract::{State, rejection::JsonRejection},
    http::{Method, Request, StatusCode, Uri, header},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD as BASE64};
use hyper_tls::HttpsConnector;
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use protocol::{PushDevice, PushKey, PushTarget};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    auth::Access,
    config::Config,
    devices::Devices,
    folders,
    routes::ApiFailure,
    state::{AppState, Shared, Web, lock, now_ms, write_private},
};
use crypto::VapidKey;

const MAX_DEVICES: usize = 20;
const MAX_ENDPOINT: usize = 2048;
const SEND_LIMIT: Duration = Duration::from_secs(10);
/// How long a push service keeps trying to reach a device that is off.
const KEEP_SECS: u32 = 12 * 60 * 60;

pub struct PushStore {
    dir: PathBuf,
    /// Devices belong to one token, so that replacing it cuts off a lost one.
    token: String,
    /// Held while the file is written, so memory and file change together. The device
    /// heard from last comes last.
    devices: Mutex<Vec<Subscriber>>,
    key: Mutex<Option<Arc<VapidKey>>>,
    views: Mutex<Vec<Uuid>>,
    /// Follows no redirects.
    client: Client<HttpsConnector<HttpConnector>, Body>,
}

/// `push.json` in the state directory.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Stored {
    token: String,
    devices: Vec<Subscriber>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Subscriber {
    #[serde(flatten)]
    push: PushDevice,
    /// The signed-in device it is on, which is signed out together with it. Absent if it came
    /// with the main token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<Uuid>,
}

#[derive(Debug, PartialEq)]
enum Undelivered {
    /// The device has unsubscribed.
    Gone,
    Refused(StatusCode),
    Failed(String),
}

/// One entry per visible page. Dropping the socket withdraws its claim.
pub struct View<'a>(&'a Mutex<Vec<Uuid>>, Option<Uuid>);

impl View<'_> {
    pub fn set(&mut self, next: Option<Uuid>) {
        let mut pages = lock(self.0);
        if let Some(id) = self.1
            && let Some(index) = pages.iter().position(|p| *p == id)
        {
            pages.swap_remove(index);
        }
        pages.extend(next);
        self.1 = next;
    }
}

impl Drop for View<'_> {
    fn drop(&mut self) {
        self.set(None);
    }
}

impl PushStore {
    pub fn view(&self) -> View<'_> {
        View(&self.views, None)
    }

    pub fn load(config: &Config, signed_in: &Devices) -> Self {
        let path = config.state_dir.join("push.json");
        let stored: Stored = match fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw).unwrap_or_else(|_| {
                tracing::warn!("cannot read {}; starting afresh", path.display());
                Stored::default()
            }),
            Err(_) => Stored::default(),
        };
        let token = config.token.fingerprint();
        let mut devices = stored.devices;
        if stored.token != token {
            devices.clear();
        }
        // The daemon may have ended in the middle of a sign-out.
        devices.retain(|known| known.device.is_none_or(|id| signed_in.is_known(id)));
        Self {
            dir: config.state_dir.clone(),
            token,
            devices: Mutex::new(devices),
            key: Mutex::default(),
            views: Mutex::default(),
            client: Client::builder(TokioExecutor::new())
                .pool_max_idle_per_host(0)
                .build(HttpsConnector::new()),
        }
    }

    /// Made on first use. Blocking.
    fn key(&self) -> io::Result<Arc<VapidKey>> {
        let mut key = lock(&self.key);
        if let Some(key) = &*key {
            return Ok(Arc::clone(key));
        }
        let path = self.dir.join("push-key.json");
        let known = match fs::read(&path) {
            Ok(raw) => serde_json::from_slice::<String>(&raw)
                .ok()
                .and_then(|text| VapidKey::parse(&BASE64.decode(text).ok()?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let made = match known {
            Some(known) => known,
            None => {
                let new =
                    VapidKey::generate().map_err(|_| io::Error::other("cannot make a key"))?;
                write_private(&path, &serde_json::to_vec(&BASE64.encode(&new))?)?;
                VapidKey::parse(&new).ok_or_else(|| io::Error::other("unusable key"))?
            }
        };
        Ok(Arc::clone(key.insert(Arc::new(made))))
    }

    /// Blocking, as a write may be under way.
    fn devices(&self) -> Vec<PushDevice> {
        let devices = lock(&self.devices);
        devices.iter().map(|known| known.push.clone()).collect()
    }

    /// Blocking.
    fn change(&self, change: impl FnOnce(&mut Vec<Subscriber>)) -> io::Result<()> {
        let mut devices = lock(&self.devices);
        let mut next = devices.clone();
        change(&mut next);
        if next != *devices {
            let stored = Stored {
                token: self.token.clone(),
                devices: next.clone(),
            };
            write_private(&self.dir.join("push.json"), &serde_json::to_vec(&stored)?)?;
            *devices = next;
        }
        Ok(())
    }

    fn add(&self, new: Subscriber, signed_in: &Devices) -> io::Result<()> {
        self.change(|devices| {
            // Signed out meanwhile. After this, `sign_out` finds it.
            if new.device.is_some_and(|id| !signed_in.is_known(id)) {
                return;
            }
            devices.retain(|known| known.push.endpoint != new.push.endpoint);
            devices.push(new);
            let extra = devices.len().saturating_sub(MAX_DEVICES);
            devices.drain(..extra);
        })
    }

    fn remove(&self, endpoint: &str) -> io::Result<()> {
        self.change(|devices| devices.retain(|known| known.push.endpoint != endpoint))
    }

    /// Blocking.
    pub fn sign_out(&self, gone: &[Uuid]) -> io::Result<()> {
        self.change(|devices| {
            devices.retain(|known| known.device.is_none_or(|id| !gone.contains(&id)));
        })
    }
}

/// The push services of Apple, Google, Mozilla and Microsoft. The daemon must not be made
/// to send requests anywhere else.
pub fn is_known_service(endpoint: &Uri) -> bool {
    let known = |host: &str| {
        let domains = [
            ".push.apple.com",
            ".push.services.mozilla.com",
            ".notify.windows.com",
        ];
        !host.contains(['@', ':'])
            && (host == "fcm.googleapis.com" || domains.iter().any(|d| host.ends_with(d)))
    };
    endpoint.scheme_str() == Some("https")
        && endpoint
            .authority()
            .is_some_and(|a| known(&a.as_str().to_ascii_lowercase()))
}

fn sealed(device: &PushDevice, text: &[u8]) -> Option<Vec<u8>> {
    let key = BASE64.decode(&device.keys.p256dh).ok()?;
    let auth = BASE64.decode(&device.keys.auth).ok()?;
    if auth.len() != 16 {
        return None;
    }
    crypto::encrypt(&key, &auth, text).ok()
}

/// Announces the end of a run, without holding anything up.
pub fn run_finished(
    state: &Shared,
    folder: &str,
    id: Uuid,
    prompt: Option<String>,
    is_error: bool,
) {
    announce(state, folder, id, prompt, is_error, None);
}

/// The second failed verification requires a decision on the board.
pub(crate) fn card_failed(state: &Shared, folder: &str, id: Uuid, card: &str) {
    let notice = json!({
        "title":"The checks of a step failed twice",
        "body":format!("{folder} · {card}"),
        "folder":folder, "session_id":id.to_string(),
    });
    tell(&Web::Active(state.clone()), notice);
}

/// Something about this host itself, to every device. A host on standby can say it too.
pub(crate) fn tell(state: &Web, notice: Value) {
    let shared = state.clone();
    state.tasks.spawn(async move {
        let copy = shared.clone();
        if let Ok(devices) = tokio::task::spawn_blocking(move || copy.push.devices()).await {
            deliver_to(&shared, notice, devices);
        }
    });
}

/// A command in a terminal has ended, which nobody saw. Whether it succeeded is not known,
/// so the words do not say.
pub(crate) fn command_ended(
    state: &Shared,
    folder: Option<&str>,
    terminal: u32,
    program: &str,
    lasted_ms: u64,
) {
    let program: String = program.chars().take(40).collect();
    let place = folder.unwrap_or("All projects");
    let lasted = protocol::span_words(lasted_ms);
    let notice = json!({
        "title": format!("{program} finished"),
        "body": format!("{place} \u{b7} {lasted}"),
        "folder": folder, "terminal": terminal,
    });
    tell(&Web::Active(state.clone()), notice);
}

pub fn question(state: &Shared, folder: &str, id: Uuid, question: &str, title: Option<String>) {
    announce(state, folder, id, title, false, Some(question.to_owned()));
}

fn announce(
    state: &Shared,
    folder: &str,
    id: Uuid,
    prompt: Option<String>,
    is_error: bool,
    question: Option<String>,
) {
    let (state, folder) = (Arc::clone(state), folder.to_owned());
    let tasks = state.tasks.clone();
    tasks.spawn(async move {
        if question.is_some() {
            tokio::select! {
                () = state.shutdown.cancelled() => return,
                () = tokio::time::sleep(Duration::from_secs(4)) => {}
            }
        }
        let shared = Arc::clone(&state);
        let found = tokio::task::spawn_blocking(move || {
            let devices = shared.push.devices();
            let title = (!devices.is_empty()).then(|| title(&shared, id));
            (devices, title.flatten())
        });
        let Ok((devices, title)) = found.await else {
            return;
        };
        let agent = if state.chats.is_codex(id) {
            "Codex"
        } else {
            "Claude"
        };
        let mut message = message(agent, &folder, id, title.or(prompt).as_deref(), is_error);
        if let Some(key) = question {
            if lock(&state.push.views).contains(&id)
                || !(state.runner.session(id).waiting_for(&key)
                    || state.outside.of(id).iter().any(|q| q.id == key))
            {
                return;
            }
            message["title"] = json!(format!("{agent} needs an answer"));
            message["question"] = json!(true);
        }
        deliver_to(&Web::Active(state), message, devices);
    });
}

fn deliver_to(state: &Web, message: Value, devices: Vec<PushDevice>) {
    for device in devices {
        let (shared, message) = (state.clone(), message.clone());
        state.tasks.spawn(async move {
            if let Err(e) = send(&shared, &device, &message).await {
                let host = device.endpoint.parse::<Uri>().unwrap_or_default();
                tracing::warn!("no notification through {:?}: {e:?}", host.host());
            }
        });
    }
}

fn title(state: &AppState, id: Uuid) -> Option<String> {
    if let Some(name) = state.brain.names().remove(&id.to_string()) {
        return Some(name);
    }
    let path = folders::find_transcript(&state.config.projects_dir(), id)?;
    state.transcripts.summary(&path).ok()?.title
}

/// What `crates/ui/assets/sw.js` shows.
fn message(agent: &str, folder: &str, id: Uuid, title: Option<&str>, is_error: bool) -> Value {
    json!({
        "title": format!("{agent} {}", if is_error { "stopped with an error" } else { "finished" }),
        "body": title.map_or(folder.to_owned(), |title| format!("{folder} \u{b7} {title}")),
        "folder": folder,
        "session_id": id.to_string(),
    })
}

/// Sends to one device, and forgets the device if it is gone.
async fn send(state: &Web, device: &PushDevice, message: &Value) -> Result<(), Undelivered> {
    let sent = tokio::select! {
        () = state.shutdown.cancelled() => Err(Undelivered::Failed("shutting down".into())),
        sent = tokio::time::timeout(SEND_LIMIT, post(state, device, message)) => {
            sent.unwrap_or_else(|_| Err(Undelivered::Failed("no answer in time".into())))
        }
    };
    if sent == Err(Undelivered::Gone) {
        let (shared, endpoint) = (state.clone(), device.endpoint.clone());
        if let Ok(Err(e)) = blocking(move || shared.push.remove(&endpoint)).await {
            tracing::warn!("cannot save push.json: {e}");
        }
    }
    sent
}

async fn post(state: &Web, device: &PushDevice, message: &Value) -> Result<(), Undelivered> {
    let failed = |reason: &str| Undelivered::Failed(reason.to_owned());
    let endpoint: Uri = device
        .endpoint
        .parse()
        .ok()
        // Checked again, as the file may be older than the list of services.
        .filter(state.config.push_service)
        .ok_or_else(|| failed("not a known push service"))?;
    let body = sealed(device, message.to_string().as_bytes())
        .ok_or_else(|| failed("cannot encrypt for this device"))?;
    let shared = state.clone();
    let key = blocking(move || shared.push.key())
        .await
        .map_err(|_| failed("internal error"))?
        .map_err(|e| Undelivered::Failed(format!("no key: {e}")))?;
    let service = format!(
        "{}://{}",
        endpoint.scheme_str().unwrap_or_default(),
        endpoint.authority().map_or("", |a| a.as_str())
    );
    let authorization = key
        .authorize(&service, contact(&state.config), now_ms() / 1000)
        .map_err(|_| failed("cannot sign"))?;
    let request = Request::builder()
        .method(Method::POST)
        .uri(endpoint)
        .header(header::AUTHORIZATION, authorization)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_ENCODING, "aes128gcm")
        .header("ttl", KEEP_SECS)
        .header("urgency", "high")
        .body(Body::from(body))
        .map_err(|_| failed("not a valid request"))?;
    let answer = state.push.client.request(request).await;
    // The connection error does not name the address.
    let status = answer
        .map_err(|e| Undelivered::Failed(e.to_string()))?
        .status();
    match status {
        StatusCode::NOT_FOUND | StatusCode::GONE => Err(Undelivered::Gone),
        _ if status.is_success() => Ok(()),
        _ => Err(Undelivered::Refused(status)),
    }
}

/// Who is sending, for the push services: the address of the hosted page.
fn contact(config: &Config) -> Option<&str> {
    let mut origins = config.allowed_origins.iter().map(String::as_str);
    origins.find(|origin| origin.starts_with("https://"))
}

/// `GET /api/push`
pub async fn key(State(state): State<Web>) -> Result<Json<PushKey>, ApiFailure> {
    let key = blocking(move || state.push.key()).await?.map_err(unsaved)?;
    Ok(Json(PushKey {
        public_key: key.public(),
    }))
}

/// `POST /api/push`
pub async fn subscribe(
    State(state): State<Web>,
    Extension(access): Extension<Access>,
    body: Result<Json<PushDevice>, JsonRejection>,
) -> Result<StatusCode, ApiFailure> {
    let refuse = |reason: &str| ApiFailure(StatusCode::BAD_REQUEST, reason.to_owned());
    let device = parsed(body)?;
    let endpoint = device.endpoint.parse().ok();
    if device.endpoint.len() > MAX_ENDPOINT
        || !endpoint.is_some_and(|e| (state.config.push_service)(&e))
    {
        return Err(refuse(
            "This browser uses a push service that cockpit does not know",
        ));
    }
    if sealed(&device, b"").is_none() {
        return Err(refuse("The keys of the subscription are not valid"));
    }
    let new = Subscriber {
        push: device,
        device: access.device(),
    };
    blocking(move || state.push.add(new, &state.devices))
        .await?
        .map_err(unsaved)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/push`
pub async fn unsubscribe(
    State(state): State<Web>,
    target: Result<Json<PushTarget>, JsonRejection>,
) -> Result<StatusCode, ApiFailure> {
    let target = parsed(target)?;
    blocking(move || state.push.remove(&target.endpoint))
        .await?
        .map_err(unsaved)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/push/test`, for the device that asks.
pub async fn test(
    State(state): State<Shared>,
    target: Result<Json<PushTarget>, JsonRejection>,
) -> Result<StatusCode, ApiFailure> {
    let target = parsed(target)?;
    let gone = || {
        let text = "This device is no longer subscribed. Turn notifications off and on again";
        ApiFailure(StatusCode::GONE, text.into())
    };
    let shared = Arc::clone(&state);
    let devices = blocking(move || shared.push.devices()).await?;
    let device = devices
        .iter()
        .find(|known| known.endpoint == target.endpoint)
        .ok_or_else(gone)?;
    let message = json!({
        "title": "Notifications work",
        "body": "You will see one like this when a chat finishes.",
    });
    let reason = match send(&Web::Active(state.clone()), device, &message).await {
        Ok(()) => return Ok(StatusCode::NO_CONTENT),
        Err(Undelivered::Gone) => return Err(gone()),
        Err(Undelivered::Refused(status)) if contact(&state.config).is_none() => format!(
            "The push service refused it ({status}). It may want to know the sender: set \
             ALLOWED_ORIGIN to an https address"
        ),
        Err(Undelivered::Refused(status)) => format!("The push service refused it ({status})"),
        Err(Undelivered::Failed(reason)) => {
            let message = crate::config::host_text(
                state.config.host,
                "The Mac could not reach the push service",
            );
            format!("{message}: {reason}")
        }
    };
    Err(ApiFailure(StatusCode::BAD_GATEWAY, reason))
}

/// Without the reason, which can quote the endpoint.
fn parsed<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiFailure> {
    body.map(|Json(value)| value)
        .map_err(|e| ApiFailure(e.status(), "that is not a subscription".into()))
}

fn unsaved(e: io::Error) -> ApiFailure {
    tracing::error!("cannot save the notification settings: {e}");
    ApiFailure(
        StatusCode::INTERNAL_SERVER_ERROR,
        "The notification settings cannot be saved".into(),
    )
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiFailure> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| ApiFailure(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_chats_follow_each_socket() {
        let pages = Mutex::default();
        let mut one = View(&pages, None);
        let mut two = View(&pages, None);
        let id = Uuid::new_v4();
        one.set(Some(id));
        two.set(Some(id));
        one.set(None);
        assert_eq!(*lock(&pages), [id]);
        drop(two);
        assert!(lock(&pages).is_empty());
    }

    #[test]
    fn the_message_names_who_finished() {
        let title =
            |agent, is_error| message(agent, "app", Uuid::nil(), None, is_error)["title"].clone();
        assert_eq!(title("Codex", false), "Codex finished");
        assert_eq!(title("Codex", true), "Codex stopped with an error");
        assert_eq!(title("Claude", false), "Claude finished");
    }

    #[test]
    fn only_known_push_services() {
        for ok in [
            "https://web.push.apple.com/QGuQyavXutnMH",
            "https://fcm.googleapis.com/fcm/send/abc:def",
            "https://updates.push.services.mozilla.com/wpush/v2/abc",
            "https://wns2-par02p.notify.windows.com/w/?token=abc%3d",
        ] {
            assert!(is_known_service(&ok.parse().unwrap()), "{ok}");
        }
        for bad in [
            "http://web.push.apple.com/x",
            "https://web.push.apple.com:8443/x",
            "https://user@web.push.apple.com/x",
            "https://push.apple.com.evil.example/x",
            "https://evilpush.apple.com/x",
            "https://x.fcm.googleapis.com/x",
            "https://evil.example/web.push.apple.com",
            "https://127.0.0.1/x",
            "https://[::1]/x",
            "/x",
            "web.push.apple.com",
        ] {
            assert!(!is_known_service(&bad.parse().unwrap()), "{bad}");
        }
    }

    #[test]
    fn long_names_fit_into_a_message() {
        let title = crate::transcript::title_from_prompt(&"\u{1f600}".repeat(500)).unwrap();
        let text = message(
            "Claude",
            &"\u{1}".repeat(255),
            Uuid::nil(),
            Some(&title),
            true,
        )
        .to_string();
        assert!(text.len() < 3993, "{}", text.len());
    }
}
