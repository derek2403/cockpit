//! State shared by all handlers and background tasks.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use protocol::{DashboardEvent, UsageSnapshot};
use tokio::sync::{Semaphore, broadcast};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

use crate::{
    config::Config,
    runner::Runner,
    transcript::TranscriptCache,
    ui::ScriptHashes,
    usage::{RateLimitInfo, UsageStore},
};

pub type Shared = Arc<AppState>;

pub struct AppState {
    pub config: Config,
    pub runner: Runner,
    pub usage: UsageStore,
    pub transcripts: TranscriptCache,
    pub events: broadcast::Sender<DashboardEvent>,
    /// Cancelled once when the daemon stops.
    pub shutdown: CancellationToken,
    /// Runs, terminals and other work that shutdown waits for.
    pub tasks: TaskTracker,
    pub script_hashes: ScriptHashes,
    /// Limits how many transcripts are read at once.
    pub scan_slots: Semaphore,
    pub started: Instant,
}

impl AppState {
    pub fn new(config: Config) -> Self {
        Self {
            usage: UsageStore::load(&config.state_dir),
            runner: Runner::new(),
            transcripts: TranscriptCache::default(),
            events: broadcast::channel(256).0,
            shutdown: CancellationToken::new(),
            tasks: TaskTracker::new(),
            script_hashes: ScriptHashes::default(),
            scan_slots: Semaphore::new(4),
            started: Instant::now(),
            config,
        }
    }

    /// Nobody may be listening, which is fine.
    pub fn notify(&self, event: DashboardEvent) {
        let _ = self.events.send(event);
    }

    pub fn notify_session(&self, folder: &str, session_id: Uuid) {
        self.notify(DashboardEvent::SessionChanged {
            folder: folder.to_owned(),
            session_id: session_id.to_string(),
        });
        self.notify(DashboardEvent::FoldersChanged);
    }

    pub fn update_usage(self: &Arc<Self>, info: &RateLimitInfo) -> Option<UsageSnapshot> {
        let usage = self.usage.apply(info)?;
        self.notify(DashboardEvent::UsageUpdate {
            usage: usage.clone(),
        });
        let state = Arc::clone(self);
        self.tasks.spawn_blocking(move || state.usage.persist());
        Some(usage)
    }
}

/// No critical section here leaves data half-updated, so a poisoned lock is still usable.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn now_ms() -> u64 {
    millis(SystemTime::now())
}

pub fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
