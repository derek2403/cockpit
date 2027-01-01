//! REST and WebSocket access to the daemon.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use leptos::prelude::window;
use protocol::{
    ApiError, CloneRepo, CommitStopped, DeviceInfo, DeviceToken, FileMatch, FileName, FilePreview,
    FileTicket, FolderInfo, FolderListing, HistoryPage, Job, Listing, LoadVoiceLanguage, NewDevice,
    NewSession, OpenFolder, PinFolder, PlaceFile, Previews, PromptOptions, Prompts, RenameSession,
    SavePrompts, SecretsFound, SessionSummary, SharePreview, SideAnswer, SideQuestion, StoredFile,
    TerminalInfo, TicketRequest, TrashFile, UsageSnapshot, VoiceInfo, VoiceText,
};
use serde::de::DeserializeOwned;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{
    AbortSignal, BinaryType, Headers, MessageEvent, RequestCache, RequestInit, Response, WebSocket,
};

use crate::dom::{page_origin, sleep, string_array};
use crate::route::encode;
use crate::settings::Settings;

/// A little longer than the daemon lets git try.
const CLONE_TIMEOUT_MS: u32 = 31 * 60_000;
pub const REQUEST_TIMEOUT_MS: u32 = 20_000;
/// Tailscale may take its time, and the daemon waits for it several times.
const SHARE_TIMEOUT_MS: u32 = 45_000;
pub const HEALTH_TIMEOUT_MS: u32 = 5_000;
const CONNECT_TIMEOUT_MS: u32 = 10_000;
const HISTORY_PAGE: u32 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The token was not accepted.
    Unauthorized,
    NotFound,
    /// The data has changed since it was read.
    Conflict,
    /// The daemon answered with an error.
    Refused(String),
    /// A commit that seems to hold these secrets.
    Stopped(Box<SecretsFound>),
    /// No answer, or the browser blocked it (CORS, mixed content).
    Unreachable,
}

impl Failure {
    pub fn message(&self) -> String {
        match self {
            Failure::Unauthorized => format!(
                "{} did not accept the access token.",
                crate::host::current().subject
            ),
            Failure::NotFound => format!("{} could not find it.", crate::host::current().subject),
            Failure::Conflict => "It was changed on another device meanwhile.".into(),
            Failure::Refused(message) => message.clone(),
            Failure::Stopped(_) => "This seems to hold secrets.".into(),
            Failure::Unreachable => format!("{} did not answer.", crate::host::current().subject),
        }
    }
}

async fn request<T: DeserializeOwned>(
    settings: &Settings,
    method: &str,
    path: &str,
) -> Result<T, Failure> {
    exchange(settings, method, path, None, REQUEST_TIMEOUT_MS).await
}

pub async fn exchange<T: DeserializeOwned>(
    settings: &Settings,
    method: &str,
    path: &str,
    json: Option<String>,
    timeout_ms: u32,
) -> Result<T, Failure> {
    let signal = AbortSignal::timeout_with_u32(timeout_ms);
    exchange_until(settings, method, path, json, &signal).await
}

/// Ends early, as [`Failure::Unreachable`], when `signal` says so.
pub async fn exchange_until<T: DeserializeOwned>(
    settings: &Settings,
    method: &str,
    path: &str,
    json: Option<String>,
    signal: &AbortSignal,
) -> Result<T, Failure> {
    let body = fetch_text(settings, method, path, json.map(Body::json), signal).await?;
    parsed(&body)
}

fn parsed<T: DeserializeOwned>(body: &str) -> Result<T, Failure> {
    serde_json::from_str(body).map_err(|_| {
        Failure::Refused(format!(
            "{} sent an answer this page does not understand.",
            crate::host::current().subject
        ))
    })
}

/// The page as its own server has it now, which need not be the Mac. Without the token.
pub async fn own_page() -> Result<String, Failure> {
    let own = Settings::default();
    let signal = AbortSignal::timeout_with_u32(REQUEST_TIMEOUT_MS);
    fetch_text(&own, "GET", "/", None, &signal).await
}

pub async fn chat_markdown(
    settings: &Settings,
    folder: &str,
    id: &str,
    commands: bool,
) -> Result<String, Failure> {
    let path = format!(
        "/api/sessions/{}/markdown?folder={}&commands={commands}",
        encode(id),
        encode(folder)
    );
    fetch_text(
        settings,
        "GET",
        &path,
        None,
        &AbortSignal::timeout_with_u32(120_000),
    )
    .await
}

/// What goes along with a request, and its media type.
struct Body(&'static str, JsValue);

impl Body {
    fn json(json: String) -> Self {
        Self("application/json", json.into())
    }
}

async fn fetch_response(
    settings: &Settings,
    method: &str,
    path: &str,
    body: Option<Body>,
    signal: &AbortSignal,
) -> Result<Response, Failure> {
    let unreachable = |_: JsValue| Failure::Unreachable;
    let headers = Headers::new().map_err(unreachable)?;
    if !settings.token.is_empty() {
        headers
            .set("Authorization", &format!("Bearer {}", settings.token))
            .map_err(unreachable)?;
    }
    let init = RequestInit::new();
    init.set_method(method);
    if let Some(Body(kind, body)) = body {
        headers.set("Content-Type", kind).map_err(unreachable)?;
        init.set_body(&body);
    }
    init.set_headers(&headers);
    init.set_cache(RequestCache::NoStore);
    init.set_signal(Some(signal));

    let url = format!("{}{path}", settings.origin(&page_origin()));
    let response = JsFuture::from(window().fetch_with_str_and_init(&url, &init))
        .await
        .map_err(unreachable)?;
    let response: Response = response.dyn_into().map_err(unreachable)?;
    Ok(response)
}

pub(crate) async fn return_export(settings: &Settings, id: &str) -> Result<web_sys::Blob, Failure> {
    let response = fetch_response(
        settings,
        "GET",
        &format!("/api/host/return/export/{}", encode(id)),
        None,
        &AbortSignal::timeout_with_u32(120_000),
    )
    .await?;
    if !response.ok() {
        return Err(Failure::Refused(
            "This export is no longer available.".into(),
        ));
    }
    let failed = |_| Failure::Unreachable;
    JsFuture::from(response.blob().map_err(failed)?)
        .await
        .map_err(failed)?
        .dyn_into()
        .map_err(failed)
}

fn stopped(body: &str) -> Option<SecretsFound> {
    serde_json::from_str::<CommitStopped>(body).ok()?.secrets
}

async fn fetch_text(
    settings: &Settings,
    method: &str,
    path: &str,
    body: Option<Body>,
    signal: &AbortSignal,
) -> Result<String, Failure> {
    let response = fetch_response(settings, method, path, body, signal).await?;
    let unreachable = |_: JsValue| Failure::Unreachable;
    let status = response.status();
    let body = JsFuture::from(response.text().map_err(unreachable)?)
        .await
        .map_err(unreachable)?;
    let body = body.as_string().unwrap_or_default();
    match status {
        204 => Ok("null".into()),
        200..=299 => Ok(body),
        401 => Err(Failure::Unauthorized),
        404 => Err(Failure::NotFound),
        409 => Err(Failure::Conflict),
        422 if let Some(found) = stopped(&body) => Err(Failure::Stopped(Box::new(found))),
        _ => Err(Failure::Refused(
            match serde_json::from_str::<ApiError>(&body) {
                Ok(ApiError { error }) => error,
                Err(_) => format!(
                    "{} answered with status {status}.",
                    crate::host::current().subject
                ),
            },
        )),
    }
}

pub async fn folders(settings: &Settings) -> Result<Vec<FolderInfo>, Failure> {
    request(settings, "GET", "/api/folders").await
}

pub async fn open_folder(settings: &Settings, wanted: &OpenFolder) -> Result<FolderInfo, Failure> {
    let json = serde_json::to_string(wanted).ok();
    exchange(settings, "POST", "/api/folders", json, REQUEST_TIMEOUT_MS).await
}

/// Answers with the folders that are left.
pub async fn close_folder(settings: &Settings, name: &str) -> Result<Vec<FolderInfo>, Failure> {
    request(
        settings,
        "DELETE",
        &format!("/api/folders/{}", encode(name)),
    )
    .await
}

/// Answers with all folders in their new order.
pub async fn pin_folder(
    settings: &Settings,
    name: &str,
    pinned: bool,
) -> Result<Vec<FolderInfo>, Failure> {
    let path = format!("/api/folders/{}/pin", encode(name));
    let json = serde_json::to_string(&PinFolder { pinned }).ok();
    exchange(settings, "PUT", &path, json, REQUEST_TIMEOUT_MS).await
}

pub async fn clone_repo(settings: &Settings, url: String) -> Result<FolderInfo, Failure> {
    let json = serde_json::to_string(&CloneRepo { url }).ok();
    exchange(settings, "POST", "/api/clone", json, CLONE_TIMEOUT_MS).await
}

/// To the Trash of the Mac.
pub async fn delete_session(settings: &Settings, session: &str) -> Result<(), Failure> {
    let path = format!("/api/sessions/{}", encode(session));
    request(settings, "DELETE", &path).await
}

pub async fn rename_session(
    settings: &Settings,
    session: &str,
    title: String,
) -> Result<(), Failure> {
    let path = format!("/api/sessions/{}/title", encode(session));
    let json = serde_json::to_string(&RenameSession { title }).ok();
    exchange(settings, "PUT", &path, json, REQUEST_TIMEOUT_MS).await
}

/// Daemons that open all folders by themselves answer with [`Failure::NotFound`].
pub async fn browse(settings: &Settings, path: Option<&str>) -> Result<Listing, Failure> {
    let query = path.map_or(String::new(), |path| format!("?path={}", encode(path)));
    request(settings, "GET", &format!("/api/browse{query}")).await
}

/// The home folder without a path. Daemons that predate the files answer with
/// [`Failure::NotFound`].
pub async fn files(
    settings: &Settings,
    path: Option<&str>,
    hidden: bool,
) -> Result<FolderListing, Failure> {
    let path = path.map_or(String::new(), |path| format!("&path={}", encode(path)));
    request(
        settings,
        "GET",
        &format!("/api/files?hidden={hidden}{path}"),
    )
    .await
}

pub async fn file_preview(settings: &Settings, path: &str) -> Result<FilePreview, Failure> {
    let path = format!("/api/files/preview?path={}", encode(path));
    request(settings, "GET", &path).await
}

/// Where a page is that an agent names in a chat. It may have to be looked for.
pub async fn named_page(
    settings: &Settings,
    folder: &str,
    session: &str,
    name: &str,
) -> Result<String, Failure> {
    let path = format!(
        "/api/sessions/{}/page?folder={}&name={}",
        encode(session),
        encode(folder),
        encode(name)
    );
    exchange(settings, "GET", &path, None, 3 * REQUEST_TIMEOUT_MS).await
}

async fn change_file<T: DeserializeOwned>(
    settings: &Settings,
    what: &str,
    body: &impl serde::Serialize,
) -> Result<T, Failure> {
    let path = format!("/api/files/{what}");
    let json = serde_json::to_string(body).ok();
    let done = exchange(settings, "POST", &path, json, REQUEST_TIMEOUT_MS).await;
    done.map_err(|failure| match failure {
        Failure::Conflict => Failure::Refused("There is already something with this name.".into()),
        other => other,
    })
}

pub async fn file_ticket(
    settings: &Settings,
    wanted: &TicketRequest,
) -> Result<FileTicket, Failure> {
    change_file(settings, "ticket", wanted).await
}

pub async fn new_folder(settings: &Settings, wanted: &FileName) -> Result<StoredFile, Failure> {
    change_file(settings, "folder", wanted).await
}

pub async fn rename_file(settings: &Settings, wanted: &FileName) -> Result<StoredFile, Failure> {
    change_file(settings, "rename", wanted).await
}

pub async fn move_file(settings: &Settings, wanted: &PlaceFile) -> Result<StoredFile, Failure> {
    change_file(settings, "move", wanted).await
}

pub async fn copy_file(settings: &Settings, wanted: &PlaceFile) -> Result<StoredFile, Failure> {
    change_file(settings, "copy", wanted).await
}

pub async fn trash_file(settings: &Settings, path: String) -> Result<(), Failure> {
    change_file(settings, "trash", &TrashFile { path }).await
}

/// Daemons that predate mentions answer with [`Failure::NotFound`].
pub async fn mentioned_files(
    settings: &Settings,
    folder: &str,
    query: &str,
) -> Result<Vec<FileMatch>, Failure> {
    let (folder, query) = (encode(folder), encode(query));
    let path = format!("/api/folders/{folder}/files?q={query}");
    request(settings, "GET", &path).await
}

/// Signs in a device with the main token. Daemons that know no devices answer with
/// [`Failure::NotFound`].
pub async fn add_device(
    settings: &Settings,
    device: &NewDevice,
    timeout_ms: u32,
) -> Result<DeviceToken, Failure> {
    let json = serde_json::to_string(device).ok();
    exchange(settings, "POST", "/api/devices", json, timeout_ms).await
}

pub async fn devices(settings: &Settings) -> Result<Vec<DeviceInfo>, Failure> {
    request(settings, "GET", "/api/devices").await
}

/// Answers with the devices that are left. `this` is the one that asks.
pub async fn sign_out(settings: &Settings, id: &str) -> Result<Vec<DeviceInfo>, Failure> {
    let path = format!("/api/devices/{}", encode(id));
    request(settings, "DELETE", &path).await
}

pub async fn sign_out_others(settings: &Settings) -> Result<Vec<DeviceInfo>, Failure> {
    request(settings, "DELETE", "/api/devices").await
}

/// Health is public, including when checking a new address before sign-in.
pub async fn health(settings: &Settings) -> Result<protocol::Health, Failure> {
    let public = Settings {
        base: settings.base.clone(),
        ..Settings::default()
    };
    exchange(&public, "GET", "/api/health", None, HEALTH_TIMEOUT_MS).await
}

/// Whether the daemon can be reached now. Any answer counts: only silence says that
/// open sockets are dead too.
pub async fn is_reachable(settings: &Settings) -> bool {
    let answer = health(settings).await;
    !matches!(answer, Err(Failure::Unreachable))
}

/// Daemons that take no speech answer with [`Failure::NotFound`].
pub async fn voice(settings: &Settings) -> Result<VoiceInfo, Failure> {
    request(settings, "GET", "/api/voice").await
}

/// Answers once macOS has loaded the model.
pub async fn load_voice_language(
    settings: &Settings,
    id: String,
    timeout_ms: u32,
) -> Result<VoiceInfo, Failure> {
    let json = serde_json::to_string(&LoadVoiceLanguage { id }).ok();
    exchange(settings, "POST", "/api/voice/language", json, timeout_ms).await
}

/// What is said in a WAV file. Empty if nobody spoke.
pub async fn write_down(
    settings: &Settings,
    language: &str,
    wav: &js_sys::Uint8Array,
    signal: &AbortSignal,
) -> Result<String, Failure> {
    let path = format!("/api/voice?language={}", encode(language));
    let body = Body("audio/wav", wav.into());
    let answer = fetch_text(settings, "POST", &path, Some(body), signal).await?;
    parsed(&answer).map(|VoiceText { text }| text)
}

pub async fn codex_models(settings: &Settings) -> Result<Vec<protocol::CodexModel>, Failure> {
    request(settings, "GET", "/api/codex/models").await
}

pub async fn codex_usage(settings: &Settings) -> Result<UsageSnapshot, Failure> {
    request(settings, "GET", "/api/codex/usage").await
}

pub async fn usage(settings: &Settings) -> Result<UsageSnapshot, Failure> {
    request(settings, "GET", "/api/usage").await
}

/// Daemons that predate the choice of a model answer with [`Failure::NotFound`].
pub async fn options(settings: &Settings) -> Result<PromptOptions, Failure> {
    request(settings, "GET", "/api/options").await
}

/// Daemons that predate quick prompts answer with [`Failure::NotFound`].
pub async fn prompts(settings: &Settings) -> Result<Prompts, Failure> {
    request(settings, "GET", "/api/prompts").await
}

pub async fn save_prompts(settings: &Settings, wanted: &SavePrompts) -> Result<Prompts, Failure> {
    let json = serde_json::to_string(wanted).ok();
    exchange(settings, "PUT", "/api/prompts", json, REQUEST_TIMEOUT_MS).await
}

/// Daemons that predate the schedule answer with [`Failure::NotFound`].
pub async fn jobs(settings: &Settings) -> Result<Vec<Job>, Failure> {
    request(settings, "GET", "/api/jobs").await
}

/// Like the other changes, it answers with the whole list.
pub async fn save_job(settings: &Settings, job: &Job) -> Result<Vec<Job>, Failure> {
    let json = serde_json::to_string(job).ok();
    exchange(settings, "POST", "/api/jobs", json, REQUEST_TIMEOUT_MS).await
}

pub async fn remove_job(settings: &Settings, id: u64) -> Result<Vec<Job>, Failure> {
    request(settings, "DELETE", &format!("/api/jobs/{id}")).await
}

pub async fn run_job(settings: &Settings, id: u64) -> Result<Vec<Job>, Failure> {
    request(settings, "POST", &format!("/api/jobs/{id}/run")).await
}

/// Daemons that predate previews answer with [`Failure::NotFound`].
pub async fn previews(settings: &Settings) -> Result<Previews, Failure> {
    request(settings, "GET", "/api/previews").await
}

pub async fn share_preview(settings: &Settings, port: u16) -> Result<Previews, Failure> {
    let json = serde_json::to_string(&SharePreview { port }).ok();
    exchange(settings, "POST", "/api/previews", json, SHARE_TIMEOUT_MS).await
}

pub async fn stop_preview(settings: &Settings, port: u16) -> Result<Previews, Failure> {
    request(settings, "DELETE", &format!("/api/previews/{port}")).await
}

/// Daemons that predate the list answer with [`Failure::NotFound`].
pub async fn terminals(settings: &Settings) -> Result<Vec<TerminalInfo>, Failure> {
    request(settings, "GET", "/api/terminals").await
}

/// Answers with the terminals that are left.
pub async fn end_terminal(settings: &Settings, id: &str) -> Result<Vec<TerminalInfo>, Failure> {
    let path = format!("/api/terminals/{}", encode(id));
    request(settings, "DELETE", &path).await
}

pub async fn sessions(settings: &Settings, folder: &str) -> Result<Vec<SessionSummary>, Failure> {
    request(
        settings,
        "GET",
        &format!("/api/folders/{}/sessions", encode(folder)),
    )
    .await
}

pub async fn new_session(
    settings: &Settings,
    folder: &str,
    agent: protocol::Agent,
) -> Result<NewSession, Failure> {
    exchange(
        settings,
        "POST",
        &format!("/api/folders/{}/sessions", encode(folder)),
        serde_json::to_string(&protocol::CreateSession { agent }).ok(),
        REQUEST_TIMEOUT_MS,
    )
    .await
}

/// The daemon rechecks Git and waits for the reviewer to start.
pub async fn review(
    settings: &Settings,
    folder: &str,
    source: &str,
    wanted: &protocol::ReviewRequest,
) -> Result<NewSession, Failure> {
    let path = format!(
        "/api/folders/{}/sessions/{}/review",
        encode(folder),
        encode(source)
    );
    exchange(
        settings,
        "POST",
        &path,
        Some(serde_json::to_string(wanted).unwrap()),
        135_000,
    )
    .await
}

/// Lets prompts run in a folder from now on.
pub async fn trust(settings: &Settings, folder: &str) -> Result<FolderInfo, Failure> {
    request(
        settings,
        "POST",
        &format!("/api/folders/{}/trust", encode(folder)),
    )
    .await
}

pub async fn history(
    settings: &Settings,
    session: &str,
    before: Option<u64>,
) -> Result<HistoryPage, Failure> {
    let mut path = format!(
        "/api/sessions/{}/history?limit={HISTORY_PAGE}",
        encode(session)
    );
    if let Some(cursor) = before {
        path += &format!("&before={cursor}");
    }
    request(settings, "GET", &path).await
}

/// Daemons that predate side questions answer with [`Failure::NotFound`].
pub async fn side_question(
    settings: &Settings,
    session: &str,
    question: &SideQuestion,
    signal: &AbortSignal,
) -> Result<SideAnswer, Failure> {
    let path = format!("/api/sessions/{}/btw", encode(session));
    let json = serde_json::to_string(question).ok();
    exchange_until(settings, "POST", &path, json, signal).await
}

pub enum LinkEvent {
    Open,
    Text(String),
    Binary(js_sys::Uint8Array),
    Down {
        /// Whether this attempt had got as far as connecting.
        opened: bool,
    },
}

/// A WebSocket that optionally reconnects itself until closed.
#[derive(Clone)]
pub struct Link(Rc<Inner>);

type Handler = dyn Fn(&Link, LinkEvent);

struct Inner {
    url: RefCell<String>,
    protocols: [String; 2],
    reconnect: bool,
    on_event: Box<Handler>,
    socket: RefCell<Option<WebSocket>>,
    /// Identifies the current attempt; callbacks of earlier ones are ignored.
    attempt: Cell<u32>,
    failures: Cell<u32>,
    opened: Cell<bool>,
    closed: Cell<bool>,
}

fn backoff_ms(failures: u32, jitter: f64) -> u32 {
    let base = 500u32.saturating_mul(1 << failures.min(5)).min(15_000);
    (f64::from(base) * (0.75 + jitter.clamp(0.0, 1.0) / 2.0)) as u32
}

impl Link {
    pub fn open(
        settings: &Settings,
        path: &str,
        reconnect: bool,
        on_event: impl Fn(&Link, LinkEvent) + 'static,
    ) -> Self {
        let link = Link(Rc::new(Inner {
            url: RefCell::new(settings.websocket_url(&page_origin(), path)),
            protocols: settings.websocket_protocols(),
            reconnect,
            on_event: Box::new(on_event),
            socket: RefCell::new(None),
            attempt: Cell::new(0),
            failures: Cell::new(0),
            opened: Cell::new(false),
            closed: Cell::new(false),
        }));
        link.connect();
        link
    }

    /// Makes later connections go to another path.
    pub fn retarget(&self, settings: &Settings, path: &str) {
        let url = settings.websocket_url(&page_origin(), path);
        self.0.url.replace(url);
    }

    pub fn is_open(&self) -> bool {
        self.0
            .socket
            .borrow()
            .as_ref()
            .is_some_and(|s| s.ready_state() == WebSocket::OPEN)
    }

    /// Changes with every connection, so a late verdict on an old one can be ignored.
    pub fn attempt(&self) -> u32 {
        self.0.attempt.get()
    }

    pub fn send_text(&self, text: &str) -> bool {
        self.is_open()
            && self
                .0
                .socket
                .borrow()
                .as_ref()
                .is_some_and(|s| s.send_with_str(text).is_ok())
    }

    pub fn send_bytes(&self, bytes: &[u8]) -> bool {
        self.is_open()
            && self
                .0
                .socket
                .borrow()
                .as_ref()
                .is_some_and(|s| s.send_with_u8_array(bytes).is_ok())
    }

    /// Reconnects now if the socket is down, or in any case when `force` is set.
    pub fn kick(&self, force: bool) {
        if self.0.closed.get() || (self.is_open() && !force) {
            return;
        }
        self.0.failures.set(0);
        if self.is_open() {
            self.emit(LinkEvent::Down { opened: true });
        }
        self.connect();
    }

    pub fn close(&self) {
        self.0.closed.set(true);
        self.0.attempt.set(self.0.attempt.get() + 1);
        self.detach();
    }

    fn emit(&self, event: LinkEvent) {
        (self.0.on_event)(self, event);
    }

    fn detach(&self) {
        if let Some(socket) = self.0.socket.take() {
            socket.set_onopen(None);
            socket.set_onmessage(None);
            socket.set_onclose(None);
            let _ = socket.close();
        }
    }

    fn connect(&self) {
        self.detach();
        let attempt = self.0.attempt.get() + 1;
        self.0.attempt.set(attempt);
        self.0.opened.set(false);
        let protocols = string_array(&self.0.protocols);
        let url = self.0.url.borrow().clone();
        let Ok(socket) = WebSocket::new_with_str_sequence(&url, &protocols) else {
            let link = self.clone();
            spawn_local(async move { link.went_down(attempt) });
            return;
        };
        socket.set_binary_type(BinaryType::Arraybuffer);

        let link = self.clone();
        let on_open = Closure::<dyn Fn()>::new(move || {
            if link.0.attempt.get() == attempt {
                link.0.opened.set(true);
                link.emit(LinkEvent::Open);
            }
        });
        let link = self.clone();
        let on_message = Closure::<dyn Fn(MessageEvent)>::new(move |event: MessageEvent| {
            if link.0.attempt.get() != attempt {
                return;
            }
            link.0.failures.set(0);
            let data = event.data();
            if let Some(text) = data.as_string() {
                link.emit(LinkEvent::Text(text));
            } else if data.is_instance_of::<js_sys::ArrayBuffer>() {
                link.emit(LinkEvent::Binary(js_sys::Uint8Array::new(&data)));
            }
        });
        let link = self.clone();
        let on_close = Closure::<dyn Fn()>::new(move || link.went_down(attempt));
        // Handing the closures to the garbage collector ties them to the socket.
        socket.set_onopen(Some(on_open.into_js_value().unchecked_ref()));
        socket.set_onmessage(Some(on_message.into_js_value().unchecked_ref()));
        socket.set_onclose(Some(on_close.into_js_value().unchecked_ref()));
        self.0.socket.replace(Some(socket));

        let link = self.clone();
        spawn_local(async move {
            sleep(CONNECT_TIMEOUT_MS).await;
            if link.0.attempt.get() == attempt && !link.0.opened.get() {
                link.detach();
                link.went_down(attempt);
            }
        });
    }

    fn went_down(&self, attempt: u32) {
        if self.0.attempt.get() != attempt || self.0.closed.get() {
            return;
        }
        self.0.attempt.set(attempt + 1);
        self.detach();
        self.emit(LinkEvent::Down {
            opened: self.0.opened.get(),
        });
        if !self.0.reconnect || self.0.attempt.get() != attempt + 1 {
            return;
        }
        let failures = self.0.failures.get();
        self.0.failures.set(failures + 1);
        let link = self.clone();
        spawn_local(async move {
            sleep(backoff_ms(failures, js_sys::Math::random())).await;
            if link.0.attempt.get() == attempt + 1 && !link.0.closed.get() {
                link.connect();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_to_a_cap() {
        assert_eq!(backoff_ms(0, 0.5), 500);
        assert_eq!(backoff_ms(3, 0.5), 4_000);
        assert_eq!(backoff_ms(40, 0.5), 15_000);
        assert!(backoff_ms(40, 1.0) <= 18_750 && backoff_ms(0, 0.0) >= 375);
    }
}
