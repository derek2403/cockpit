//! A peer can ask for the switch history and relinquish this host's work.
//! Hearing from it (or failing to) never changes the local role.
use std::{sync::atomic::Ordering, time::Duration};

use axum::{
    Extension, Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hyper_tls::HttpsConnector;
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use protocol::HostKind;
use serde::{Deserialize, Serialize};

use crate::{
    auth,
    config::Peer,
    host::{self, Phase, Role},
    routes::{ApiFailure, Reply, blocking, internal},
    server::Connection,
    state::{Web, now_ms},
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
struct Answer {
    active: HostKind,
    switch: Option<String>,
    parent: Option<String>,
    earlier: Vec<String>,
    phase: Phase,
}

impl Answer {
    fn new(active: HostKind, role: Option<&Role>) -> Self {
        Self {
            active,
            switch: role.map(|r| r.switch.clone()),
            parent: role.and_then(|r| r.parent.clone()),
            earlier: role.map(|r| r.earlier.clone()).unwrap_or_default(),
            phase: role.map_or(Phase::Active, |r| r.phase),
        }
    }
}

async fn role(State(state): State<Web>) -> Reply<Answer> {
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
    Ok(Json(Answer::new(state.active(), state.role.as_ref())))
}

async fn step_down(
    State(state): State<Web>,
    Extension(connection): Extension<Connection>,
    Json(next): Json<Role>,
) -> Reply<Answer> {
    let shared = state.clone();
    let next = blocking(move || {
        let _lock = host::step_down(&shared, &next)?;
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
    Ok(Json(Answer::new(next.active, Some(&next))))
}

pub(crate) async fn watch(state: Web, peer: Peer) {
    let client = Client::builder(TokioExecutor::new()).build(HttpsConnector::new());
    let mut key = HeaderValue::from_str(&peer.send_key.bearer()).expect("validated bearer key");
    key.set_sensitive(true);
    loop {
        let ask = async {
            // Hyper does not follow redirects. Never forward our key to another origin.
            let request = hyper::Request::get(format!("{}{ROLE}", peer.url))
                .header(header::AUTHORIZATION, key.clone())
                .body(Body::empty())
                .ok()?;
            let response = client.request(request).await.ok()?;
            if response.status() != StatusCode::OK {
                return None;
            }
            let bytes = to_bytes(Body::new(response.into_body()), 2 << 20)
                .await
                .ok()?;
            serde_json::from_slice::<Answer>(&bytes).ok()
        };
        tokio::select! {
            () = state.shutdown.cancelled() => return,
            result = tokio::time::timeout(Duration::from_secs(5), ask) => {
                if let Ok(Some(_)) = result {
                    state.peer_last_seen_ms.store(now_ms(), Ordering::Relaxed);
                }
            }
        }
        tokio::select! {
            () = state.shutdown.cancelled() => return,
            () = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
}
