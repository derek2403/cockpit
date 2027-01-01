//! HTTP routes. Everything under `/api` and `/ws` answers errors as JSON.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, FromRequestParts, Path, Query, Request, State, WebSocketUpgrade,
        rejection::{JsonRejection, QueryRejection},
        ws::rejection::WebSocketUpgradeRejection,
    },
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{MethodRouter, any, delete, get, post, put},
};
use protocol::{
    ApiError, ContextUsage, DashboardEvent, FolderInfo, Health, HistoryPage, HostKind, Listing,
    MAX_PROMPT_BYTES, MAX_SAVED_PROMPTS, NewSession, OpenFolder, PinFolder, PromptOptions, Prompts,
    RenameSession, SavePrompts, SessionSummary, TerminalInfo, UsageSnapshot, WS_PROTOCOL,
};
use serde::{Deserialize, de::DeserializeOwned};
use tower_http::{
    compression::CompressionLayer,
    cors::{AllowPrivateNetwork, CorsLayer},
};
use uuid::Uuid;

use crate::{
    auth, browse, btw, changes, chat, devices, files, flags, folders, live, mac, mentions, opened,
    outside, previews,
    prompts::Refusal,
    push, schedule, screen, sessions,
    state::{Shared, Web},
    terminal::{self, Caller, Target},
    transcript::{self, HistoryError, Page},
    ui, uploads, wake,
};

const DEFAULT_PAGE: usize = 200;
const MAX_PAGE: usize = 1000;
/// Room for a 1 MB prompt with JSON escapes; the runner enforces the real limit.
const MAX_CHAT_MESSAGE: usize = 8 << 20;
const MAX_TERMINAL_MESSAGE: usize = 4 << 20;
/// Room for all saved prompts with JSON escapes, which can take six bytes for one.
const MAX_PROMPTS_BODY: usize = 6 * MAX_SAVED_PROMPTS * MAX_PROMPT_BYTES + (1 << 20);

/// Room for one prompt with JSON escapes.
const MAX_JOB_BODY: usize = 6 * MAX_PROMPT_BYTES + (1 << 16);

/// An error response with an [`ApiError`] body.
#[derive(Debug)]
pub struct ApiFailure(pub StatusCode, pub String);

impl IntoResponse for ApiFailure {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError { error: self.1 })).into_response()
    }
}

pub type Reply<T> = Result<Json<T>, ApiFailure>;

fn work(state: Shared) -> Router<Web> {
    // Refuse before extracting a body or upgrading a socket, inside the token check.
    let mac_only = |route: MethodRouter<Shared>| match state.config.host {
        HostKind::Mac => route,
        HostKind::Server => route.route_layer(middleware::from_fn(|_: Request, _: Next| async {
            ApiFailure(
                StatusCode::NOT_IMPLEMENTED,
                "This feature is disabled on the server.".into(),
            )
        })),
    };
    let api = Router::new()
        .route(
            "/api/folders/{name}/commands/{agent}",
            get(crate::commands::list),
        )
        .route(
            "/api/folders/{name}/agents",
            get(crate::inventory::get)
                .put(crate::inventory::save)
                .post(crate::inventory::switch),
        )
        .route("/api/agents", get(agents))
        .route(
            "/api/host/return/results",
            get(crate::host::returning::results),
        )
        .route(
            "/api/host/return/export/{id}",
            get(crate::host::returning::export),
        )
        .route(
            "/api/interrupted",
            get(crate::active_runs::list).post(crate::active_runs::recover),
        )
        .route(
            "/api/brain/usage",
            get(crate::brain::usage::get).post(crate::brain::usage::change),
        )
        .route(
            "/api/brain/board",
            get(crate::brain::board::get).post(crate::brain::board::change),
        )
        .route("/api/brain/progress", get(crate::brain::board::progress))
        .route("/api/brain/branches", get(crate::brain::review::get))
        .route(
            "/api/brain/plan",
            get(crate::brain::planning::get).post(crate::brain::planning::change),
        )
        .route(
            "/api/brain/claude-notes",
            get(crate::brain::planning::claude_notes),
        )
        .route(
            "/api/brain",
            get(crate::brain::list)
                .post(crate::brain::change)
                .layer(DefaultBodyLimit::max(MAX_JOB_BODY)),
        )
        .route("/api/codex/models", get(crate::codex::models))
        .route("/api/codex/usage", get(crate::codex::usage))
        .route("/api/usage", get(usage))
        .route("/api/options", get(prompt_options))
        .route("/api/folders", get(list_folders).post(open_folder))
        .route("/api/folders/{name}", delete(close_folder))
        .route("/api/folders/{name}/pin", put(pin_folder))
        .route("/api/browse", get(browse))
        .route(
            "/api/folders/{name}/sessions",
            get(list_sessions).post(new_session),
        )
        .route("/api/folders/{name}/sessions/{id}/review", post(review))
        .route("/api/folders/{name}/trust", post(trust_folder))
        .route("/api/folders/{name}/files", get(mentions::find))
        .merge(crate::search::router())
        .merge(changes::router())
        .merge(crate::run::router())
        .merge(crate::storage::router())
        .merge(crate::journal::router())
        .merge(crate::voice::router())
        .route("/api/sessions/{id}", delete(delete_session))
        .route("/api/sessions/{id}/title", put(rename_session))
        .route("/api/sessions/{id}/history", get(history))
        .route("/api/sessions/{id}/mark", put(crate::library::mark))
        .route("/api/folders/{name}/library", get(crate::library::list))
        .route(
            "/api/sessions/{id}/picture",
            get(crate::files::picture::picture),
        )
        .route("/api/sessions/{id}/page", get(crate::files::picture::page))
        .route("/api/sessions/{id}/find", post(crate::library::find))
        .route("/api/sessions/{id}/fork", post(crate::fork::fork))
        .route("/api/sessions/{id}/markdown", get(crate::markdown::export))
        .route(
            "/api/sessions/{id}/child",
            get(crate::child::read).post(crate::child::send),
        )
        .route("/api/sessions/{id}/tasks/stop", post(stop_task))
        .route("/api/sessions/{id}/btw", post(btw::ask))
        .route(
            "/api/prompts",
            get(prompts)
                .put(save_prompts)
                .layer(DefaultBodyLimit::max(MAX_PROMPTS_BODY)),
        )
        .route(
            "/api/jobs",
            get(schedule::list)
                .post(schedule::save)
                .layer(DefaultBodyLimit::max(MAX_JOB_BODY)),
        )
        .route("/api/jobs/{id}", delete(schedule::remove))
        .route("/api/jobs/{id}/run", post(schedule::run_now))
        .route("/api/jobs/{id}/overdue", post(schedule::decide))
        .route("/api/previews", get(previews::list).post(previews::share))
        .route("/api/previews/{port}", delete(previews::stop))
        .route("/api/terminals", get(terminals))
        .route("/api/terminals/{id}", delete(end_terminal))
        .route("/api/push/test", post(push::test))
        .route(
            "/api/hooks/permission",
            post(outside::ask).layer(DefaultBodyLimit::max(outside::MAX_EVENT)),
        )
        .route("/api/wake", mac_only(get(wake::status).put(wake::set)))
        .route(
            "/api/update",
            get(crate::update::status).merge(mac_only(put(crate::update::set))),
        )
        .route("/api/mac", get(mac::status))
        .route(
            "/api/mac/awake",
            mac_only(get(mac::awake).put(mac::set_awake)),
        )
        .route("/api/mac/stop", post(mac::stop))
        .route(
            "/api/mac/clipboard",
            mac_only(
                get(mac::clipboard)
                    .put(mac::set_clipboard)
                    .layer(DefaultBodyLimit::max(mac::MAX_CLIPBOARD_BODY)),
            ),
        )
        .route("/api/screen", mac_only(get(screen::status)))
        .route("/api/uploads", post(uploads::create))
        .route(
            "/api/uploads/{id}",
            get(uploads::read).delete(uploads::delete),
        )
        .route("/api/files", get(files::list))
        .route("/api/files/preview", get(files::preview))
        .route("/api/files/ticket", post(files::ticket))
        .route("/api/files/upload", post(files::upload))
        .route("/api/files/folder", post(files::new_folder))
        .route("/api/files/rename", post(files::rename))
        .route("/api/files/move", post(files::move_into))
        .route("/api/files/copy", post(files::copy_into))
        .route("/api/files/trash", post(files::trash))
        .route(
            "/api/files/text",
            get(files::text::read)
                .put(files::text::save)
                .layer(DefaultBodyLimit::max(files::text::MAX_BODY)),
        )
        .route("/api", any(unknown))
        .route("/api/{*rest}", any(unknown))
        .layer(CompressionLayer::new());
    let sockets = Router::new()
        .route("/ws/chat/{session_id}", get(chat_socket))
        .route("/ws/events", get(events_socket))
        .route("/ws/terminal", get(terminal_socket))
        .route("/ws/screen", mac_only(get(screen_socket)))
        .route("/ws", any(unknown))
        .route("/ws/{*rest}", any(unknown));

    Router::new()
        .merge(api)
        .merge(sockets)
        .route(
            "/brain/mcp",
            post(crate::brain::mcp::serve).layer(DefaultBodyLimit::max(64 << 10)),
        )
        // Without the token, for `<video>` and downloads: the ticket in it is the key.
        .route("/files/{ticket}", get(files::serve))
        .route_layer(middleware::from_fn_with_state(state.clone(), admit))
        .with_state(state)
}

// Also covers existing connections in the interval before the role monitor
// wakes. Long requests check again at the point where work starts.
async fn admit(
    State(state): State<Shared>,
    req: Request,
    next: Next,
) -> Result<Response, ApiFailure> {
    state.work().await?;
    Ok(next.run(req).await)
}

pub fn router(state: Web) -> Router {
    let common = Router::new()
        .route("/api/health", get(health))
        .route("/api/host", get(crate::host::get))
        .route("/api/host/return", post(crate::host::returning::start))
        .route("/api/host/take-over", post(crate::host::takeover::start))
        .route("/api/host/alert", put(crate::host::alert::set))
        .route("/api/host/resolve", post(crate::peer::resolve))
        .route(
            "/api/push",
            get(push::key)
                .post(push::subscribe)
                .delete(push::unsubscribe),
        )
        .route(
            "/api/devices",
            get(devices::list)
                .post(devices::add)
                .delete(devices::sign_out_others)
                .layer(DefaultBodyLimit::max(devices::MAX_BODY)),
        )
        .layer(CompressionLayer::new());
    let auth = middleware::from_fn_with_state(state.clone(), auth::require_token);
    let mut router = match &state {
        Web::Active(app) => common
            .merge(work(app.clone()))
            .route(
                "/api/devices/{id}",
                delete(devices::sign_out).layer(CompressionLayer::new()),
            )
            .method_not_allowed_fallback(|| async {
                ApiFailure(StatusCode::METHOD_NOT_ALLOWED, "method not allowed".into())
            })
            .fallback(ui::serve)
            .layer(auth),
        // Only the common routes take credentials. Reject everything else before
        // decoding any body, ticket, tool request or WebSocket upgrade.
        Web::Standby(_) => common
            .layer(auth)
            .route("/api", any(crate::host::standby))
            .route("/api/{*rest}", any(crate::host::standby))
            .route("/ws", any(crate::host::standby))
            .route("/ws/{*rest}", any(crate::host::standby))
            .route("/files/{*rest}", any(crate::host::standby))
            .route("/brain/mcp", any(crate::host::standby))
            .method_not_allowed_fallback(crate::host::standby)
            .fallback(get(ui::serve).fallback(crate::host::standby)),
    };
    // Outside dashboard authentication, including on standby.
    if state.config.peer.is_some() {
        router = router.merge(crate::peer::router(state.clone()));
    }
    if let Some(cors) = cors(&state.config.allowed_origins) {
        // Outside the token check: a preflight cannot carry the header.
        router = router.layer(cors);
    }
    router.layer(middleware::from_fn(finish)).with_state(state)
}

fn cors(origins: &[String]) -> Option<CorsLayer> {
    if origins.is_empty() {
        return None;
    }
    let origins: Vec<HeaderValue> = origins
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    Some(
        CorsLayer::new()
            .allow_origin(origins)
            .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE])
            .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
            .allow_private_network(AllowPrivateNetwork::yes())
            .max_age(std::time::Duration::from_secs(3600)),
    )
}

async fn finish(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let is_framed = res.extensions_mut().remove::<files::Framed>().is_some();
    let headers = res.headers_mut();
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    ui::harden(headers);
    if is_framed {
        // Its policy names who may, which this header cannot.
        headers.remove(header::X_FRAME_OPTIONS);
    }
    res
}

async fn unknown() -> ApiFailure {
    ApiFailure(StatusCode::NOT_FOUND, "no such endpoint".into())
}

async fn health(State(state): State<Web>) -> Json<Health> {
    Json(Health {
        host: state.config.host,
        status: "ok".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        uptime_secs: state.started.elapsed().as_secs(),
    })
}

async fn usage(State(state): State<Shared>) -> Json<UsageSnapshot> {
    Json(state.usage.snapshot())
}

async fn prompt_options(State(state): State<Shared>) -> Reply<PromptOptions> {
    blocking(move || {
        let mut options = state.settings.prompt_options();
        options.codex = state.config.codex_bin.is_some();
        let mode = state.config.permission_mode.as_deref();
        options.claude_manual = state.settings.can_ask_first(mode);
        options.codex_manual = options.codex && state.settings.bypass(mode);
        options
    })
    .await
    .map(Json)
}

async fn list_folders(State(state): State<Shared>) -> Reply<Vec<FolderInfo>> {
    blocking(move || folders::list(&state)).await.map(Json)
}

/// The user has chosen this folder. It says nothing about trust.
async fn open_folder(
    State(state): State<Shared>,
    body: Result<Json<OpenFolder>, JsonRejection>,
) -> Reply<FolderInfo> {
    let Json(wanted) = body.map_err(|e| ApiFailure(e.status(), e.body_text()))?;
    let shared = state.clone();
    let info = blocking(move || {
        let folder = shared.opened.open(&wanted)?;
        Ok(folders::describe(&shared, &folder.name))
    })
    .await?
    .map_err(|refusal| match refusal {
        opened::Refusal::NotAllowed => bad_request(
            "There is no such folder, or it cannot be opened: only folders in your home folder \
             can, other than hidden ones and Library",
        ),
        opened::Refusal::Io(e) => not_saved("folders.json", &e),
    })?;
    state.notify(DashboardEvent::FoldersChanged);
    info.map(Json).ok_or_else(not_open)
}

async fn close_folder(
    State(state): State<Shared>,
    Path(name): Path<String>,
) -> Reply<Vec<FolderInfo>> {
    let shared = state.clone();
    let left = blocking(move || {
        let was_open = shared.opened.close(&name)?;
        Ok(was_open.then(|| folders::list(&shared)))
    })
    .await?
    .map_err(|e: std::io::Error| not_saved("folders.json", &e))?
    .ok_or_else(not_open)?;
    state.notify(DashboardEvent::FoldersChanged);
    Ok(Json(left))
}

async fn pin_folder(
    State(state): State<Shared>,
    Path(name): Path<String>,
    body: Result<Json<PinFolder>, JsonRejection>,
) -> Reply<Vec<FolderInfo>> {
    let Json(wanted) = body.map_err(|e| ApiFailure(e.status(), e.body_text()))?;
    let shared = state.clone();
    let folders = blocking(move || {
        let is_open = shared.opened.pin(&name, wanted.pinned)?;
        Ok(is_open.then(|| folders::list(&shared)))
    })
    .await?
    .map_err(|e: std::io::Error| not_saved("folders.json", &e))?
    .ok_or_else(not_open)?;
    state.notify(DashboardEvent::FoldersChanged);
    Ok(Json(folders))
}

/// To the Trash, with what belongs to it, so that it can be put back.
async fn delete_session(
    State(state): State<Shared>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiFailure> {
    delete_chat(&state, session_id(&id)?).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn delete_chat(state: &Shared, id: Uuid) -> Result<(), ApiFailure> {
    let shared = state.clone();
    if state.chats.is_codex(id) {
        crate::codex::change(state, id, None).await?;
    } else {
        blocking(move || sessions::delete(&shared, id)).await??;
    }
    flags::seen(state, id);
    state.notify(DashboardEvent::FoldersChanged);
    Ok(())
}

async fn rename_session(
    State(state): State<Shared>,
    Path(id): Path<String>,
    body: Result<Json<RenameSession>, JsonRejection>,
) -> Result<StatusCode, ApiFailure> {
    let id = session_id(&id)?;
    let Json(wanted) = body.map_err(|e| ApiFailure(e.status(), e.body_text()))?;
    let shared = state.clone();
    if state.chats.is_codex(id) {
        crate::codex::change(&state, id, Some(sessions::title(&wanted.title)?)).await?;
    } else {
        let title = wanted.title.clone();
        blocking(move || sessions::rename(&shared, id, &title)).await??;
    }
    state.brain.rename(&state, id, &wanted.title).await?;
    state.notify(DashboardEvent::FoldersChanged);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct BrowseQuery {
    path: Option<std::path::PathBuf>,
}

async fn browse(
    State(state): State<Shared>,
    query: Result<Query<BrowseQuery>, QueryRejection>,
) -> Reply<Listing> {
    let query = parsed(query)?;
    blocking(move || browse::list(&state, query.path.as_deref()))
        .await?
        .map(Json)
        .map_err(|reason| bad_request(&reason))
}

async fn agents(State(state): State<Shared>) -> Reply<Vec<protocol::AgentSnapshot>> {
    blocking(move || Json(state.runner.agents(&state.opened.usable()))).await
}

async fn list_sessions(
    State(state): State<Shared>,
    Path(name): Path<String>,
) -> Reply<Vec<SessionSummary>> {
    let folder = resolve(&state, &name).await?;
    let mut chats = sessions::list(&state, name, folder).await;
    let names = state.brain.names();
    for chat in &mut chats {
        if let Some(name) = names.get(&chat.session_id) {
            chat.title.clone_from(name);
            chat.in_task = true;
        }
    }
    Ok(Json(chats))
}

async fn new_session(
    State(state): State<Shared>,
    Path(name): Path<String>,
    wanted: Option<Json<protocol::CreateSession>>,
) -> Result<(StatusCode, Json<NewSession>), ApiFailure> {
    resolve(&state, &name).await?;
    let agent = wanted.map(|Json(w)| w.agent).unwrap_or_default();
    let id = create_chat(&state, &name, agent).await?;
    Ok((
        StatusCode::CREATED,
        Json(NewSession {
            agent,
            session_id: id.to_string(),
            folder: name,
        }),
    ))
}

/// The source identifies the reviewer. No conversation or draft is copied.
async fn review(
    State(state): State<Shared>,
    Path((name, source)): Path<(String, String)>,
    wanted: Option<Json<protocol::ReviewRequest>>,
) -> Result<(StatusCode, Json<NewSession>), ApiFailure> {
    use protocol::Agent;
    let source = session_id(&source)?;
    if state.config.codex_bin.is_none() && wanted.is_none() {
        return Err(bad_request("Codex is unavailable"));
    }
    let agent = match state.chats.get(source) {
        Some(chat) if chat.folder != name => {
            return Err(bad_request("This chat belongs to another folder"));
        }
        Some(chat) if chat.agent == Agent::Codex => Agent::Claude,
        Some(_) => Agent::Codex,
        None => {
            // Claude chats from outside cockpit have only a transcript.
            let shared = state.clone();
            let folder = name.clone();
            let (_, transcript) = blocking(move || crate::runner::locate(&shared, &folder, source))
                .await?
                .map_err(|e| bad_request(&e))?;
            transcript.ok_or_else(|| bad_request("Unknown chat"))?;
            Agent::Codex
        }
    };
    let mut review = wanted.map(|Json(w)| w).unwrap_or(protocol::ReviewRequest {
        agent,
        ..Default::default()
    });
    let agent = review.agent;
    changes::check_review(&state, &name, &mut review).await?;
    let id = create_chat(&state, &name, agent).await?;
    let session = state.runner.session(id);
    let options = protocol::RunOptions {
        plan: true,
        ..Default::default()
    };
    let (ready, started) = tokio::sync::oneshot::channel();
    crate::runner::start(
        &state,
        &session,
        name.clone(),
        crate::runner::Prompt::Review(ready, review),
        options,
        Vec::new(),
    )
    .await
    .map_err(|e| bad_request(&e))?;
    started
        .await
        .map_err(|_| bad_request("The review could not start"))?
        .map_err(|e| bad_request(&e))?;
    Ok((
        StatusCode::CREATED,
        Json(NewSession {
            agent,
            session_id: id.to_string(),
            folder: name,
        }),
    ))
}

pub(crate) async fn create_chat(
    state: &Shared,
    name: &str,
    agent: protocol::Agent,
) -> Result<Uuid, ApiFailure> {
    if agent == protocol::Agent::Codex && state.config.codex_bin.is_none() {
        return Err(bad_request("Codex is unavailable"));
    }
    let id = Uuid::new_v4();
    let state = state.clone();
    let folder = name.to_owned();
    blocking(move || {
        state.chats.save(
            id,
            sessions::Chat {
                folder,
                agent,
                thread: None,
                unconfirmed: false,
            },
        )
    })
    .await?
    .map_err(|e| not_saved("chats.json", &e))?;
    Ok(id)
}

/// The user has confirmed that Claude may run in this folder.
async fn trust_folder(State(state): State<Shared>, Path(name): Path<String>) -> Reply<FolderInfo> {
    let folder = resolve(&state, &name).await?;
    let info = blocking({
        let state = state.clone();
        move || {
            state.trust.confirm(&folder).map(|()| {
                tracing::info!("trusted by the user: {}", folder.display());
                folders::describe(&state, &name)
            })
        }
    })
    .await?
    .map_err(|e| not_saved("trusted.json", &e))?;
    state.notify(DashboardEvent::FoldersChanged);
    info.map(Json).ok_or_else(not_open)
}

async fn prompts(State(state): State<Shared>) -> Reply<Prompts> {
    blocking(move || state.prompts.snapshot()).await.map(Json)
}

async fn save_prompts(
    State(state): State<Shared>,
    body: Result<Json<SavePrompts>, JsonRejection>,
) -> Reply<Prompts> {
    // The reason in the rejection can quote the prompts.
    let Json(wanted) = body.map_err(|e| {
        ApiFailure(
            e.status(),
            "that is not a list of prompts, or too large".into(),
        )
    })?;
    let store = Arc::clone(&state);
    let (prompts, changed) = blocking(move || store.prompts.save(wanted))
        .await?
        .map_err(|refusal| match refusal {
            Refusal::Invalid(reason) => bad_request(&reason),
            Refusal::Conflict => ApiFailure(
                StatusCode::CONFLICT,
                "The saved prompts were changed on another device meanwhile".into(),
            ),
            Refusal::Io(e) => {
                tracing::error!("cannot save prompts.json: {e}");
                ApiFailure(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "The prompts cannot be saved".into(),
                )
            }
        })?;
    if changed {
        state.notify(DashboardEvent::PromptsChanged);
    }
    Ok(Json(prompts))
}

async fn terminals(State(state): State<Shared>) -> Json<Vec<TerminalInfo>> {
    Json(state.terminals.list())
}

async fn end_terminal(
    State(state): State<Shared>,
    Path(id): Path<String>,
) -> Reply<Vec<TerminalInfo>> {
    if !id.parse().is_ok_and(|id| state.terminals.end(id)) {
        return Err(ApiFailure(StatusCode::NOT_FOUND, "no such terminal".into()));
    }
    Ok(Json(state.terminals.list()))
}

#[derive(Deserialize)]
struct HistoryQuery {
    limit: Option<usize>,
    before: Option<u64>,
}

async fn history(
    State(state): State<Shared>,
    Path(id): Path<String>,
    query: Result<Query<HistoryQuery>, QueryRejection>,
) -> Reply<HistoryPage> {
    let query = parsed(query)?;
    let id = session_id(&id)?;
    let limit = query.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
    history_page(state, id, query.before, limit).await
}

pub(crate) async fn history_page(
    state: Shared,
    id: Uuid,
    before: Option<u64>,
    limit: usize,
) -> Reply<HistoryPage> {
    if state.chats.is_codex(id) {
        return crate::codex::page(&state, id, before, limit).await;
    }
    let slots = Arc::clone(&state);
    let _slot = slots.scan_slots.acquire().await.map_err(|_| internal())?;
    blocking(move || {
        if !folders::is_session_open(&state, id) {
            return Err(not_open());
        }
        let bounds = state
            .runner
            .history_bounds(&state.config.projects_dir(), id);
        // A Claude process elsewhere may still be busy with what it has started.
        let alive_since = live::held_since(&state.config.live_sessions_dir(), id, &[]);
        let page = match bounds.transcript {
            Some(path) => transcript::page(&path, bounds.end, before, limit, alive_since).map_err(
                |e| match e {
                    HistoryError::BadCursor => {
                        bad_request("before is not a cursor of this session")
                    }
                    HistoryError::Io(e) => {
                        tracing::warn!("cannot read {}: {e}", path.display());
                        ApiFailure(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "the transcript cannot be read".into(),
                        )
                    }
                },
            )?,
            None => Page::default(),
        };
        let context = page.used_tokens.map(|used_tokens| ContextUsage {
            used_tokens,
            window_tokens: page.model.as_deref().and_then(|m| state.windows.get(m)),
        });
        Ok(Json(HistoryPage {
            agent: state.chats.get(id).map(|c| c.agent).unwrap_or_default(),
            session_id: id.to_string(),
            items: page.items,
            prev_cursor: page.prev_cursor,
            completed_run_id: Some(bounds.completed_run_id),
            model: page.model,
            context,
        }))
    })
    .await?
}

/// An upgrade that echoes only the version protocol, never the one holding the token.
struct Upgrade(WebSocketUpgrade);

impl FromRequestParts<Shared> for Upgrade {
    type Rejection = ApiFailure;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &Shared,
    ) -> Result<Self, ApiFailure> {
        WebSocketUpgrade::from_request_parts(parts, state)
            .await
            .map(|ws| Self(ws.protocols([WS_PROTOCOL])))
            .map_err(|e: WebSocketUpgradeRejection| ApiFailure(e.status(), e.body_text()))
    }
}

async fn chat_socket(
    State(state): State<Shared>,
    Path(id): Path<String>,
    Upgrade(ws): Upgrade,
) -> Result<Response, ApiFailure> {
    let id = session_id(&id)?;
    let shared = state.clone();
    if !blocking(move || folders::is_session_open(&shared, id)).await? {
        return Err(not_open());
    }
    Ok(ws
        .max_message_size(MAX_CHAT_MESSAGE)
        .max_frame_size(MAX_CHAT_MESSAGE)
        .on_upgrade(move |socket| tracked(state, move |s| chat::serve_chat(s, socket, id))))
}

async fn events_socket(State(state): State<Shared>, Upgrade(ws): Upgrade) -> Response {
    ws.max_message_size(64 << 10)
        .on_upgrade(move |socket| tracked(state, move |s| chat::serve_events(s, socket)))
}

#[derive(Deserialize)]
struct TerminalQuery {
    /// A running terminal; without it a new one is started.
    id: Option<String>,
    folder: Option<String>,
    cols: Option<u16>,
    rows: Option<u16>,
    /// What the client calls itself, and whether it takes a terminal from another one.
    client: Option<String>,
    #[serde(default)]
    take: bool,
}

async fn terminal_socket(
    State(state): State<Shared>,
    query: Result<Query<TerminalQuery>, QueryRejection>,
    Upgrade(ws): Upgrade,
) -> Result<Response, ApiFailure> {
    let query = parsed(query)?;
    let target = match (query.id, query.folder.filter(|f| !f.is_empty())) {
        (Some(id), _) => Target::Reattach(id.parse().ok()),
        (None, Some(name)) => Target::Start {
            cwd: resolve(&state, &name).await?,
            folder: Some(name),
        },
        (None, None) => Target::Start {
            cwd: state.config.watch_root.clone(),
            folder: None,
        },
    };
    let caller = Caller {
        name: query.client,
        take: query.take,
    };
    let size = terminal::size(query.cols.unwrap_or(80), query.rows.unwrap_or(24));
    Ok(ws
        .max_message_size(MAX_TERMINAL_MESSAGE)
        .on_upgrade(move |socket| {
            tracked(state, move |s| {
                terminal::serve(s, socket, target, caller, size)
            })
        }))
}

async fn screen_socket(State(state): State<Shared>, Upgrade(ws): Upgrade) -> Response {
    ws.max_message_size(screen::MAX_MESSAGE)
        .max_frame_size(screen::MAX_MESSAGE)
        .on_upgrade(move |socket| tracked(state, move |s| screen::serve(s, socket)))
}

/// Lets shutdown wait for the socket's cleanup.
async fn tracked<F: Future<Output = ()>>(state: Shared, serve: impl FnOnce(Shared) -> F) {
    let task = serve(state.clone());
    state.tasks.track_future(task).await;
}

pub async fn resolve(state: &Shared, name: &str) -> Result<std::path::PathBuf, ApiFailure> {
    let (state, name) = (state.clone(), name.to_owned());
    blocking(move || state.opened.resolve(&name))
        .await?
        .ok_or_else(not_open)
}

pub fn not_open() -> ApiFailure {
    ApiFailure(StatusCode::NOT_FOUND, "this folder is not open".into())
}

pub fn not_saved(file: &str, e: &std::io::Error) -> ApiFailure {
    tracing::error!("cannot save {file}: {e}");
    ApiFailure(
        StatusCode::INTERNAL_SERVER_ERROR,
        "the decision cannot be saved".into(),
    )
}

async fn stop_task(
    State(state): State<Shared>,
    Path(id): Path<String>,
    Json(key): Json<String>,
) -> Reply<()> {
    let session = state.runner.session(session_id(&id)?);
    crate::runner::stop_task(&session, key)
        .await
        .map(Json)
        .map_err(|error| bad_request(&error))
}

pub fn session_id(raw: &str) -> Result<Uuid, ApiFailure> {
    folders::parse_session_id(raw).ok_or_else(|| bad_request("the session id is not a UUID"))
}

pub fn parsed<T: DeserializeOwned>(
    query: Result<Query<T>, QueryRejection>,
) -> Result<T, ApiFailure> {
    query
        .map(|Query(q)| q)
        .map_err(|e| bad_request(&e.body_text()))
}

pub fn bad_request(message: &str) -> ApiFailure {
    ApiFailure(StatusCode::BAD_REQUEST, message.to_owned())
}

pub fn internal() -> ApiFailure {
    ApiFailure(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
}

pub async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiFailure> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| internal())
}
