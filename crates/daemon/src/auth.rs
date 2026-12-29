//! Bearer-token gate for `/api/*` and `/ws/*`, and the WebSocket origin check. The token is the
//! main one or that of a device, see `devices.rs`. Files with a
//! ticket (`/files/*`) are the only other way to the user's data, see `files/serve.rs`.

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use protocol::WS_BEARER_PREFIX;
use uuid::Uuid;

use crate::{
    routes::ApiFailure,
    server::Connection,
    state::{Web, WebState},
};

/// Who asks. An extension of every request that was let in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// The token in the configuration, which the hook, the installer and the updater use.
    Main,
    Device(Uuid),
}

impl Access {
    pub fn device(self) -> Option<Uuid> {
        match self {
            Self::Main => None,
            Self::Device(id) => Some(id),
        }
    }
}

pub async fn require_token(State(state): State<Web>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let is_ws = under(path, "/ws");
    if !is_ws && (!under(path, "/api") || path == "/api/health") {
        return next.run(req).await;
    }

    let headers = req.headers();
    if is_ws && !origin_allowed(headers, &state.config.allowed_origins) {
        return ApiFailure(StatusCode::FORBIDDEN, "origin not allowed".into()).into_response();
    }
    let connection = req.extensions().get::<Connection>();
    let of_protocol = is_ws.then(|| protocol_token(headers)).flatten();
    let access = [header_token(headers), of_protocol]
        .into_iter()
        .flatten()
        .find_map(|token| access(&state, token, connection));
    if let Some(access) = access {
        if let Some(connection) = connection {
            connection.authenticated(&state.guests);
        }
        if access != Access::Main && state.devices.is_due() {
            let shared = state.clone();
            state.tasks.spawn_blocking(move || {
                if let Err(e) = shared.devices.persist() {
                    tracing::warn!("cannot save devices.json: {e}");
                }
            });
        }
        req.extensions_mut().insert(access);
        return next.run(req).await;
    }
    let mut res =
        ApiFailure(StatusCode::UNAUTHORIZED, "missing or wrong token".into()).into_response();
    res.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    res
}

fn access(state: &WebState, token: &str, connection: Option<&Connection>) -> Option<Access> {
    if state.config.token.matches(token) {
        return Some(Access::Main);
    }
    if state.config.is_peer_key(token) {
        return None;
    }
    state.devices.enter(token, connection).map(Access::Device)
}

fn under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub(crate) fn header_token(headers: &HeaderMap) -> Option<&str> {
    let (scheme, token) = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

fn protocol_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .find_map(|p| p.trim().strip_prefix(WS_BEARER_PREFIX))
}

/// Browsers always send `Origin` on a WebSocket; other clients may leave it out. Behind
/// `tailscale serve` the scheme differs from ours, so only the authority is compared.
fn origin_allowed(headers: &HeaderMap, allowed: &[String]) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    if allowed.iter().any(|a| a.eq_ignore_ascii_case(origin)) {
        return true;
    }
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    let authority = origin.split_once("://").map(|(_, authority)| authority);
    matches!((authority, host), (Some(a), Some(h)) if a.eq_ignore_ascii_case(h))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(k, v)| (k.clone(), HeaderValue::from_str(v).unwrap()))
            .collect()
    }

    #[test]
    fn websocket_origins() {
        let allowed = ["https://cockpit.example".to_owned()];
        let check = |origin: &str| {
            let h = headers(&[(header::ORIGIN, origin), (header::HOST, "mac.tail.ts.net")]);
            origin_allowed(&h, &allowed)
        };
        assert!(check("https://mac.tail.ts.net"));
        assert!(check("https://cockpit.example"));
        assert!(!check("https://evil.example"));
        assert!(!check("https://mac.tail.ts.net.evil.example"));
        assert!(!check("null"));
        assert!(origin_allowed(&HeaderMap::new(), &[]));
    }

    #[test]
    fn token_sources() {
        let h = headers(&[(header::SEC_WEBSOCKET_PROTOCOL, "cockpit.v1, bearer.abc")]);
        assert_eq!(protocol_token(&h), Some("abc"));
        assert_eq!(
            header_token(&headers(&[(header::AUTHORIZATION, "Bearer abc")])),
            Some("abc")
        );
        assert_eq!(
            header_token(&headers(&[(header::AUTHORIZATION, "Basic abc")])),
            None
        );
        assert!(under("/api", "/api") && under("/ws/chat", "/ws") && !under("/apis", "/api"));
    }
}
