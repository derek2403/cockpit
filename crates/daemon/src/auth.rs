//! Bearer-token gate for `/api/*` and `/ws/*`, and the WebSocket origin check. Files with a
//! ticket (`/files/*`) are the only other way to the user's data, see `files/serve.rs`.

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use protocol::WS_BEARER_PREFIX;

use crate::{routes::ApiFailure, server::ConnectionId, state::Shared};

pub async fn require_token(State(state): State<Shared>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let is_ws = under(path, "/ws");
    if !is_ws && (!under(path, "/api") || path == "/api/health") {
        return next.run(req).await;
    }

    let headers = req.headers();
    if is_ws && !origin_allowed(headers, &state.config.allowed_origins) {
        return ApiFailure(StatusCode::FORBIDDEN, "origin not allowed".into()).into_response();
    }
    let token = &state.config.token;
    let authorized = header_token(headers).is_some_and(|t| token.matches(t))
        || (is_ws && protocol_token(headers).is_some_and(|t| token.matches(t)));
    if authorized {
        if let Some(connection) = req.extensions().get::<ConnectionId>() {
            connection.authenticated(&state.guests);
        }
        return next.run(req).await;
    }
    let mut res =
        ApiFailure(StatusCode::UNAUTHORIZED, "missing or wrong token".into()).into_response();
    res.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    res
}

fn under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn header_token(headers: &HeaderMap) -> Option<&str> {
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
