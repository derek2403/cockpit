//! What stands between Tailscale and one dev site.
//!
//! - It lets in only devices that came with a link from cockpit, as any device in the tailnet
//!   can reach the port. The link sets a cookie, which the site never sees.
//! - The site believes it is at `localhost`: dev servers refuse other values of `Host` and
//!   `Origin`, against pages elsewhere that want to reach them. Those are refused here instead.
//! - It connects to one port on loopback and nothing else.

use std::{
    array, convert::Infallible, future, io, net::SocketAddr, sync::Arc, task::Poll, time::Duration,
};

use axum::body::Body;
use futures_util::{StreamExt, stream};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode, Uri,
    body::Incoming,
    header::{self, HeaderName, HeaderValue},
    server::conn::http1,
    service::service_fn,
    upgrade::OnUpgrade,
};
use hyper_util::{
    client::legacy::{
        Client,
        connect::{HttpConnector, dns::Name},
    },
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use subtle::ConstantTimeEq;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::sleep,
};
use tokio_util::sync::CancellationToken;

use super::{Admission, Share, find::loopback};
use crate::state::{Shared, lock, now_ms};

/// Followed by the key of a link.
pub const LINK_PATH: &str = "/.cockpit-preview/";
/// Followed by the port, as browsers share cookies between the ports of a host. The prefix
/// makes them take the cookie only over HTTPS and only for this very host.
const COOKIE: &str = "__Host-cockpit-preview-";
const HEADER_TIMEOUT: Duration = Duration::from_secs(20);
/// Node closes idle connections after 5 s.
const IDLE: Duration = Duration::from_secs(3);
const MAX_CONNECTIONS: usize = 256;
const MAX_HEAD: usize = 64 << 10;
const ACCEPT_PAUSE: Duration = Duration::from_millis(500);

type Site = Client<HttpConnector<Loopback>, Body>;

/// Resolves every name to this Mac.
#[derive(Clone)]
struct Loopback;

impl tower::Service<Name> for Loopback {
    type Response = array::IntoIter<SocketAddr, 2>;
    type Error = io::Error;
    type Future = future::Ready<io::Result<Self::Response>>;

    fn poll_ready(&mut self, _: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: Name) -> Self::Future {
        // The connector puts in the port of the address.
        future::ready(Ok(loopback(0).into_iter()))
    }
}

/// Until the share is closed, together with all of its connections.
pub async fn serve(state: Shared, share: Arc<Share>, listener: TcpListener) {
    let site: Site = Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .pool_idle_timeout(IDLE)
        .build(HttpConnector::new_with_resolver(Loopback));
    let room = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok(place) = Arc::clone(&room).acquire_owned().await else {
            return;
        };
        let accepted = tokio::select! {
            () = share.closed.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        let Ok((stream, _)) = accepted else {
            sleep(ACCEPT_PAUSE).await;
            continue;
        };
        let (share, site) = (Arc::clone(&share), site.clone());
        let tasks = state.tasks.clone();
        state.tasks.spawn(async move {
            let closed = share.closed.clone();
            tokio::select! {
                () = closed.cancelled() => {}
                () = connection(share, site, tasks, stream) => {}
            }
            drop(place);
        });
    }
}

async fn connection(
    share: Arc<Share>,
    site: Site,
    tasks: tokio_util::task::TaskTracker,
    stream: TcpStream,
) {
    let service = service_fn(|req| {
        let (share, site, tasks) = (Arc::clone(&share), site.clone(), tasks.clone());
        async move { Ok::<_, Infallible>(answer(share, site, tasks, req).await) }
    });
    let _ = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .max_buf_size(MAX_HEAD)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await;
}

async fn answer(
    share: Arc<Share>,
    site: Site,
    tasks: tokio_util::task::TaskTracker,
    req: Request<Incoming>,
) -> Response<Body> {
    // A page elsewhere that points its own name at this Mac has that name here.
    let host = req.headers().get(header::HOST).map(HeaderValue::as_bytes);
    if !host.is_some_and(|host| host.eq_ignore_ascii_case(share.authority.as_bytes()))
        || req.headers().get_all(header::HOST).iter().count() != 1
        || req.method() == Method::CONNECT
    {
        return page(
            StatusCode::MISDIRECTED_REQUEST,
            "This is not the address of a preview.",
        );
    }
    if share.is_over() {
        share.overdue.notify_one();
        return page(
            StatusCode::FORBIDDEN,
            "The time of this preview is over. Share it again in cockpit.",
        );
    }
    let admission = admission(&share, req.headers());
    if let Some(key) = req.uri().path().strip_prefix(LINK_PATH) {
        let is_early = req.headers().contains_key("sec-purpose");
        let may_enter = req.method() == Method::GET && !is_early;
        // The same link opens once more where it was used.
        if may_enter && let Some(admission) = share.use_link(key).or(admission) {
            return admit(&share, &admission);
        }
    } else if let Some(admission) = admission {
        if is_foreign(&share, req.headers()) {
            return page(StatusCode::FORBIDDEN, "Another site asked for this.");
        }
        return forward(&share, &admission, site, tasks, req).await;
    }
    page(
        StatusCode::FORBIDDEN,
        "This preview opens only with a new link from cockpit. Open Previews there and tap \
         Open on this device.",
    )
}

fn cookie_name(share: &Share) -> String {
    format!("{COOKIE}{}", share.entry.https_port)
}

fn cookies(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';').map(str::trim))
}

fn admission(share: &Share, headers: &HeaderMap) -> Option<Arc<Admission>> {
    let name = cookie_name(share);
    let admitted = lock(&share.admitted);
    cookies(headers)
        .filter_map(|cookie| cookie.split_once('='))
        .filter(|(key, _)| *key == name)
        .find_map(|(_, value)| {
            let is_it = |a: &&Arc<Admission>| value.as_bytes().ct_eq(a.secret.as_bytes()).into();
            admitted.iter().find(is_it).cloned()
        })
}

fn admit(share: &Share, admission: &Admission) -> Response<Body> {
    // `Lax`, since the link can be on a page that is hosted elsewhere.
    let cookie = format!(
        "{}={}; Path=/; Max-Age={}; HttpOnly; Secure; SameSite=Lax",
        cookie_name(share),
        admission.secret,
        share.entry.until_ms.saturating_sub(now_ms()) / 1000,
    );
    let mut res = page(StatusCode::SEE_OTHER, "");
    let headers = res.headers_mut();
    headers.insert(header::LOCATION, HeaderValue::from_static("/"));
    if let Ok(cookie) = HeaderValue::from_str(&cookie) {
        headers.insert(header::SET_COOKIE, cookie);
    }
    res
}

/// Requests that pages of other sites make, previews on other ports included: the site could
/// not tell them from its own any more. Following a link is fine.
fn is_foreign(share: &Share, headers: &HeaderMap) -> bool {
    let is = |name: HeaderName, value: &str| headers.get(name).is_some_and(|v| v == value);
    if headers.contains_key(header::ORIGIN) {
        return !is(header::ORIGIN, &format!("https://{}", share.authority));
    }
    let fetch_site = HeaderName::from_static("sec-fetch-site");
    let by_other = is(fetch_site.clone(), "same-site") || is(fetch_site, "cross-site");
    by_other && !is(HeaderName::from_static("sec-fetch-mode"), "navigate")
}

async fn forward(
    share: &Arc<Share>,
    admission: &Admission,
    site: Site,
    tasks: tokio_util::task::TaskTracker,
    mut req: Request<Incoming>,
) -> Response<Body> {
    let port = share.entry.port;
    let wants_upgrade = req.headers().contains_key(header::UPGRADE);
    let client = wants_upgrade.then(|| hyper::upgrade::on(&mut req));
    let (mut parts, body) = req.into_parts();
    let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
    let Ok(uri) = format!("http://localhost:{port}{path}").parse::<Uri>() else {
        return page(StatusCode::BAD_REQUEST, "That address cannot be passed on.");
    };
    parts.uri = uri;
    parts.version = hyper::Version::HTTP_11;
    // Extensions belong to the connection the request came in on.
    parts.extensions = hyper::http::Extensions::new();
    to_site(share, &mut parts.headers);

    let mut res = match site
        .request(Request::from_parts(parts, Body::new(body)))
        .await
    {
        Ok(res) => res,
        Err(e) => {
            tracing::debug!("a preview got no answer: {e}");
            return page(
                StatusCode::BAD_GATEWAY,
                &crate::config::host_text(
                    share.host_kind,
                    format!(
                        "Nothing answers at localhost:{port} on the Mac. Is the dev server running?"
                    ),
                ),
            );
        }
    };
    if res.status() == StatusCode::SWITCHING_PROTOCOLS {
        let Some(client) = client else {
            return page(
                StatusCode::BAD_GATEWAY,
                "The dev server gave an odd answer.",
            );
        };
        let server = hyper::upgrade::on(&mut res);
        let closed = admission.closed.clone();
        tasks.spawn(async move {
            tokio::select! {
                () = closed.cancelled() => {}
                () = join(client, server) => {}
            }
        });
    }
    from_site(share, res.status(), res.headers_mut());
    let closed = admission.closed.clone();
    res.map(|body| until(closed, Body::new(body)))
}

/// A stream can go on for as long as the page is open. It breaks off, so that nobody takes what
/// has arrived for the whole.
fn until(closed: CancellationToken, body: Body) -> Body {
    let is_closed = closed.clone();
    let end = stream::once(async move {
        let reason = io::Error::from(io::ErrorKind::ConnectionAborted);
        is_closed
            .is_cancelled()
            .then(|| Err(axum::Error::new(reason)))
    });
    let content = body
        .into_data_stream()
        .take_until(closed.cancelled_owned())
        .chain(end.filter_map(future::ready));
    Body::from_stream(content)
}

/// Passes a WebSocket on, both ways.
async fn join(client: OnUpgrade, server: OnUpgrade) {
    if let Ok((client, server)) = tokio::try_join!(client, server) {
        let (mut client, mut server) = (TokioIo::new(client), TokioIo::new(server));
        let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
    }
}

fn to_site(share: &Share, headers: &mut HeaderMap) {
    let origin = format!("https://{}", share.authority);
    let local = format!("http://localhost:{}", share.entry.port);
    drop_hop_by_hop(headers, true);
    let of_tailscale: Vec<HeaderName> = headers
        .keys()
        .filter(|name| {
            let name = name.as_str();
            name.starts_with("x-forwarded-")
                || name.starts_with("tailscale-")
                || name == "forwarded"
        })
        .cloned()
        .collect();
    for name in of_tailscale {
        headers.remove(name);
    }
    let kept: Vec<&str> = cookies(headers)
        .filter(|cookie| !cookie.starts_with(COOKIE) && !cookie.is_empty())
        .collect();
    let kept = kept.join("; ");
    headers.remove(header::COOKIE);
    if !kept.is_empty() {
        set(headers, header::COOKIE, &kept);
    }
    set(headers, header::HOST, &local["http://".len()..]);
    if headers.contains_key(header::ORIGIN) {
        set(headers, header::ORIGIN, &local);
    }
    let referer = headers.get(header::REFERER).and_then(|v| v.to_str().ok());
    if let Some(rest) = referer.and_then(|v| after_origin(v, &origin)) {
        let referer = format!("{local}{rest}");
        set(headers, header::REFERER, &referer);
    }
}

fn from_site(share: &Share, status: StatusCode, headers: &mut HeaderMap) {
    drop_hop_by_hop(headers, status == StatusCode::SWITCHING_PROTOCOLS);
    let location = headers.get(header::LOCATION).and_then(|v| v.to_str().ok());
    if let Some(location) = location.and_then(|location| public(share, location)) {
        set(headers, header::LOCATION, &location);
    }
    let cookies: Vec<HeaderValue> = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter(|cookie| !cookie.as_bytes().starts_with(COOKIE.as_bytes()))
        .map(without_local_domain)
        .collect();
    headers.remove(header::SET_COOKIE);
    for cookie in cookies {
        headers.append(header::SET_COOKIE, cookie);
    }
}

fn set(headers: &mut HeaderMap, name: HeaderName, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        headers.insert(name, value);
    }
}

/// What concerns only one connection. An upgrade is asked for and confirmed anew.
fn drop_hop_by_hop(headers: &mut HeaderMap, may_upgrade: bool) {
    let upgrade = headers.remove(header::UPGRADE).filter(|_| may_upgrade);
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
    ] {
        headers.remove(name);
    }
    if let Some(upgrade) = upgrade {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, upgrade);
    }
}

/// What follows the origin in an address, if it is of that origin.
fn after_origin<'a>(address: &'a str, origin: &str) -> Option<&'a str> {
    let rest = address.strip_prefix(origin)?;
    (rest.is_empty() || rest.starts_with(['/', '?', '#'])).then_some(rest)
}

/// The address of the preview for an absolute one on localhost.
fn public(share: &Share, address: &str) -> Option<String> {
    ["localhost", "127.0.0.1", "[::1]"].iter().find_map(|host| {
        ["http://", "https://", "//"].iter().find_map(|scheme| {
            let origin = format!("{scheme}{host}:{}", share.entry.port);
            let rest = after_origin(address, &origin)?;
            Some(format!("https://{}{rest}", share.authority))
        })
    })
}

/// Browsers refuse cookies for a domain other than the one they are at.
fn without_local_domain(cookie: &HeaderValue) -> HeaderValue {
    let changed = cookie.to_str().ok().and_then(|text| {
        let is_local = |part: &str| {
            let part = part.trim().to_ascii_lowercase();
            part.strip_prefix("domain=")
                .is_some_and(|domain| domain.trim_start_matches('.') == "localhost")
        };
        let kept: Vec<_> = text.split(';').filter(|part| !is_local(part)).collect();
        HeaderValue::from_str(&kept.join(";")).ok()
    });
    changed.unwrap_or_else(|| cookie.clone())
}

fn page(status: StatusCode, text: &str) -> Response<Body> {
    let html = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width\"><title>Preview</title>\
         <style>:root{{color-scheme:light dark;font:1rem/1.5 system-ui}}\
         body{{display:grid;min-height:80vh;margin:24px;place-content:center;text-align:center}}\
         p{{max-width:26rem;margin:0}}</style><p>{text}</p></html>"
    );
    let mut res = Response::new(Body::from(html));
    *res.status_mut() = status;
    for (name, value) in [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
        ),
    ] {
        res.headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    res
}
