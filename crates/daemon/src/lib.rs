//! The cockpit daemon: HTTP and WebSocket access to the Claude Code sessions, runs
//! and a terminal on this Mac.

mod active_runs;
pub mod activity;
pub mod auth;
mod brain;
pub mod browse;
pub mod btw;
pub mod changes;
pub mod chat;
mod child;
mod codex;
mod commands;
pub mod config;
pub mod cron;
pub mod devices;
pub mod files;
pub mod flags;
pub mod folders;
mod fork;
pub mod hook;
pub mod hooks;
pub mod host;
mod inventory;
mod journal;
pub mod library;
pub mod live;
pub mod mac;
mod markdown;
mod mcp;
pub mod mentions;
pub mod messages;
pub mod opened;
pub mod options;
pub mod outside;
mod peer;
pub mod previews;
pub mod process;
pub mod prompts;
pub mod push;
pub mod questions;
pub mod routes;
mod run;
pub mod runner;
mod safe_fs;
pub mod schedule;
pub mod screen;
pub mod scrollback;
mod search;
pub mod secrets;
pub mod server;
pub mod sessions;
pub mod standby;
pub mod state;
mod storage;
pub mod stream;
pub mod tasks;
pub mod terminal;
pub mod transcript;
pub mod trust;
pub mod ui;
mod update;
pub mod uploads;
pub mod usage;
mod voice;
pub mod wake;
pub mod watcher;
pub mod windows;
pub mod working;
pub mod ws;

use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use axum::Router;
use tokio::net::TcpListener;

use crate::{
    config::Config,
    state::{AppState, Web, WebState},
};

/// Longer than an aborted run or terminal takes to be killed.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(8);
/// How often an address that does not exist yet is tried again.
const REBIND_EVERY: Duration = Duration::from_secs(30);

/// A running daemon.
pub struct Daemon {
    pub addresses: Vec<SocketAddr>,
    state: Web,
}

impl Daemon {
    /// Binds and serves. An address that this Mac does not have right now (Tailscale may be
    /// off) is retried in the background, provided at least one other works.
    pub async fn start(config: Config) -> io::Result<Self> {
        let mut listeners = Vec::new();
        let mut absent = Vec::new();
        for &address in &config.bind {
            match TcpListener::bind(address).await {
                Ok(listener) => listeners.push(listener),
                Err(e) if e.kind() == io::ErrorKind::AddrNotAvailable => absent.push((address, e)),
                Err(e) => {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("cannot bind {address}: {e}"),
                    ));
                }
            }
        }
        if listeners.is_empty() {
            let (address, e) = absent.swap_remove(0);
            return Err(io::Error::new(
                e.kind(),
                format!("cannot bind {address}: {e}"),
            ));
        }

        if !ui::is_built(&config.ui_dir) {
            tracing::warn!(
                "no web UI in {}; serving the API only",
                config.ui_dir.display()
            );
        }
        host::undo_handover(&config)?;
        // Hold the role lock through startup so a switch cannot race work loading.
        let locked = host::read(config.role_file.clone()).await?;
        let role = locked.as_ref().and_then(|file| file.role.clone());
        let web = WebState::new(config, role);
        let state = if web.working() {
            secrets::hooks::install(&web.config);
            let state = Arc::new(AppState::new(web));
            if let Err(e) = watcher::spawn(state.clone()).await {
                tracing::error!("live updates are off: {e}");
            }
            let expiring = state.clone();
            state
                .tasks
                .spawn_blocking(move || uploads::clean_up(&expiring.config.state_dir));
            if state.config.host == protocol::HostKind::Mac {
                state.tasks.spawn(mac::keep_awake(state.clone()));
                state.tasks.spawn(wake::keep(state.clone()));
            }
            journal::begin(&state);
            state.tasks.spawn(schedule::keep(state.clone()));
            state.tasks.spawn(storage::watch(state.clone()));
            let changed = state.runner.agent_changes();
            state
                .tasks
                .spawn(chat::agent_updates(state.clone(), changed));
            for listener in &listeners {
                state.brain.tools.listen(listener.local_addr()?);
            }
            Web::Active(state)
        } else {
            Web::Standby(Arc::new(web))
        };
        let router = routes::router(state.clone());
        let mut addresses = Vec::new();
        for listener in listeners {
            let address = listener.local_addr()?;
            addresses.push(address);
            serve(&state, router.clone(), listener, address);
        }
        if let Web::Active(app) = &state {
            previews::begin(app, &addresses);
        }
        if let Some(file) = locked {
            drop(file);
            state.tasks.spawn(host::watch(state.clone()));
        }
        if let Some(peer) = state.config.peer.clone() {
            state.tasks.spawn(peer::watch(state.clone(), peer));
        }
        for (address, e) in absent {
            tracing::warn!("{address} is not available yet ({e}); will keep trying");
            tokio::spawn(bind_later(state.clone(), router.clone(), address));
        }
        Ok(Self { addresses, state })
    }

    pub async fn stopping(&self) {
        self.state.shutdown.cancelled().await;
    }

    /// Stops accepting, aborts runs, hangs up terminals and waits for all of that.
    pub async fn shutdown(self) {
        self.state.shutdown.cancel();
        self.state.drain().await;
        self.state.connections.close();
        let _ = tokio::time::timeout(server::LAST_WORDS, self.state.connections.wait()).await;
    }
}

impl Web {
    /// The supervisor's shutdown and the peer's acknowledgement join the
    /// same drain. A disconnected peer must not cancel the final save.
    async fn drain(&self) -> bool {
        *self
            .drained
            .get_or_init(|| async {
                self.tasks.close();
                if tokio::time::timeout(SHUTDOWN_LIMIT, self.tasks.wait())
                    .await
                    .is_err()
                {
                    tracing::warn!("some connections did not close in time");
                    return false;
                }
                if let Web::Active(app) = self
                    && app.retired()
                {
                    if let Err(e) = app.brain.interrupt_board(&app.config.state_dir) {
                        tracing::error!("Could not persist interrupted cards: {e}");
                        return false;
                    }
                    if !app.handover_saved() {
                        return false;
                    }
                    if app.last_copy.load(std::sync::atomic::Ordering::Acquire) {
                        return host::takeover::send_last(&app.config).await;
                    }
                }
                true
            })
            .await
    }
}

fn serve(state: &Web, router: Router, listener: TcpListener, address: SocketAddr) {
    tracing::info!("listening on http://{address}");
    state
        .tasks
        .spawn(server::serve(state.clone(), router, listener));
}

async fn bind_later(state: Web, router: Router, address: SocketAddr) {
    loop {
        tokio::select! {
            () = state.shutdown.cancelled() => return,
            () = tokio::time::sleep(REBIND_EVERY) => {}
        }
        match TcpListener::bind(address).await {
            Ok(listener) => return serve(&state, router, listener, address),
            Err(e) if e.kind() == io::ErrorKind::AddrNotAvailable => {}
            Err(e) => return tracing::error!("giving up on {address}: {e}"),
        }
    }
}
