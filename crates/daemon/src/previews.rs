//! Dev sites of this Mac on other devices. Each one that is shared gets an HTTPS port of its
//! own through `tailscale serve`, so its pages have another origin than cockpit and cannot
//! read the token. In between stands a small proxy, see [`proxy`].

mod find;
mod proxy;
mod tailscale;

use std::{
    collections::VecDeque,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use axum::{
    Extension, Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use protocol::{PreviewShare, PreviewSite, Previews, SharePreview};
use serde::{Deserialize, Serialize};
use tokio::{
    net::TcpListener,
    sync::{Mutex as AsyncMutex, Notify},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    auth::Access,
    config::Config,
    routes::{ApiFailure, Reply, bad_request},
    state::{Shared, lock, now_ms, read_private, write_private},
};
use tailscale::Tailscale;

/// The HTTPS ports that previews can have.
const PORTS: std::ops::Range<u16> = 8443..8451;
const TIME_LIMIT: Duration = Duration::from_secs(12 * 60 * 60);
/// How many unused links a preview may have. The oldest go first.
const MAX_LINKS: usize = 16;

/// One entry in Tailscale's configuration that was made here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    https_port: u16,
    /// Where the proxy listens. Tells the entry from one that somebody else has made since.
    proxy_port: u16,
    /// Of the dev site.
    port: u16,
    until_ms: u64,
}

/// `previews.json` in the state directory. It has an entry before Tailscale does, so that none
/// is forgotten in a crash.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Saved {
    entries: Vec<Entry>,
}

/// A dev site that is shared now.
struct Share {
    host_kind: protocol::HostKind,
    entry: Entry,
    /// As in the address: host and port.
    authority: String,
    links: Mutex<VecDeque<(String, Access)>>,
    admitted: Mutex<Vec<Arc<Admission>>>,
    /// Somebody came after the time was over: timers stand still while the Mac sleeps.
    overdue: Notify,
    closed: CancellationToken,
}

/// A browser that came with a link.
struct Admission {
    /// What its cookie holds.
    secret: String,
    /// Who got the link.
    access: Access,
    /// Ends with the share, or before when the device is signed out.
    closed: CancellationToken,
}

impl Share {
    fn is_over(&self) -> bool {
        now_ms() >= self.entry.until_ms
    }

    fn new_link(&self, access: Access) -> String {
        let key = Uuid::new_v4().simple().to_string();
        let link = format!("https://{}{}{key}", self.authority, proxy::LINK_PATH);
        let mut links = lock(&self.links);
        links.push_back((key, access));
        if links.len() > MAX_LINKS {
            links.pop_front();
        }
        link
    }

    /// Each link admits one device.
    fn use_link(&self, key: &str) -> Option<Arc<Admission>> {
        // Held to the end, so that a sign-out finds either the link or the admission.
        let mut links = lock(&self.links);
        let at = links.iter().position(|(link, _)| link == key)?;
        let access = links.remove(at)?.1;
        let admission = Arc::new(Admission {
            secret: Uuid::new_v4().simple().to_string() + &Uuid::new_v4().simple().to_string(),
            access,
            closed: self.closed.child_token(),
        });
        lock(&self.admitted).push(Arc::clone(&admission));
        Some(admission)
    }

    fn sign_out(&self, gone: &[Uuid]) {
        let is_gone = |access: Access| access.device().is_some_and(|id| gone.contains(&id));
        lock(&self.links).retain(|(_, access)| !is_gone(*access));
        lock(&self.admitted).retain(|admission| {
            let stays = !is_gone(admission.access);
            if !stays {
                admission.closed.cancel();
            }
            stays
        });
    }
}

pub struct PreviewStore {
    path: PathBuf,
    tailscale: Tailscale,
    shares: Mutex<Vec<Arc<Share>>>,
    /// Held while Tailscale's configuration changes.
    saved: AsyncMutex<Saved>,
    /// The daemon's own ports, which are never shared.
    own_ports: OnceLock<Vec<u16>>,
}

impl PreviewStore {
    pub fn load(config: &Config) -> Self {
        let path = config.state_dir.join("previews.json");
        Self {
            saved: AsyncMutex::new(read_private(&path)),
            path,
            tailscale: Tailscale::new(config),
            shares: Mutex::default(),
            own_ports: OnceLock::new(),
        }
    }

    fn is_own(&self, port: u16) -> bool {
        let own = self.own_ports.get().is_some_and(|own| own.contains(&port));
        own || lock(&self.shares)
            .iter()
            .any(|share| share.entry.proxy_port == port)
    }

    fn share_of(&self, port: u16) -> Option<Arc<Share>> {
        let shares = lock(&self.shares);
        shares.iter().find(|s| s.entry.port == port).cloned()
    }

    /// Ends what these devices have open, and leaves the previews to the others.
    pub fn sign_out(&self, gone: &[Uuid]) {
        for share in lock(&self.shares).iter() {
            share.sign_out(gone);
        }
    }

    fn persist(&self, saved: &Saved) -> std::io::Result<()> {
        write_private(&self.path, &serde_json::to_vec(saved)?)
    }

    /// Closes the preview of a port at once, and then takes away its entry.
    async fn stop(&self, port: u16) {
        lock(&self.shares).retain(|share| {
            let stays = share.entry.port != port;
            if !stays {
                share.closed.cancel();
                tracing::info!("the preview of port {port} has ended");
            }
            stays
        });
        self.clean_up(&mut *self.saved.lock().await).await;
    }

    /// Removes the entries that no preview needs any more. Those that somebody else has made
    /// at the same port since are left alone. What fails is tried again later.
    async fn clean_up(&self, saved: &mut Saved) {
        let is_needed = |entry: &Entry| lock(&self.shares).iter().any(|s| s.entry == *entry);
        if saved.entries.iter().all(is_needed) {
            return;
        }
        let serving = match self.tailscale.serving().await {
            Ok(serving) => serving,
            Err(e) => return tracing::warn!("cannot remove the entry of a preview: {e}"),
        };
        let mut left = Vec::new();
        for entry in std::mem::take(&mut saved.entries) {
            if is_needed(&entry) {
                left.push(entry);
            } else if serving.has(entry.https_port, entry.proxy_port)
                && let Err(e) = self.tailscale.remove(entry.https_port).await
            {
                tracing::warn!("cannot remove the entry of a preview: {e}");
                left.push(entry);
            }
        }
        saved.entries = left;
        if let Err(e) = self.persist(saved) {
            tracing::error!("cannot save previews.json: {e}");
        }
    }
}

/// Removes what a daemon that crashed has left behind, and at the end what this one has made.
pub fn begin(state: &Shared, addresses: &[SocketAddr]) {
    let bound = addresses.iter().chain(&state.config.bind);
    let _ = state
        .previews
        .own_ports
        .set(bound.map(SocketAddr::port).collect());
    let state = Arc::clone(state);
    state.clone().tasks.spawn(async move {
        let previews = &state.previews;
        previews.clean_up(&mut *previews.saved.lock().await).await;
        state.shutdown.cancelled().await;
        let mut saved = previews.saved.lock().await;
        lock(&previews.shares).clear();
        previews.clean_up(&mut saved).await;
    });
}

pub async fn list(
    State(state): State<Shared>,
    Extension(access): Extension<Access>,
) -> Json<Previews> {
    let previews = &state.previews;
    // Left from when Tailscale did not answer.
    if let Ok(mut saved) = previews.saved.try_lock() {
        previews.clean_up(&mut saved).await;
    }
    let (host, servers) = tokio::join!(previews.tailscale.host(), find::servers(&state.config));
    let mut sites: Vec<PreviewSite> = servers
        .into_iter()
        .filter(|site| !previews.is_own(site.port))
        .collect();
    for share in lock(&previews.shares).iter() {
        let port = share.entry.port;
        let at = sites
            .iter()
            .position(|s| s.port == port)
            .unwrap_or_else(|| {
                sites.push(PreviewSite {
                    port,
                    program: None,
                    folder: None,
                    share: None,
                });
                sites.len() - 1
            });
        sites[at].share = Some(PreviewShare {
            link: share.new_link(access),
            until_ms: share.entry.until_ms,
        });
    }
    sites.sort_by_key(|site| (site.share.is_none(), site.port));
    Json(Previews {
        sites,
        problem: host.err(),
    })
}

pub async fn share(
    State(state): State<Shared>,
    access: Extension<Access>,
    body: Result<Json<SharePreview>, JsonRejection>,
) -> Reply<Previews> {
    let Json(wanted) = body.map_err(|e| ApiFailure(e.status(), e.body_text()))?;
    let shared = state.clone();
    // Goes on if the client leaves, as half of it would leave a mess.
    state
        .tasks
        .spawn(async move { start(&shared, wanted.port).await })
        .await
        .map_err(|_| unavailable("the site could not be shared"))??;
    Ok(list(State(state), access).await)
}

pub async fn stop(
    State(state): State<Shared>,
    access: Extension<Access>,
    Path(port): Path<u16>,
) -> Json<Previews> {
    let shared = state.clone();
    let stopping = async move { shared.previews.stop(port).await };
    let _ = state.tasks.spawn(stopping).await;
    list(State(state), access).await
}

fn unavailable(message: &str) -> ApiFailure {
    ApiFailure(StatusCode::SERVICE_UNAVAILABLE, message.to_owned())
}

async fn start(state: &Shared, port: u16) -> Result<(), ApiFailure> {
    let previews = &state.previews;
    if port == 0 {
        return Err(bad_request("That is not a port"));
    }
    if previews.is_own(port) {
        return Err(bad_request(
            "That port is cockpit's own, which is never shared",
        ));
    }
    if !find::answers(port).await {
        return Err(bad_request(&format!(
            "No web server answers at http://localhost:{port}"
        )));
    }
    let mut saved = previews.saved.lock().await;
    if previews.share_of(port).is_some() {
        return Ok(());
    }
    let failed = |e: String| unavailable(&e);
    let host = previews.tailscale.host().await.map_err(failed)?;
    let mut taken = previews
        .tailscale
        .serving()
        .await
        .map_err(failed)?
        .ports()
        .collect::<Vec<_>>();
    taken.extend(find::listening().await.into_keys());
    let https_port = choose(port, &taken).ok_or_else(|| {
        unavailable("All ports for previews are in use. Stop sharing another site")
    })?;

    let internal = |e: std::io::Error| {
        tracing::error!("cannot share port {port}: {e}");
        unavailable("the site could not be shared")
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(internal)?;
    let entry = Entry {
        https_port,
        proxy_port: listener.local_addr().map_err(internal)?.port(),
        port,
        until_ms: now_ms() + TIME_LIMIT.as_millis() as u64,
    };
    saved.entries.push(entry.clone());
    if let Err(e) = previews.persist(&saved) {
        saved.entries.pop();
        return Err(internal(e));
    }
    let share = Arc::new(Share {
        host_kind: state.config.host,
        authority: format!("{host}:{https_port}"),
        links: Mutex::default(),
        admitted: Mutex::default(),
        overdue: Notify::new(),
        closed: state.shutdown.child_token(),
        entry,
    });
    let added = previews
        .tailscale
        .add(https_port, share.entry.proxy_port)
        .await;
    if let Err(e) = added {
        previews.clean_up(&mut saved).await;
        return Err(unavailable(&e));
    }
    tracing::info!("sharing port {port} at port {https_port}");
    lock(&previews.shares).push(Arc::clone(&share));
    state
        .tasks
        .spawn(proxy::serve(state.clone(), Arc::clone(&share), listener));
    let state = state.clone();
    state.clone().tasks.spawn(async move {
        tokio::select! {
            () = share.closed.cancelled() => return,
            () = share.overdue.notified() => {}
            () = tokio::time::sleep(TIME_LIMIT) => {}
        }
        state.previews.stop(port).await;
    });
    Ok(())
}

/// The same site gets the same port if it can: what a browser keeps for a site, such as
/// storage and service workers, belongs to the port.
fn choose(port: u16, taken: &[u16]) -> Option<u16> {
    let count = PORTS.end - PORTS.start;
    (0..count)
        .map(|n| PORTS.start + (port % count + n) % count)
        .find(|port| !taken.contains(port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_are_chosen() {
        let usual = choose(3000, &[443]).unwrap();
        assert!(PORTS.contains(&usual));
        let next = choose(3000, &[443, usual]).unwrap();
        assert!(PORTS.contains(&next) && next != usual);
        assert_eq!(choose(3000, &PORTS.collect::<Vec<_>>()), None);
    }

    fn test_share() -> Share {
        Share {
            host_kind: protocol::HostKind::Mac,
            entry: Entry {
                https_port: 8443,
                proxy_port: 1,
                port: 3000,
                until_ms: 0,
            },
            authority: "mac.example:8443".into(),
            links: Mutex::default(),
            admitted: Mutex::default(),
            overdue: Notify::new(),
            closed: CancellationToken::new(),
        }
    }

    fn key(link: String) -> String {
        link.rsplit('/').next().unwrap().to_owned()
    }

    #[test]
    fn no_admission_slips_past_a_sign_out() {
        let share = test_share();
        let device = Uuid::new_v4();
        for _ in 0..2_000 {
            let link = key(share.new_link(Access::Device(device)));
            let start = std::sync::Barrier::new(2);
            let admission = std::thread::scope(|scope| {
                let used = scope.spawn(|| {
                    start.wait();
                    share.use_link(&link)
                });
                start.wait();
                share.sign_out(&[device]);
                used.join().unwrap()
            });
            assert!(admission.is_none_or(|a| a.closed.is_cancelled()));
        }
    }

    #[test]
    fn links_admit_once() {
        let share = test_share();
        let first = key(share.new_link(Access::Main));
        assert!(share.use_link("").is_none());
        assert!(share.use_link(&first).is_some() && share.use_link(&first).is_none());
        let first = key(share.new_link(Access::Main));
        for _ in 0..MAX_LINKS {
            share.new_link(Access::Main);
        }
        assert!(share.use_link(&first).is_none() && share.is_over());
    }
}
