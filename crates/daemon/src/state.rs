//! State shared by all handlers and background tasks.

use std::{
    fs, io,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use protocol::{DashboardEvent, UsageSnapshot};
use serde::de::DeserializeOwned;
use tokio::sync::{Semaphore, broadcast};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

use crate::{
    activity::Stir,
    btw::SideQuestions,
    config::Config,
    devices::Devices,
    files::Tickets,
    flags::FlagStore,
    mac::Mac,
    mentions::Mentions,
    opened::OpenFolders,
    options::Settings,
    outside::OutsideQuestions,
    previews::PreviewStore,
    prompts::PromptStore,
    push::PushStore,
    runner::Runner,
    schedule::JobStore,
    screen::Screens,
    server::Guests,
    terminal::Terminals,
    transcript::TranscriptCache,
    trust::TrustStore,
    ui::ScriptHashes,
    usage::{RateLimitInfo, UsageStore},
    wake::Wake,
    windows::WindowStore,
};

pub type Shared = Arc<AppState>;

/// Everything needed for the page, authentication and notifications on either host.
pub struct WebState {
    pub role: Option<crate::host::Role>,
    pub(crate) retired: std::sync::atomic::AtomicBool,
    pub config: Config,
    pub push: PushStore,
    pub devices: Devices,
    pub guests: Guests,
    /// Cancelled once when the daemon stops.
    pub shutdown: CancellationToken,
    /// Runs, terminals and other work that shutdown waits for.
    pub tasks: TaskTracker,
    pub(crate) connections: TaskTracker,
    pub(crate) drained: tokio::sync::OnceCell<bool>,
    pub(crate) peer: crate::peer::Monitor,
    pub(crate) returning: crate::host::returning::Gate,
    pub(crate) takeover: crate::host::takeover::Gate,
    pub(crate) last_copy: std::sync::atomic::AtomicBool,
    pub script_hashes: ScriptHashes,
    pub started: Instant,
}

impl WebState {
    pub fn new(config: Config, role: Option<crate::host::Role>) -> Self {
        let devices = Devices::load(&config);
        Self {
            role,
            retired: Default::default(),
            push: PushStore::load(&config, &devices),
            devices,
            guests: Guests::default(),
            shutdown: CancellationToken::new(),
            tasks: TaskTracker::new(),
            connections: TaskTracker::new(),
            drained: Default::default(),
            peer: crate::peer::Monitor::new(&config),
            returning: Default::default(),
            takeover: Default::default(),
            last_copy: Default::default(),
            script_hashes: ScriptHashes::default(),
            started: Instant::now(),
            config,
        }
    }
}

/// A standby daemon has no work state, even behind its HTTP handlers.
#[derive(Clone)]
pub enum Web {
    Active(Shared),
    Standby(Arc<WebState>),
}

impl std::ops::Deref for Web {
    type Target = WebState;
    fn deref(&self) -> &WebState {
        match self {
            Self::Active(app) => &app.web,
            Self::Standby(web) => web,
        }
    }
}

pub struct AppState {
    web: WebState,
    handover_save_failed: std::sync::atomic::AtomicBool,
    pub(crate) codex_cursors: crate::codex::Cursors,
    pub(crate) codex_index: crate::codex::Index,
    pub(crate) codex: crate::codex::Server,
    pub marks: crate::library::Marks,
    pub chats: crate::sessions::Chats,
    pub(crate) brain: crate::brain::Rooms,
    pub runner: Runner,
    pub(crate) active_runs: crate::active_runs::Store,
    pub side_questions: SideQuestions,
    pub outside: OutsideQuestions,
    pub terminals: Terminals,
    pub(crate) runs: crate::run::RunStore,
    pub usage: UsageStore,
    pub windows: WindowStore,
    pub settings: Settings,
    pub trust: TrustStore,
    pub opened: OpenFolders,
    pub tickets: Tickets,
    pub flags: FlagStore,
    pub(crate) journal: crate::journal::Journal,
    pub mentions: Mentions,
    pub inventory: crate::inventory::Claude,
    pub commands: crate::commands::Catalog,
    pub prompts: PromptStore,
    pub jobs: JobStore,
    pub previews: PreviewStore,
    pub mac: Mac,
    pub(crate) storage: crate::storage::Storage,
    pub(crate) voice: crate::voice::Voice,
    pub wake: Wake,
    pub updates: crate::update::Updates,
    pub screens: Screens,
    pub transcripts: TranscriptCache,
    pub events: broadcast::Sender<DashboardEvent>,
    pub stir: Stir,
    /// Limits how many transcripts are read at once.
    pub scan_slots: Semaphore,
}

impl std::ops::Deref for AppState {
    type Target = WebState;
    fn deref(&self) -> &WebState {
        &self.web
    }
}

impl AppState {
    // These writes normally report failures only in the log. A peer
    // also needs to know whether interrupted work made it to disk.
    pub(crate) fn save_failed(&self) {
        if self.retired() {
            self.handover_save_failed
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    pub(crate) fn handover_saved(&self) -> bool {
        !self
            .handover_save_failed
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn new(web: WebState) -> Self {
        let config = &web.config;
        Self {
            handover_save_failed: Default::default(),
            usage: UsageStore::load(&config.state_dir),
            windows: WindowStore::load(&config.state_dir),
            settings: Settings::new(&config.claude_dir),
            trust: TrustStore::new(config),
            opened: OpenFolders::load(config),
            tickets: Tickets::default(),
            flags: FlagStore::load(&config.state_dir),
            journal: crate::journal::Journal::load(&config.state_dir),
            mentions: Mentions::default(),
            commands: crate::commands::Catalog::load(&config.state_dir),
            inventory: crate::inventory::Claude::load(&config.state_dir),
            prompts: PromptStore::load(&config.state_dir),
            jobs: JobStore::load_for_host(&config.state_dir, web.role.as_ref()),
            previews: PreviewStore::load(config),
            mac: Mac::load(&config.state_dir),
            storage: crate::storage::Storage::load(&config.state_dir),
            voice: Default::default(),
            wake: Wake::load(&config.state_dir),
            updates: Default::default(),
            screens: Screens::default(),
            codex_cursors: Default::default(),
            codex_index: Default::default(),
            codex: Default::default(),
            marks: crate::library::Marks::load(&config.state_dir),
            chats: crate::sessions::Chats::load(&config.state_dir),
            brain: crate::brain::Rooms::load(&config.state_dir),
            runner: Runner::new(),
            active_runs: crate::active_runs::Store::load(&config.state_dir),
            side_questions: SideQuestions::default(),
            outside: OutsideQuestions::default(),
            terminals: Terminals::default(),
            runs: crate::run::RunStore::load(&config.state_dir),
            transcripts: TranscriptCache::default(),
            events: broadcast::channel(256).0,
            stir: Stir::default(),
            scan_slots: Semaphore::new(4),
            web,
        }
    }

    /// Of all Claude processes started here.
    pub fn process_groups(&self) -> Vec<i32> {
        let mut groups = self.runner.process_groups();
        groups.extend(self.side_questions.process_groups());
        groups
    }

    /// Nobody may be listening, which is fine.
    pub fn notify(&self, event: DashboardEvent) {
        self.journal.hear(&event);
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

    /// Remembers how large the context windows of these models are.
    pub fn learn_windows(self: &Arc<Self>, windows: &[(String, u64)]) {
        let mut news = false;
        for (model, tokens) in windows {
            news |= self.windows.learn(model, *tokens);
        }
        if news {
            let state = Arc::clone(self);
            self.tasks.spawn_blocking(move || state.windows.persist());
        }
    }
}

/// No critical section here leaves data half-updated, so a poisoned lock is still usable.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reads a file of the state directory. One that cannot be read is set aside rather than
/// overwritten later. Its content can be private, so the reason is not logged.
pub fn read_private<T: Default + DeserializeOwned>(path: &Path) -> T {
    let loaded = match fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw).ok(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(T::default()),
        Err(_) => None,
    };
    loaded.unwrap_or_else(|| {
        let aside = path.with_extension("unreadable.json");
        tracing::warn!("cannot read {}; starting afresh", path.display());
        if let Err(e) = fs::rename(path, &aside) {
            tracing::warn!("cannot set it aside as {}: {e}", aside.display());
        }
        T::default()
    })
}

/// Replaces a file of the state directory in one step, readable by this user only.
/// Callers make sure that a file has one writer at a time.
pub fn write_private(path: &Path, content: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let _ = fs::remove_file(&tmp);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(content)?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

/// For what another host is told next: the new name survives a power cut too.
pub(crate) fn write_durable(path: &Path, content: &[u8]) -> io::Result<()> {
    write_private(path, content)?;
    fs::File::open(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?.sync_all()
}

pub fn now_ms() -> u64 {
    millis(SystemTime::now())
}

pub fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
