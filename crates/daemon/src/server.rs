//! Accepts connections and keeps them from piling up: time limits for clients that stall,
//! and a cap on those that have not shown the token.

use std::{
    collections::HashMap,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};

use axum::{Router, extract::Request};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    time::{Instant, Sleep, sleep},
};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tower::ServiceExt;
use uuid::Uuid;

use crate::state::{Web, lock, now_ms};

/// For a whole request head. An idle keep-alive connection is closed after this, too.
const HEADER_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a client may take none of the response. Any progress starts it anew, but macOS
/// reports progress only every few hundred kilobytes, so a shorter limit would cut off slow
/// clients: this one allows for about 2 kB/s. `MAX_GUESTS` is what stops a flood.
const WRITE_STALL: Duration = Duration::from_secs(300);
/// How many connections may be open that have not shown the token. With one more descriptor
/// each for a file being served, this leaves room even under launchd's default of 256.
const MAX_GUESTS: usize = 64;
const MAX_HEAD: usize = 64 << 10;
/// What responses in progress get when the daemon stops.
pub(crate) const LAST_WORDS: Duration = Duration::from_secs(3);
/// How long to wait when out of descriptors.
const ACCEPT_PAUSE: Duration = Duration::from_millis(500);

/// Connections that have not shown the token yet. When there are too many, the one that has
/// been quiet the longest is closed: refusing newcomers instead would let whoever holds the
/// others lock out the user, who also starts out without having shown the token.
pub struct Guests {
    open: Mutex<HashMap<u64, Arc<Peer>>>,
    last_id: AtomicU64,
    epoch: Instant,
}

struct Peer {
    epoch: Instant,
    /// Milliseconds since `epoch`.
    last_active: AtomicU64,
    evicted: CancellationToken,
    upgraded: AtomicBool,
    acknowledging: AtomicBool,
    closed: AtomicBool,
    /// Those that have used it, the latest last. `tailscale serve` may pass several clients on
    /// over one connection.
    devices: Mutex<Vec<Uuid>>,
}

impl Peer {
    fn new(epoch: Instant) -> Self {
        let peer = Self {
            epoch,
            last_active: AtomicU64::new(0),
            evicted: CancellationToken::new(),
            upgraded: AtomicBool::new(false),
            acknowledging: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            devices: Mutex::default(),
        };
        peer.active();
        peer
    }

    fn active(&self) {
        let now = self.epoch.elapsed().as_millis() as u64;
        self.last_active.store(now, Ordering::Relaxed);
    }
}

impl Default for Guests {
    fn default() -> Self {
        Self {
            open: Mutex::default(),
            last_id: AtomicU64::new(0),
            epoch: Instant::now(),
        }
    }
}

impl Guests {
    fn admit(&self) -> (u64, Arc<Peer>) {
        let id = self.last_id.fetch_add(1, Ordering::Relaxed);
        let peer = Arc::new(Peer::new(self.epoch));
        let mut open = lock(&self.open);
        if open.len() >= MAX_GUESTS {
            let quietest = open
                .iter()
                .min_by_key(|(id, peer)| (peer.last_active.load(Ordering::Relaxed), **id))
                .map(|(id, _)| *id);
            if let Some(peer) = quietest.and_then(|id| open.remove(&id)) {
                peer.evicted.cancel();
            }
        }
        open.insert(id, Arc::clone(&peer));
        (id, peer)
    }

    fn remove(&self, id: u64) {
        lock(&self.open).remove(&id);
    }
}

/// The connection a request came in on. A request extension.
#[derive(Clone)]
pub struct Connection {
    id: u64,
    peer: Arc<Peer>,
}

impl Connection {
    /// Only the peer that just published a new role can wait for work to drain.
    pub(crate) fn acknowledge_after_shutdown(&self) {
        self.peer.acknowledging.store(true, Ordering::Release);
    }

    /// The token was right: this connection no longer counts as a guest.
    pub fn authenticated(&self, guests: &Guests) {
        guests.remove(self.id);
    }

    pub fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.peer, &other.peer)
    }

    pub fn used_by(&self, device: Uuid) {
        let mut devices = lock(&self.peer.devices);
        devices.retain(|id| *id != device);
        devices.push(device);
    }

    /// The latest comes last.
    pub fn devices(&self) -> Vec<Uuid> {
        lock(&self.peer.devices).clone()
    }

    pub fn is_closed(&self) -> bool {
        self.peer.closed.load(Ordering::Relaxed)
    }

    /// When something last went over it.
    pub fn seen_ms(&self) -> u64 {
        let active = self.peer.last_active.load(Ordering::Relaxed);
        let now = self.peer.epoch.elapsed().as_millis() as u64;
        now_ms().saturating_sub(now.saturating_sub(active))
    }

    /// Ends it at once, also as a WebSocket.
    pub fn cut(&self) {
        self.peer.evicted.cancel();
    }
}

/// Serves until shutdown.
pub async fn serve(state: Web, router: Router, listener: TcpListener) {
    let mut failing = false;
    loop {
        let accepted = tokio::select! {
            () = state.shutdown.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((stream, _)) => {
                failing = false;
                let work = state.tasks.token();
                state
                    .connections
                    .spawn(connection(state.clone(), router.clone(), stream, work));
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionReset
                ) => {}
            Err(e) => {
                if !std::mem::replace(&mut failing, true) {
                    tracing::error!("cannot accept connections: {e}");
                }
                tokio::select! {
                    () = state.shutdown.cancelled() => return,
                    () = sleep(ACCEPT_PAUSE) => {}
                }
            }
        }
    }
}

async fn connection(
    state: Web,
    router: Router,
    stream: TcpStream,
    work: tokio_util::task::task_tracker::TaskTrackerToken,
) {
    let local = stream.local_addr().ok();
    let (id, peer) = state.guests.admit();
    let this = Connection {
        id,
        peer: Arc::clone(&peer),
    };
    let service = service_fn(|req: hyper::Request<Incoming>| {
        let mut req: Request = req.map(axum::body::Body::new);
        req.extensions_mut().insert(this.clone());
        if let Some(address) = local {
            req.extensions_mut().insert(address);
        }
        router.clone().oneshot(req)
    });
    let io = Watched::new(stream, Arc::clone(&peer), WRITE_STALL);
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .max_buf_size(MAX_HEAD);
    {
        let serving = http
            .serve_connection(TokioIo::new(io), service)
            .with_upgrades();
        tokio::pin!(serving);
        let finished = tokio::select! {
            // Clients vanish and break the protocol all the time; that is not news.
            _ = serving.as_mut() => true,
            () = peer.evicted.cancelled() => true,
            () = state.shutdown.cancelled() => false,
        };
        if !finished {
            serving.as_mut().graceful_shutdown();
            // Ordinary requests may still be saving work. Only the step-down
            // response depends on that work finishing, so exclude it from
            // the drain while still tracking the socket until it flushes.
            let limit = if peer.acknowledging.load(Ordering::Acquire) {
                drop(work);
                crate::SHUTDOWN_LIMIT + crate::host::takeover::COPY_LIMIT + LAST_WORDS
            } else {
                LAST_WORDS
            };
            let _ = tokio::time::timeout(limit, serving).await;
        }
    }
    // If the stream lives on, it does so as a WebSocket, which has its own time limits.
    peer.upgraded.store(true, Ordering::Relaxed);
    state.guests.remove(id);
}

/// A connection that notes when it was last active, and fails when a write is stuck or when it
/// is cut. The latter reaches WebSockets too, whose handlers need not know about it.
struct Watched {
    stream: TcpStream,
    peer: Arc<Peer>,
    stall_limit: Duration,
    /// Runs while a write is waiting for the client.
    stall: Option<Pin<Box<Sleep>>>,
    /// Two, as reading and writing may wait in different tasks.
    cut_read: Cut,
    cut_write: Cut,
}

type Cut = Pin<Box<WaitForCancellationFutureOwned>>;

impl Drop for Watched {
    fn drop(&mut self) {
        self.peer.closed.store(true, Ordering::Relaxed);
    }
}

impl Watched {
    fn new(stream: TcpStream, peer: Arc<Peer>, stall_limit: Duration) -> Self {
        let cut = || Box::pin(peer.evicted.clone().cancelled_owned());
        Self {
            stream,
            stall_limit,
            stall: None,
            cut_read: cut(),
            cut_write: cut(),
            peer,
        }
    }

    fn written(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if result.is_ready() {
            self.stall = None;
            self.peer.active();
            return result;
        }
        if self.cut_write.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::ErrorKind::ConnectionAborted.into()));
        }
        if self.peer.upgraded.load(Ordering::Relaxed) {
            self.stall = None;
            return Poll::Pending;
        }
        let limit = self.stall_limit;
        let stall = self.stall.get_or_insert_with(|| Box::pin(sleep(limit)));
        ready!(stall.as_mut().poll(cx));
        Poll::Ready(Err(io::ErrorKind::TimedOut.into()))
    }
}

impl AsyncRead for Watched {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.cut_read.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::ErrorKind::ConnectionAborted.into()));
        }
        let result = Pin::new(&mut self.stream).poll_read(cx, buf);
        if result.is_ready() {
            self.peer.active();
        }
        result
    }
}

impl AsyncWrite for Watched {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.peer.evicted.is_cancelled() {
            return Poll::Ready(Err(io::ErrorKind::ConnectionAborted.into()));
        }
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.written(cx, result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.peer.evicted.is_cancelled() {
            return Poll::Ready(Err(io::ErrorKind::ConnectionAborted.into()));
        }
        let result = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.written(cx, result)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Raises the soft limit on open files, which launchd sets to 256. Children inherit it, so
/// it stays modest: programs that loop over all possible descriptors do not notice 4096. The
/// hard limit is left alone, and a higher soft limit is kept.
pub fn raise_file_limit() {
    const WANTED: libc::rlim_t = 4096;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls only access `limit`, which outlives them.
    let done = unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            false
        } else if limit.rlim_cur >= WANTED {
            true
        } else {
            limit.rlim_cur = WANTED.min(limit.rlim_max);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == 0
        }
    };
    if !done {
        let e = io::Error::last_os_error();
        tracing::warn!("cannot raise the limit on open files: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        time::timeout,
    };

    const LIMIT: Duration = Duration::from_millis(400);

    async fn pair() -> (Watched, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap());
        let (client, accepted) = tokio::join!(client, listener.accept());
        let peer = Arc::new(Peer::new(Instant::now()));
        let watched = Watched::new(accepted.unwrap().0, peer, LIMIT);
        (watched, client.unwrap())
    }

    #[tokio::test]
    async fn only_stuck_writes_time_out() {
        let content = vec![0; 16 << 20];
        let (mut stuck, _client) = pair().await;
        let started = Instant::now();
        let error = stuck.write_all(&content).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= LIMIT);

        let (mut slow, mut client) = pair().await;
        let started = Instant::now();
        let reader = tokio::spawn(async move {
            let mut chunk = vec![0; 1 << 20];
            for _ in 0..16 {
                sleep(LIMIT / 4).await;
                client.read_exact(&mut chunk).await.unwrap();
            }
        });
        slow.write_all(&content).await.unwrap();
        reader.await.unwrap();
        assert!(started.elapsed() > LIMIT * 2);

        let (mut socket, _client) = pair().await;
        socket.peer.upgraded.store(true, Ordering::Relaxed);
        assert!(
            timeout(LIMIT * 3, socket.write_all(&content))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_cut_wakes_whoever_waits() {
        for writes in [false, true] {
            let (mut socket, _client) = pair().await;
            let peer = Arc::clone(&socket.peer);
            peer.upgraded.store(true, Ordering::Relaxed);
            let waiting = tokio::spawn(async move {
                if writes {
                    socket.write_all(&vec![0; 16 << 20]).await
                } else {
                    socket.read_u8().await.map(drop)
                }
            });
            sleep(LIMIT / 4).await;
            assert!(!waiting.is_finished());
            peer.evicted.cancel();
            let result = timeout(LIMIT, waiting).await.unwrap().unwrap();
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
            assert!(peer.closed.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn the_quietest_guest_makes_room() {
        let guests = Guests::default();
        let peers: Vec<_> = (0..MAX_GUESTS).map(|_| guests.admit()).collect();
        for (i, (_, peer)) in peers.iter().enumerate() {
            peer.last_active.store(1000 + i as u64, Ordering::Relaxed);
        }
        peers[0].1.last_active.store(5000, Ordering::Relaxed);
        guests.remove(peers[1].0);
        let (_, newcomer) = guests.admit();
        newcomer.last_active.store(6000, Ordering::Relaxed);
        assert!(peers.iter().all(|(_, p)| !p.evicted.is_cancelled()));
        guests.admit();
        let evicted: Vec<_> = (0..MAX_GUESTS)
            .filter(|&i| peers[i].1.evicted.is_cancelled())
            .collect();
        assert_eq!(evicted, [2]);
        assert_eq!(lock(&guests.open).len(), MAX_GUESTS);
    }
}
