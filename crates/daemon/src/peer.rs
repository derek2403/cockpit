//! Compare switch histories, never wall-clock timestamps. Silence grants no authority.
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{
    Extension, Json, Router,
    body::{Body, to_bytes},
    extract::{Query, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hyper_tls::HttpsConnector;
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use protocol::HostKind;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::{
    auth,
    config::{Config, Peer},
    host::{self, Phase, Role},
    routes::{ApiFailure, Reply, blocking, internal},
    server::Connection,
    state::{Web, lock, now_ms},
};

const ROLE: &str = "/api/peer/role";

pub(crate) fn router(state: Web) -> Router<Web> {
    Router::new()
        .route(ROLE, get(role))
        .route("/api/peer/step-down", post(step_down))
        .route_layer(middleware::from_fn_with_state(state, require_key))
}

async fn require_key(State(state): State<Web>, req: Request, next: Next) -> Response {
    // Axum also routes HEAD to GET handlers.
    if req.method() == Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let authorized = state.config.peer.as_ref().is_some_and(|peer| {
        auth::header_token(req.headers()).is_some_and(|token| peer.key.matches(token))
    });
    if !authorized {
        return ApiFailure(StatusCode::UNAUTHORIZED, "Missing or wrong peer key".into())
            .into_response();
    }
    if let Some(connection) = req.extensions().get::<Connection>() {
        connection.authenticated(&state.guests);
    }
    next.run(req).await
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Answer {
    active: HostKind,
    switch: Option<String>,
    parent: Option<String>,
    earlier: Vec<String>,
    phase: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    split_with: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_return: Option<String>,
    /// What runs on the active host. A daemon from before this existed sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work: Option<host::alert::AtWork>,
}

impl Answer {
    fn new(active: HostKind, role: Option<&Role>) -> Self {
        Self {
            active,
            switch: role.map(|r| r.switch.clone()),
            parent: role.and_then(|r| r.parent.clone()),
            earlier: role.map(|r| r.earlier.clone()).unwrap_or_default(),
            at_ms: None,
            base: None,
            split_with: None,
            request_return: None,
            work: None,
            phase: role.map_or(Phase::Active, |r| r.phase),
        }
    }
}

#[derive(Deserialize)]
struct Details {
    #[serde(default)]
    full: bool,
}

async fn role(State(state): State<Web>, Query(details): Query<Details>) -> Reply<Answer> {
    // A switch may already be on disk before the monitor notices it.
    let current = host::read(state.config.role_file.clone())
        .await
        .map_err(|_| internal())?;
    if state.shutdown.is_cancelled()
        || current.as_ref().and_then(|f| f.role.as_ref()) != state.role.as_ref()
    {
        return Err(ApiFailure(
            StatusCode::CONFLICT,
            "Host role is changing".into(),
        ));
    }
    let mut answer = Answer::new(state.active(), state.role.as_ref());
    if details.full {
        answer.work = host::alert::at_work(&state).await;
    }
    if details.full
        && let Some(role) = &state.role
    {
        answer.request_return = state.returning.request();
        answer.at_ms = Some(role.at_ms);
        answer.base = role.base.clone();
        answer.split_with = role.split_with.clone();
    }
    Ok(Json(answer))
}

#[derive(Deserialize, Default)]
struct StepDown {
    #[serde(default)]
    last: bool,
}

/// The Mac has its own switch for Take over. While it is off, nothing that the server says can
/// stop work here. Once the server is active, both have to finish what was begun.
fn stays_active(state: &Web) -> bool {
    state.config.host == HostKind::Mac
        && !state.config.take_over
        && state.active() == HostKind::Mac
        && state
            .role
            .as_ref()
            .is_none_or(|role| role.phase == Phase::Active)
}

async fn step_down(
    Query(options): Query<StepDown>,
    State(state): State<Web>,
    Extension(connection): Extension<Connection>,
    Json(next): Json<Role>,
) -> Reply<Answer> {
    if stays_active(&state) {
        return Err(ApiFailure(
            StatusCode::CONFLICT,
            "Take over is switched off on the Mac.".into(),
        ));
    }
    if options.last
        && (state.config.host != HostKind::Mac
            || state.split()
            || next.phase != Phase::Active
            || !state.config.home.join(".cockpit/standby/copy.sh").is_file())
    {
        return Err(ApiFailure(
            StatusCode::CONFLICT,
            "Cannot send a final copy".into(),
        ));
    }
    if let Some(role) = &state.role
        && role.switch == next.switch
        && role.parent == next.parent
        && role.earlier == next.earlier
        && !state.retired()
        && matches!(state, Web::Standby(_))
    {
        return again(&state, role, &next, options.last).await;
    }
    if options.last {
        host::begin_handover(&state, &next).map_err(|_| internal())?;
    }
    let shared = state.clone();
    let next = blocking(move || {
        let _lock = host::step_down(&shared, &next)?;
        shared
            .last_copy
            .store(options.last, std::sync::atomic::Ordering::Release);
        connection.acknowledge_after_shutdown();
        shared.retire();
        Ok(next)
    })
    .await??;
    if !state.drain().await {
        return Err(ApiFailure(
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not confirm that all work stopped and was saved".into(),
        ));
    }
    // Another writer could have switched again while we were stopping.
    let current = host::read(state.config.role_file.clone())
        .await
        .map_err(|_| internal())?;
    if current.as_ref().and_then(|file| file.role.as_ref()) != Some(&next) {
        return Err(ApiFailure(
            StatusCode::CONFLICT,
            "Host role changed during shutdown".into(),
        ));
    }
    if options.last {
        host::finish_handover(&state).map_err(|_| internal())?;
    }
    if next.phase == Phase::Returning {
        drained(&state, &next)?;
    }
    Ok(Json(Answer::new(next.active, Some(&next))))
}

fn drained(state: &Web, role: &Role) -> Result<(), ApiFailure> {
    let path = state.config.role_file.as_ref().unwrap();
    let note = serde_json::to_vec(&role.switch).unwrap();
    crate::state::write_durable(&path.with_file_name("drained.json"), &note).map_err(|_| internal())
}

/// The other host did not hear our answer, or we stopped before giving it.
/// This process began on standby with that switch, so no work is left here.
async fn again(state: &Web, role: &Role, next: &Role, last: bool) -> Reply<Answer> {
    let conflict = |text: &str| ApiFailure(StatusCode::CONFLICT, text.into());
    if role.phase != next.phase || role.active != next.active {
        return Err(conflict("The host role has changed"));
    }
    if last && !host::takeover::send_last(&state.config).await {
        return Err(ApiFailure(
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not send the final copy".into(),
        ));
    }
    let current = host::read(state.config.role_file.clone())
        .await
        .map_err(|_| internal())?;
    if current.as_ref().and_then(|file| file.role.as_ref()) != Some(role) {
        return Err(conflict("The host role has changed"));
    }
    if role.phase == Phase::Returning {
        drained(state, role)?;
    }
    Ok(Json(Answer::new(role.active, Some(role))))
}

const POLL: Duration = Duration::from_secs(5);

/// Both the scheduler and the poller can be the first task to run after a
/// sleep. A response to a request sent before sleep cannot open the gate.
pub(crate) struct Monitor {
    mac: bool,
    clock: Mutex<Clock>,
    wake: Notify,
    pub(crate) alert: host::alert::Alert,
}

struct Clock {
    wall: u64,
    instant: Instant,
    generation: u64,
    pending: Option<Instant>,
    seen: u64,
    note: Option<&'static str>,
}

impl Clock {
    fn sample(&mut self, wall: u64, instant: Instant) -> bool {
        let elapsed = instant.duration_since(self.instant).as_millis() as u64;
        let woke = wall.saturating_sub(self.wall) > elapsed + 30_000;
        self.wall = wall;
        self.instant = instant;
        if woke {
            self.generation += 1;
            self.pending = Some(instant);
        }
        woke
    }

    fn waiting(&self, now: Instant) -> bool {
        self.pending
            .is_some_and(|start| now.duration_since(start) < Duration::from_secs(60))
    }
}

impl Monitor {
    pub fn new(config: &Config) -> Self {
        let paired = config.peer.is_some() && config.role_file.is_some();
        let instant = Instant::now();
        Self {
            mac: paired && config.host == HostKind::Mac,
            clock: Mutex::new(Clock {
                wall: now_ms(),
                instant,
                generation: 0,
                pending: paired.then_some(instant),
                seen: 0,
                note: None,
            }),
            wake: Notify::new(),
            alert: host::alert::Alert::load(config),
        }
    }

    #[cfg(test)]
    pub(crate) fn simulate_sleep(&self) {
        lock(&self.clock).wall -= 31_000;
    }

    pub fn status(&self) -> (u64, Option<&'static str>) {
        let clock = lock(&self.clock);
        (clock.seen, clock.note)
    }

    pub fn hold_schedules(&self, wall: u64) -> bool {
        let mut clock = lock(&self.clock);
        let now = Instant::now();
        if self.mac && clock.sample(wall, now) {
            self.wake.notify_one();
        }
        clock.waiting(now)
    }
}

struct Remote<'a> {
    peer: &'a Peer,
    client: Client<HttpsConnector<HttpConnector>, Body>,
}

impl<'a> Remote<'a> {
    fn new(peer: &'a Peer) -> Self {
        Self {
            peer,
            client: Client::builder(TokioExecutor::new()).build(HttpsConnector::new()),
        }
    }

    async fn request(&self, down: Option<&Role>) -> Option<Answer> {
        self.exchange(down, false).await?.ok()
    }

    // An HTTP refusal or bad reply is never evidence that the Mac is down.
    async fn exchange(&self, down: Option<&Role>, last: bool) -> Option<Result<Answer, ()>> {
        // Hyper does not follow redirects. Never forward the key to another origin.
        let mut key = HeaderValue::from_str(&self.peer.send_key.bearer()).ok()?;
        key.set_sensitive(true);
        let (builder, body) = match down {
            None => (
                hyper::Request::get(format!("{}{ROLE}?full=true", self.peer.url)),
                Body::empty(),
            ),
            Some(role) => (
                hyper::Request::post(format!("{}/api/peer/step-down?last={last}", self.peer.url))
                    .header(header::CONTENT_TYPE, "application/json"),
                Body::from(serde_json::to_vec(role).ok()?),
            ),
        };
        let request = builder.header(header::AUTHORIZATION, key).body(body).ok()?;
        let response = self.client.request(request).await.ok()?;
        let status = response.status();
        let bytes = to_bytes(Body::new(response.into_body()), 2 << 20).await;
        if status != StatusCode::OK {
            // Tailscale answers in place of a daemon that is down. Ours names an error.
            let gateway = matches!(status.as_u16(), 502..=504)
                && !bytes.is_ok_and(|b| {
                    serde_json::from_slice::<serde_json::Value>(&b)
                        .is_ok_and(|v| v["error"].is_string())
                });
            return if gateway { None } else { Some(Err(())) };
        }
        Some(
            bytes
                .map_err(|_| ())
                .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|_| ())),
        )
    }

    async fn ask(&self) -> Option<Answer> {
        tokio::time::timeout(POLL, self.request(None))
            .await
            .ok()
            .flatten()
    }
}

/// Only silence at the initial probe permits a manual offline decision.
/// Losing the acknowledgement after step-down is a failed handover.
pub(crate) async fn ask_mac(state: &Web, peer: &Peer, next: &Role) -> Result<bool, ApiFailure> {
    let remote = Remote::new(peer);
    let Some(answer) = tokio::time::timeout(POLL, remote.exchange(None, false))
        .await
        .ok()
        .flatten()
    else {
        return Ok(false);
    };
    let answer = answer.map_err(|_| {
        ApiFailure(
            StatusCode::BAD_GATEWAY,
            "The Mac refused the role check.".into(),
        )
    })?;
    lock(&state.peer.clock).seen = now_ms();
    let stopped = answer.active == HostKind::Server && answer.switch.as_ref() == Some(&next.switch);
    if answer.phase != Phase::Active
        || !(stopped || answer.active == HostKind::Mac && answer.switch == next.parent)
    {
        return Err(ApiFailure(
            StatusCode::BAD_REQUEST,
            "The Mac reports a different role. Check both hosts.".into(),
        ));
    }
    let timeout = crate::SHUTDOWN_LIMIT + host::takeover::COPY_LIMIT + POLL;
    let reply = tokio::time::timeout(timeout, remote.exchange(Some(next), true))
        .await
        .ok()
        .flatten()
        .and_then(Result::ok);
    if !reply.is_some_and(|a| {
        a.switch.as_ref() == Some(&next.switch)
            && a.active == HostKind::Server
            && a.phase == Phase::Active
    }) {
        return Err(ApiFailure(
            StatusCode::BAD_GATEWAY,
            "No complete last copy arrived from the Mac, so the server did not take over. Try again.".into(),
        ));
    }
    Ok(true)
}

impl Answer {
    fn into_role(self) -> Option<Role> {
        let switch = self.switch?;
        if switch.is_empty() || self.earlier.contains(&switch) {
            return None;
        }
        Some(Role {
            switch,
            active: self.active,
            parent: self.parent,
            earlier: self.earlier,
            at_ms: self.at_ms.unwrap_or_else(now_ms),
            base: self.base,
            phase: self.phase,
            split_with: self.split_with,
        })
    }
}

fn reconcile(host: HostKind, local: Option<&Role>, remote: Role) -> Option<Role> {
    let Some(local) = local else {
        // Before the first switch, a missing role file means the Mac.
        return (host == HostKind::Mac
            && remote.active == HostKind::Server
            && remote.phase != Phase::Split)
            .then_some(remote);
    };
    // The standby Mac keeps its predecessor role until its journal is complete.
    if host == HostKind::Mac
        && local.active == HostKind::Server
        && remote.phase == Phase::Returning
        && remote.parent.as_ref() == Some(&local.switch)
    {
        return None;
    }
    // The Mac finished the return, but a power cut here undid our last step.
    if host == HostKind::Server
        && local.phase == Phase::Returning
        && remote.active == HostKind::Mac
        && remote.phase == Phase::Active
        && remote.parent.as_ref() == Some(&local.switch)
    {
        return Some(remote);
    }
    if local.switch == remote.switch {
        // On a live takeover the Mac stopped before the final copy had an
        // id. Pick up its definitive base and time from the active server.
        return (host == HostKind::Mac
            && local.active == HostKind::Server
            && remote.active == HostKind::Server
            && local.phase == Phase::Active
            && remote.phase == Phase::Active
            && remote.base.is_some()
            && local.parent == remote.parent
            && local.earlier == remote.earlier
            && (local.base != remote.base || local.at_ms != remote.at_ms))
            .then_some(remote);
    }
    let newer = remote.earlier.contains(&local.switch);
    let older = local.earlier.contains(&remote.switch);
    if local.phase == Phase::Split
        && newer
        && !older
        && remote.phase == Phase::Active
        && local.split_with.is_some()
        && remote.parent == local.split_with
        && remote.active == host
        && remote
            .parent
            .as_ref()
            .is_some_and(|p| remote.earlier.contains(p))
    {
        // The losing host published the user's choice and knows both branches.
        return Some(remote);
    }
    if local.parent == remote.parent || newer == older {
        if local.phase == Phase::Split && local.split_with.as_ref() == Some(&remote.switch) {
            return None;
        }
        return Some(Role {
            phase: Phase::Split,
            split_with: Some(remote.switch),
            ..local.clone()
        });
    }
    // Never promote a standby just because the peer is reachable again.
    (newer
        && local.phase != Phase::Split
        && remote.phase != Phase::Split
        && host == HostKind::Mac
        && remote.active == HostKind::Server)
        .then_some(remote)
}

pub(crate) async fn watch(state: Web, peer: Peer) {
    let remote = Remote::new(&peer);
    let monitor = &state.peer;
    loop {
        let generation = {
            let mut clock = lock(&monitor.clock);
            if monitor.mac {
                let now = Instant::now();
                clock.sample(now_ms(), now);
                // An answer after silence may carry a switch made offline.
                // Keep due jobs behind that retry, but never block a turn.
                if clock.note.is_some() {
                    clock.pending.get_or_insert(now);
                }
            }
            clock.generation
        };
        let answer = tokio::select! {
            () = state.shutdown.cancelled() => return,
            () = monitor.wake.notified() => continue,
            answer = remote.ask() => answer,
        };
        {
            let mut clock = lock(&monitor.clock);
            if monitor.mac
                && (clock.sample(now_ms(), Instant::now()) || clock.generation != generation)
            {
                continue;
            }
            if answer.is_some() {
                clock.seen = now_ms();
                clock.note = None;
            } else if monitor.mac {
                clock.note = Some("The server did not answer. Retrying in the background.");
            }
        }
        host::alert::observe(&state, answer.as_ref().map(|a| a.work)).await;
        if let Some(answer) = &answer
            && answer.active == HostKind::Server
            && let Some(request) = &answer.request_return
        {
            host::returning::requested(&state, request);
        }
        let answered = answer.is_some();
        if state.config.role_file.is_some()
            && !stays_active(&state)
            && let Some(next) = answer
                .and_then(Answer::into_role)
                .and_then(|role| reconcile(state.config.host, state.role.as_ref(), role))
        {
            if let Err(e) = host::adopt(&state, next).await {
                tracing::error!("Cannot reconcile host roles: {}", e.1);
                state.retire();
            }
            return;
        }
        {
            let mut clock = lock(&monitor.clock);
            // The first tries after waking often fail. Only an answer opens
            // the gate for due jobs early, otherwise the full minute does.
            if generation == clock.generation && answered {
                clock.pending = None;
            }
        }
        tokio::select! {
            () = state.shutdown.cancelled() => return,
            () = monitor.wake.notified() => {},
            () = tokio::time::sleep(POLL) => {}
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct Choice {
    active: HostKind,
    switch: String,
    split_with: String,
}

fn conflict() -> ApiFailure {
    ApiFailure(
        StatusCode::CONFLICT,
        "Both hosts must agree on the split. Try again.".into(),
    )
}

/// Only an authenticated dashboard can make this decision. Record the
/// losing side first. Concurrent opposite choices can leave two standbys,
/// never two winners. A stale page cannot resolve a different split.
pub(crate) async fn resolve(State(state): State<Web>, Json(choice): Json<Choice>) -> Reply<Answer> {
    let local = state
        .role
        .as_ref()
        .filter(|r| {
            r.phase == Phase::Split
                && r.switch == choice.switch
                && r.split_with.as_ref() == Some(&choice.split_with)
        })
        .ok_or_else(conflict)?;
    let remote = Remote::new(state.config.peer.as_ref().ok_or_else(conflict)?);
    let other = remote
        .ask()
        .await
        .and_then(Answer::into_role)
        .filter(|r| {
            r.phase == Phase::Split
                && r.switch == choice.split_with
                && r.split_with.as_ref() == Some(&local.switch)
        })
        .ok_or_else(conflict)?;
    let keep_here = choice.active == state.config.host;
    let (winner, loser) = if keep_here {
        (local, &other)
    } else {
        (&other, local)
    };
    let mut earlier = loser.earlier.clone();
    earlier.push(loser.switch.clone());
    for id in winner.earlier.iter().chain([&winner.switch]) {
        if !earlier.contains(id) {
            earlier.push(id.clone());
        }
    }
    let next = Role {
        active: choice.active,
        switch: Uuid::new_v4().to_string(),
        parent: Some(loser.switch.clone()),
        earlier,
        phase: Phase::Active,
        at_ms: now_ms(),
        base: winner.base.clone(),
        split_with: None,
    };
    if keep_here {
        tokio::time::timeout(crate::SHUTDOWN_LIMIT + POLL, remote.request(Some(&next)))
            .await
            .ok()
            .flatten()
            .filter(|a| {
                a.switch.as_ref() == Some(&next.switch)
                    && a.active == next.active
                    && a.phase == Phase::Active
            })
            .ok_or_else(conflict)?;
    }
    let answer = Answer::new(next.active, Some(&next));
    host::adopt(&state, next).await?;
    Ok(Json(answer))
}

#[cfg(test)]
mod tests;

pub(crate) async fn server_role(peer: &Peer) -> Option<Role> {
    Remote::new(peer).ask().await?.into_role()
}

pub(crate) async fn stop_server(peer: &Peer, role: &Role) -> bool {
    tokio::time::timeout(
        crate::SHUTDOWN_LIMIT + POLL,
        Remote::new(peer).request(Some(role)),
    )
    .await
    .ok()
    .flatten()
    .is_some_and(|a| {
        a.switch.as_ref() == Some(&role.switch) && a.active == role.active && a.phase == role.phase
    })
}
