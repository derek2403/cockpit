//! Serves the compiled UI, with the headers a page next to a shell deserves.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use protocol::HostKind;
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use tower_http::services::ServeDir;

use crate::state::{Shared, lock};

/// `script-src` hashes of `index.html`, for as long as that file is unchanged.
#[derive(Default)]
pub struct ScriptHashes(Mutex<Option<(SystemTime, u64, String)>>);

pub async fn serve(State(state): State<Shared>, mut req: Request) -> Response {
    // Select the asset before ServeDir handles compression, HEAD and validators.
    if state.config.host == HostKind::Server {
        let asset = match req.uri().path() {
            "/manifest.webmanifest" => Some("/icons/server.webmanifest"),
            "/icons/apple-touch-icon.png" => Some("/icons/server-apple-touch-icon.png"),
            "/icons/icon-192.png" => Some("/icons/server-icon-192.png"),
            _ => None,
        };
        if let Some(asset) = asset {
            *req.uri_mut() = axum::http::Uri::from_static(asset);
        }
    }
    let path = req.uri().path();
    let last = path.rsplit('/').next().unwrap_or_default();
    // Anything that does not look like a file is a client-side route.
    if path == "/index.html" || !last.contains('.') {
        if !matches!(*req.method(), Method::GET | Method::HEAD) {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        return index(&state, req.headers()).await;
    }
    let immutable = path.split('/').any(has_content_hash);
    let is_worker = path == "/sw.js";
    let is_pdf_worker = path == "/vendor/pdfjs/pdf.worker.min.mjs";
    let files = ServeDir::new(&state.config.ui_dir)
        .append_index_html_on_directories(false)
        .precompressed_br()
        .precompressed_gzip();
    let mut res = match files.oneshot(req).await {
        Ok(res) => res.map(Body::new),
        Err(never) => match never {},
    };
    let caching =
        if immutable && (res.status().is_success() || res.status() == StatusCode::NOT_MODIFIED) {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(caching));
    if is_pdf_worker {
        // It takes PDF files apart, away from the page. Pictures in them need its wasm.
        res.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'self'; \
                 frame-ancestors 'none'",
            ),
        );
    }
    if is_worker {
        // The service worker has a policy of its own; it only loads the notification icon.
        res.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("default-src 'none'; img-src 'self'; frame-ancestors 'none'"),
        );
    }
    res
}

async fn index(state: &Shared, headers: &HeaderMap) -> Response {
    let path = state.config.ui_dir.join("index.html");
    let shared = state.clone();
    let loaded = tokio::task::spawn_blocking(move || load(&shared.script_hashes, path)).await;
    let Ok(Ok((html, hashes))) = loaded else {
        let text = "The web UI is not built. Run `trunk build --release` and reload.\n";
        return (StatusCode::SERVICE_UNAVAILABLE, text).into_response();
    };
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    // iOS reads its own title and touch icon from the page. Keep inline scripts
    // byte-for-byte identical to the ones that were hashed for the CSP.
    let html = match state.config.host {
        HostKind::Mac => html,
        HostKind::Server => html
            .replacen(
                "<head>",
                r#"<head><meta name="cockpit-host" content="server">"#,
                1,
            )
            .replace(r#"content="cockpit""#, r#"content="cockpit Server""#)
            .replace("<title>cockpit</title>", "<title>cockpit Server</title>")
            .replace(
                "/icons/apple-touch-icon.png",
                "/icons/server-apple-touch-icon.png",
            ),
    };
    let mut res = html.into_response();
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(csp) = HeaderValue::from_str(&csp(&hashes, host)) {
        headers.insert(header::CONTENT_SECURITY_POLICY, csp);
    }
    res
}

fn load(cache: &ScriptHashes, path: PathBuf) -> std::io::Result<(String, String)> {
    let meta = path.metadata()?;
    let stamp = (meta.modified()?, meta.len());
    let html = std::fs::read_to_string(&path)?;
    let mut cached = lock(&cache.0);
    let hashes = match &*cached {
        Some((modified, len, hashes)) if (*modified, *len) == stamp => hashes.clone(),
        _ => {
            let hashes: String = inline_scripts(&html)
                .map(|s| format!(" 'sha256-{}'", BASE64_STANDARD.encode(Sha256::digest(s))))
                .collect();
            *cached = Some((stamp.0, stamp.1, hashes.clone()));
            hashes
        }
    };
    Ok((html, hashes))
}

fn csp(hashes: &str, host: Option<&str>) -> String {
    // Older Safari does not count ws: as 'self'. The page may be open under the Tailscale
    // name, so the name comes from the request.
    let sockets = host
        .filter(|h| {
            h.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-.:[]".contains(&b))
        })
        .map(|h| format!(" ws://{h} wss://{h}"))
        .unwrap_or_default();
    format!(
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'{hashes}; \
         style-src 'self' 'unsafe-inline'; img-src 'self' data:; manifest-src 'self'; connect-src 'self'{sockets}; \
         object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    )
}

/// Bodies of `<script>` elements without `src`.
fn inline_scripts(html: &str) -> impl Iterator<Item = String> {
    // ASCII lowering keeps all offsets.
    let lower = html.to_ascii_lowercase();
    let mut at = 0;
    let mut scripts = Vec::new();
    while let Some(tag) = lower[at..].find("<script").map(|i| at + i) {
        let Some(open) = tag_end(&lower[tag..]).map(|i| tag + i) else {
            break;
        };
        let Some(close) = lower[open..].find("</script").map(|i| open + i) else {
            break;
        };
        let attributes = &lower[tag + "<script".len()..open - 1];
        let has_src = attributes
            .split_ascii_whitespace()
            .any(|a| a.split('=').next() == Some("src"));
        if !has_src && open < close {
            // The browser normalizes line ends before hashing.
            scripts.push(html[open..close].replace("\r\n", "\n"));
        }
        at = close;
    }
    scripts.into_iter()
}

/// Offset after the `>` that closes a tag, minding quoted attributes.
fn tag_end(tag: &str) -> Option<usize> {
    let mut quote = None;
    for (i, b) in tag.bytes().enumerate() {
        match (quote, b) {
            (Some(q), _) if q == b => quote = None,
            (None, b'"' | b'\'') => quote = Some(b),
            (None, b'>') => return Some(i + 1),
            _ => {}
        }
    }
    None
}

/// Whether a path segment carries a build hash, as in `ui-1f0c2a9b8d7e6f50_bg.wasm`.
fn has_content_hash(segment: &str) -> bool {
    segment.split(['-', '_', '.']).any(|part| {
        (12..=64).contains(&part.len())
            && part.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            && part.bytes().any(|b| b.is_ascii_digit())
    })
}

/// Headers for every response, whatever produced it.
pub fn harden(headers: &mut HeaderMap) {
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(HeaderValue::from_static(
            "default-src 'none'; frame-ancestors 'none'",
        ));
}

pub fn is_built(ui_dir: &Path) -> bool {
    ui_dir.join("index.html").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_inline_scripts_only() {
        let html = r#"<script src="/a.js"></script><SCRIPT type="module" data-x="a>b">
import x;</SCRIPT><script></script><script data-src="y">two</script>"#;
        let found: Vec<_> = inline_scripts(html).collect();
        assert_eq!(found, ["\nimport x;", "two"]);
    }

    #[test]
    fn recognizes_hashed_names() {
        for hashed in [
            "ui-1f0c2a9b8d7e6f50.js",
            "ui-1f0c2a9b8d7e6f50_bg.wasm",
            "main-abcdef0123456789.css",
        ] {
            assert!(has_content_hash(hashed), "{hashed}");
        }
        for plain in [
            "xterm.js",
            "addon-fit.js",
            "ui-deadbeef.js",
            "index.html",
            "accessibility-facade.js",
            "manifest.webmanifest",
            "apple-touch-icon.png",
            "icon-192.png",
            "icon-maskable-512.png",
        ] {
            assert!(!has_content_hash(plain), "{plain}");
        }
    }

    #[test]
    fn policy_ignores_strange_hosts() {
        assert!(csp("", Some("mac.ts.net:443")).contains("wss://mac.ts.net:443;"));
        assert!(csp("", Some("x; script-src *")).contains("connect-src 'self';"));
    }
}
