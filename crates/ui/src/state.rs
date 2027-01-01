//! Dashboard state shared by the components, and the requests that fill it.

mod brain;
use brain::Brain;
pub use brain::Tab;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use leptos::prelude::*;
use protocol::{
    DashboardEvent, FolderInfo, PromptOptions, RunOptions, SessionSummary, UsageSnapshot,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, Failure, Link, LinkEvent};
use crate::away::Away;
use crate::changes::Review;
use crate::chat::Chat;
use crate::chime;
use crate::composer::drafts;
use crate::dom::{TRUSTED_MS, fragment, is_hidden, listen, now_ms, on_wake, set_fragment, sleep};
use crate::left::Page;
use crate::mac::MacSection;
use crate::opener::{Opener, Standing, standing};
use crate::push;
use crate::quick::Quick;
use crate::route::Route;
use crate::schedule::Schedule;
use crate::seen;
use crate::settings::Settings;
use crate::signin;
use crate::tabs::{Tabs, drawer_at_start};
use crate::terminal;
use crate::terminals::Terminals;
use crate::update::Updates;
use crate::voice::Voice;
use crate::wake::Wake;

/// Decides between the connection screen and the dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    SignIn,
    /// The main token is being exchanged for one of this device.
    Entering,
    /// The daemon rejected the main token.
    Rejected,
    /// The daemon no longer knows this device.
    SignedOut,
    Ready,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    Connecting,
    Online,
    Offline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drawer {
    Closed,
    Open,
    /// Hidden, with the shell still running.
    Minimised,
}

/// A value fetched from the daemon. A failed refresh keeps the last good value.
#[derive(Debug, Clone, PartialEq)]
pub struct Remote<T> {
    pub value: Option<T>,
    pub error: Option<String>,
}

impl<T> Default for Remote<T> {
    fn default() -> Self {
        Self {
            value: None,
            error: None,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Cockpit {
    pub settings: StoredValue<Settings>,
    pub gate: RwSignal<Gate>,
    pub route: RwSignal<Route>,
    pub connection: RwSignal<Connection>,
    pub interrupted: crate::interrupted::Interrupted,
    pub usage: RwSignal<UsageSnapshot>,
    pub codex_usage: RwSignal<UsageSnapshot>,
    pub codex_models: RwSignal<Option<Vec<protocol::CodexModel>>>,
    pub folders: RwSignal<Remote<Vec<FolderInfo>>>,
    /// Sessions of the selected folder, newest first.
    pub sessions: RwSignal<Remote<Vec<SessionSummary>>>,
    pub brain: Brain,
    pub quick: Quick,
    pub schedule: Schedule,
    pub terminals: Terminals,
    pub opener: Opener,
    pub mac: MacSection,
    pub wake: Wake,
    pub update: Updates,
    pub voice: Voice,
    pub away: Away,
    pub tabs: Tabs,
    pub changes: Review,
    pub runs: crate::run::Runs,
    /// What the prompt box can offer; `None` with a daemon that offers no choice.
    pub options: RwSignal<Option<PromptOptions>>,
    /// How the chat on screen runs its prompts. The chat remembers what is set here.
    pub choice: RwSignal<RunOptions>,
    /// The current time, updated every second while the page is visible.
    pub now: RwSignal<u64>,
    pub sidebar_open: RwSignal<bool>,
    /// The page of the panel on the left.
    pub left: RwSignal<Page>,
    /// The side panel with the run options, context and tasks. Always closed at first.
    pub wrap_code: RwSignal<bool>,
    pub panel_open: RwSignal<bool>,
    pub drawer: RwSignal<Drawer>,
    /// Whether a single file lies over the chat. The Finder is a window of its own.
    pub file_open: RwSignal<bool>,
    /// Whether finished runs make a sound on this device.
    pub chime: RwSignal<bool>,
    /// Runs that finished while the page was hidden.
    pub unseen: RwSignal<u32>,
    /// The chat that the user has just opened or used, until the daemon knows.
    pub looked_at: RwSignal<Vec<String>>,
    /// The tab title, without the mark for `unseen`.
    pub title: RwSignal<String>,
    /// The chat on screen, which receives transcript changes.
    pub chat: StoredValue<Option<Chat>, LocalStorage>,
    folder_refresh: StoredValue<Rc<Coalesce>, LocalStorage>,
    session_refresh: StoredValue<Rc<Coalesce>, LocalStorage>,
}

pub fn use_cockpit() -> Cockpit {
    expect_context()
}

/// Limits a refresh to one request at a time, a little apart. Requests made
/// meanwhile collapse into one more run.
#[derive(Default)]
struct Coalesce {
    busy: Cell<bool>,
    again: Cell<bool>,
}

impl Coalesce {
    const GAP_MS: u32 = 1_000;

    fn run<F: Future<Output = ()>>(self: Rc<Self>, task: impl Fn() -> F + 'static) {
        self.again.set(true);
        if self.busy.replace(true) {
            return;
        }
        spawn_local(async move {
            while self.again.replace(false) {
                task().await;
                sleep(Self::GAP_MS).await;
            }
            self.busy.set(false);
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    Nothing,
    /// Ask the daemon whether it is still there.
    Probe,
    /// The machine slept: replace the sockets without asking.
    Reconnect,
}

/// Decides when to look after the sockets, from the clock that ticks every second while
/// the page is visible. A socket whose network has gone reports nothing by itself.
struct Watch {
    ticked: u64,
    checked: u64,
    probing: bool,
}

impl Watch {
    const EVERY_MS: u64 = 20_000;
    /// Ticks further apart than this mean that the page did not run.
    const JUMP_MS: u64 = 5_000;

    fn new(now: u64) -> Self {
        Self {
            ticked: now,
            checked: now,
            probing: false,
        }
    }

    fn tick(&mut self, now: u64) -> Check {
        let gap = now.saturating_sub(self.ticked);
        self.ticked = now;
        // The clock may have been set back.
        self.checked = self.checked.min(now);
        if gap > TRUSTED_MS {
            self.checked = now;
            return Check::Reconnect;
        }
        if self.probing || (gap <= Self::JUMP_MS && now - self.checked < Self::EVERY_MS) {
            return Check::Nothing;
        }
        self.probing = true;
        Check::Probe
    }

    /// The page came back and its sockets were seen to, so the pause is not a jump.
    fn woke(&mut self, now: u64) {
        self.ticked = now;
    }

    /// An inconclusive probe is repeated at the next tick.
    fn probed(&mut self, now: u64, conclusive: bool) {
        self.probing = false;
        self.checked = if conclusive { now } else { 0 };
    }
}

/// The sessions with a draft that the daemon does not know, as nothing was sent yet.
pub fn unsent(sessions: &[SessionSummary], mut drafts: Vec<String>) -> Vec<String> {
    drafts.retain(|draft| sessions.iter().all(|s| s.session_id != *draft));
    drafts
}

/// What opening a folder shows: a chat with a flag, an unsent one, else the most recent.
fn landing(sessions: &[SessionSummary], drafts: Vec<String>) -> Option<String> {
    let id = |session: &SessionSummary| session.session_id.clone();
    // Those of a Brain task are opened from there.
    let mut own = sessions.iter().filter(|s| !s.in_task);
    let flagged = own.clone().find(|s| s.flag.is_some()).map(id);
    flagged
        .or_else(|| unsent(sessions, drafts).into_iter().next())
        .or_else(|| own.next().map(id))
}

impl Cockpit {
    pub fn new(gate: RwSignal<Gate>, settings: Settings) -> Self {
        let drawer = drawer_at_start(&settings);
        Self {
            settings: StoredValue::new(settings),
            gate,
            route: RwSignal::new(Route::parse(&fragment())),
            connection: RwSignal::new(Connection::Connecting),
            interrupted: Default::default(),
            usage: RwSignal::default(),
            codex_usage: RwSignal::default(),
            codex_models: RwSignal::default(),
            folders: RwSignal::default(),
            sessions: RwSignal::default(),
            brain: Brain::new(),
            quick: Quick::new(),
            schedule: Schedule::new(),
            terminals: Terminals::new(),
            opener: Opener::new(),
            mac: MacSection::new(),
            wake: Wake::new(),
            update: Updates::new(),
            voice: Voice::new(),
            away: Away::new(),
            tabs: Tabs::new(),
            changes: Review::new(),
            runs: crate::run::Runs::new(),
            options: RwSignal::new(None),
            choice: RwSignal::default(),
            now: RwSignal::new(now_ms()),
            sidebar_open: RwSignal::new(false),
            left: RwSignal::new(Page::remembered()),
            wrap_code: RwSignal::new(
                crate::dom::storage::get("cockpit.wrap")
                    .map_or_else(|| crate::dom::media("(max-width: 620px)"), |v| v == "on"),
            ),
            panel_open: RwSignal::new(false),
            drawer: RwSignal::new(drawer),
            file_open: RwSignal::new(false),
            chime: RwSignal::new(chime::is_on()),
            unseen: RwSignal::new(0),
            looked_at: RwSignal::default(),
            title: RwSignal::new("cockpit".to_owned()),
            chat: StoredValue::new_local(None),
            folder_refresh: StoredValue::new_local(Rc::default()),
            session_refresh: StoredValue::new_local(Rc::default()),
        }
    }

    /// Opens the event socket and starts following the route.
    pub fn start(self) {
        self.refresh_folders();
        Effect::new(move || self.remember_view());
        chime::watch(self);
        push::watch(self);
        self.voice.watch(self);
        self.changes.watch(self);
        self.runs.watch(self);
        Effect::new(move || {
            if self.left.get() == Page::Brain || self.panel_open.get() {
                self.refresh_agents();
            }
        });
        let settings = self.settings.get_value();
        let link = Link::open(&settings, "/ws/events", true, move |_, event| {
            self.on_link(event)
        });
        let watch = Rc::new(RefCell::new(Watch::new(now_ms())));
        self.watch_links(link.clone(), watch.clone());
        let link = StoredValue::new_local(link);
        seen::report(self, link);
        on_cleanup(move || link.with_value(Link::close));
        listen(&window(), "storage", move |event| {
            if Settings::is_token_event(event.unchecked_ref()) {
                self.trade_token();
            }
        });
        on_wake(move |force| {
            self.trade_token();
            self.refresh_agents();
            watch.borrow_mut().woke(now_ms());
            self.now.set(now_ms());
            link.with_value(|link| link.kick(force));
        });

        spawn_local(terminal::preload());
        spawn_local(crate::files::preload_viewer());

        let folder_of_list = StoredValue::new(None::<String>);
        let is_open = Memo::new(move |_| standing(self) == Standing::Open);
        Effect::new(move || {
            let Route { folder, session } = self.route.get();
            // Of a folder that is not open there is nothing to load until it is.
            let folder = folder.filter(|_| is_open.get());
            let changed = folder_of_list.with_value(|listed| *listed != folder);
            if changed {
                folder_of_list.set_value(folder.clone());
                self.sessions.set(Remote::default());
            }
            if folder.is_some() && (changed || session.is_none()) {
                self.load_sessions();
            }
        });
    }

    fn watch_links(self, events: Link, watch: Rc<RefCell<Watch>>) {
        let links = move || {
            let chat = self.chat.try_get_value().flatten();
            let chat = chat.and_then(Chat::link);
            let terminals = self.tabs.links();
            std::iter::once(events.clone()).chain(chat).chain(terminals)
        };
        Effect::new(move || {
            let now = self.now.get();
            if is_hidden() {
                return;
            }
            let check = watch.borrow_mut().tick(now);
            match check {
                Check::Nothing => {}
                Check::Reconnect => links().for_each(|link| link.kick(true)),
                Check::Probe => {
                    // Links that are down keep trying by themselves.
                    let open: Vec<_> = links()
                        .filter(Link::is_open)
                        .map(|link| (link.attempt(), link))
                        .collect();
                    if open.is_empty() {
                        watch.borrow_mut().probed(now, true);
                        return;
                    }
                    let settings = self.settings.get_value();
                    let watch = watch.clone();
                    spawn_local(async move {
                        let reachable = api::is_reachable(&settings).await;
                        // Hidden pages may be frozen, which fails requests by itself.
                        let conclusive = reachable || !is_hidden();
                        watch.borrow_mut().probed(now_ms(), conclusive);
                        if reachable || !conclusive {
                            return;
                        }
                        for (attempt, link) in open {
                            if link.attempt() == attempt {
                                link.kick(true);
                            }
                        }
                    });
                }
            }
        });
    }

    fn on_link(self, event: LinkEvent) {
        match event {
            LinkEvent::Open => {}
            LinkEvent::Binary(_) => {}
            LinkEvent::Down { opened } => {
                let state = if opened {
                    Connection::Connecting
                } else {
                    Connection::Offline
                };
                self.connection.set(state);
                if !opened {
                    // A browser does not say why a WebSocket failed, so ask over REST.
                    spawn_local(async move {
                        let settings = self.settings.try_get_value().unwrap_or_default();
                        if let Err(failure) = api::usage(&settings).await {
                            self.check(&failure);
                        }
                    });
                }
            }
            LinkEvent::Text(text) => match serde_json::from_str(&text) {
                Ok(DashboardEvent::Hello { usage, .. }) => {
                    self.connection.set(Connection::Online);
                    self.trade_token();
                    self.usage.set(usage);
                    self.refresh_all();
                    self.load_options();
                    self.mac.refresh(self);
                    self.update.connected(self);
                    self.voice.refresh(self);
                }
                Ok(DashboardEvent::InterruptedChanged) => self.interrupted.refresh(self),
                Ok(DashboardEvent::BrainChanged) => self.refresh_brain(),
                Ok(DashboardEvent::AgentsChanged) => self.refresh_agents(),
                Ok(DashboardEvent::PromptsChanged) => self.quick.refresh(self),
                Ok(DashboardEvent::JobsChanged) => self.schedule.refresh(self),
                Ok(DashboardEvent::AwakeChanged) => self.mac.refresh(self),
                Ok(DashboardEvent::StorageChanged) => self.mac.storage.refresh(self),
                Ok(DashboardEvent::WakeChanged) => self.wake.refresh(self),
                Ok(DashboardEvent::UpdateChanged) => self.update.changed(self),
                Ok(DashboardEvent::TerminalsChanged) => self.terminals.refresh(self),
                Ok(DashboardEvent::CommandsChanged { folder }) => self.runs.changed(self, &folder),
                Ok(DashboardEvent::CodexUsageUpdate { usage }) => self.codex_usage.set(usage),
                Ok(DashboardEvent::UsageUpdate { usage }) => self.usage.set(usage),
                Ok(DashboardEvent::FoldersChanged) => {
                    self.refresh_folders();
                    self.refresh_sessions();
                    // Codex does not say which chat it has written to.
                    self.chat.with_value(|chat| {
                        if let Some(chat) =
                            chat.filter(|chat| untrack(|| chat.codex.get() && chat.elsewhere.get()))
                        {
                            chat.disk_changed();
                        }
                    });
                }
                Ok(DashboardEvent::SessionChanged { folder, session_id }) => {
                    if self
                        .route
                        .with_untracked(|r| r.folder.as_ref() == Some(&folder))
                    {
                        self.refresh_sessions();
                    }
                    self.chat.with_value(|chat| {
                        if let Some(chat) = chat.filter(|chat| chat.is_session(&session_id)) {
                            chat.disk_changed();
                        }
                    });
                }
                Ok(DashboardEvent::RunFinished {
                    quiet,
                    folder,
                    is_error,
                    aborted,
                    ..
                }) => {
                    if !quiet {
                        chime::run_finished(self, is_error, aborted);
                    }
                    self.changes.run_finished(self, &folder);
                    // It may have committed something to cockpit itself.
                    self.update.refresh(self);
                }
                Ok(DashboardEvent::QuestionAsked { by_subagent, .. }) => {
                    chime::question_asked(self, by_subagent)
                }
                // The lists follow with `FoldersChanged`.
                Ok(DashboardEvent::QuestionClosed { .. }) => {}
                Ok(DashboardEvent::Lagged) => {
                    self.refresh_all();
                    self.mac.refresh(self);
                    self.chat.with_value(|chat| {
                        if let Some(chat) = chat {
                            chat.disk_changed();
                        }
                    });
                }
                // An event kind from a newer daemon.
                Err(_) => {}
            },
        }
    }

    fn load_options(self) {
        spawn_local(async move {
            let Some(settings) = self.settings.try_get_value() else {
                return;
            };
            match api::options(&settings).await {
                Ok(options) => {
                    let codex = options.codex;
                    self.options.try_set(Some(options));
                    if codex {
                        let other = settings.clone();
                        spawn_local(async move {
                            if let Ok(usage) = api::codex_usage(&other).await {
                                self.codex_usage.try_set(usage);
                            }
                        });
                        if let Ok(models) = api::codex_models(&settings).await {
                            self.codex_models.try_set(Some(models));
                        }
                    }
                }
                Err(Failure::NotFound) => {
                    self.options.try_set(None);
                }
                // What was offered before most likely still holds.
                Err(failure) => self.check(&failure),
            }
        });
    }

    fn refresh_all(self) {
        self.interrupted.refresh(self);
        self.refresh_brain();
        self.quick.refresh(self);
        self.schedule.refresh(self);
        self.wake.refresh(self);
        self.terminals.refresh(self);
        self.refresh_folders();
        self.refresh_sessions();
    }

    /// Leaves for the connection screen when the token stopped working, and forgets it.
    pub fn check(self, failure: &Failure) {
        if *failure != Failure::Unauthorized || self.gate.try_get_untracked() != Some(Gate::Ready) {
            return;
        }
        // A late answer to a page that has been left says nothing about the next one.
        let Some(used) = self.settings.try_get_value() else {
            return;
        };
        let mut stored = Settings::load();
        if stored.token != used.token && !stored.token.is_empty() {
            // Another tab has signed in anew.
            return self.gate.set(Gate::Ready);
        }
        stored.forget_token();
        self.gate.set(if used.is_device() {
            Gate::SignedOut
        } else {
            Gate::Rejected
        });
    }

    /// A page that still has the main token would outlive the sign-out of its device. So it
    /// takes the token that another tab has got, or tries again to exchange its own.
    fn trade_token(self) {
        let used = self.settings.get_value();
        if used.is_device() {
            return;
        }
        spawn_local(async move {
            if Settings::load().token == used.token {
                signin::trade_again(&used).await;
            }
            let stored = Settings::load().token;
            // Another attempt may have been faster.
            if stored == used.token || self.settings.try_get_value().is_none() {
                return;
            }
            self.gate.set(if stored.is_empty() {
                Gate::SignedOut
            } else {
                Gate::Ready
            });
        });
    }

    pub fn refresh_folders(self) {
        self.folder_refresh.get_value().run(move || async move {
            let Some(settings) = self.settings.try_get_value() else {
                return;
            };
            let result = api::folders(&settings).await;
            store(self, self.folders, result);
        });
    }

    pub fn refresh_sessions(self) {
        if self.route.with_untracked(|route| route.folder.is_some()) {
            self.session_refresh
                .get_value()
                .run(move || self.fetch_sessions());
        }
    }

    pub fn load_sessions(self) {
        spawn_local(self.fetch_sessions());
    }

    async fn fetch_sessions(self) {
        let Some(settings) = self.settings.try_get_value() else {
            return;
        };
        let Some(folder) = self
            .route
            .try_get_untracked()
            .and_then(|route| route.folder)
            .filter(|_| untrack(|| standing(self)) == Standing::Open)
        else {
            return;
        };
        let result = api::sessions(&settings, &folder).await;
        let Some(route) = self
            .route
            .try_get_untracked()
            .filter(|r| r.folder.as_ref() == Some(&folder))
        else {
            return;
        };
        let target = result
            .as_ref()
            .ok()
            .map(|list| landing(list, drafts::sessions(&folder)));
        store(self, self.sessions, result);
        if route.session.is_none() {
            match target {
                Some(Some(session)) => self.navigate(folder, Some(session), true),
                Some(None) => self.create_session(folder, true, self.last_agent()).await,
                None => {}
            }
        }
    }

    pub fn has_codex(self) -> bool {
        self.options.with(|o| o.as_ref().is_some_and(|o| o.codex))
    }
    pub fn last_agent(self) -> protocol::Agent {
        if untrack(|| self.has_codex())
            && crate::dom::storage::get("cockpit.agent").as_deref() == Some("codex")
        {
            protocol::Agent::Codex
        } else {
            protocol::Agent::Claude
        }
    }
    pub fn new_chat(self, agent: protocol::Agent) {
        if let Some(folder) = self.route.with_untracked(|route| route.folder.clone()) {
            spawn_local(self.create_session(folder, false, agent));
        }
    }

    /// Moves a chat to the Trash of the Mac, or forgets one that was not sent. `Err` has the
    /// reason why it is still there.
    pub async fn delete_chat(self, folder: String, session: String) -> Result<(), String> {
        let Some(settings) = self.settings.try_get_value() else {
            return Ok(());
        };
        match api::delete_session(&settings, &session).await {
            Ok(()) | Err(Failure::NotFound) => {}
            Err(failure) => {
                self.check(&failure);
                return Err(failure.message());
            }
        }
        // First, as what was said there would become a draft again.
        self.voice.forget(&session);
        drafts::forget(&folder, &session);
        self.sessions.try_update(|sessions| {
            if let Some(list) = &mut sessions.value {
                list.retain(|other| other.session_id != session);
            }
        });
        let shown = Route {
            folder: Some(folder.clone()),
            session: Some(session),
        };
        if self.route.try_get_untracked() == Some(shown) {
            self.navigate(folder, None, true);
        }
        Ok(())
    }

    /// `Err` has the reason why it still has its old name.
    pub async fn rename_chat(self, session: String, title: String) -> Result<(), String> {
        let Some(settings) = self.settings.try_get_value() else {
            return Ok(());
        };
        if let Err(failure) = api::rename_session(&settings, &session, title.clone()).await {
            self.check(&failure);
            return Err(failure.message());
        }
        self.sessions.try_update(|sessions| {
            let mut list = sessions.value.iter_mut().flatten();
            if let Some(chat) = list.find(|chat| chat.session_id == session) {
                chat.title = title;
            }
        });
        Ok(())
    }

    pub(crate) async fn create_session(
        self,
        folder: String,
        replace: bool,
        agent: protocol::Agent,
    ) {
        let Some(settings) = self.settings.try_get_value() else {
            return;
        };
        let before = self.route.try_get_untracked();
        let result = api::new_session(&settings, &folder, agent).await;
        // Someone who has moved on should not be pulled back.
        if before.is_none() || self.route.try_get_untracked() != before {
            return;
        }
        match result {
            Ok(session) => {
                if !replace && untrack(|| self.has_codex()) {
                    crate::dom::storage::set(
                        "cockpit.agent",
                        if session.agent == protocol::Agent::Codex {
                            "codex"
                        } else {
                            "claude"
                        },
                    );
                }
                self.navigate(folder, Some(session.session_id), replace)
            }
            Err(failure) => {
                self.check(&failure);
                self.sessions
                    .update(|sessions| sessions.error = Some(failure.message()));
            }
        }
    }

    pub fn navigate(self, folder: String, session: Option<String>, replace: bool) {
        if !replace {
            self.brain.planning.set(false);
            self.file_open.set(false);
        }
        let route = Route {
            folder: Some(folder),
            session,
        };
        if self.route.with_untracked(|current| *current == route) {
            // Chosen again, though it is on screen.
            self.looked_at.update(|chats| chats.extend(route.session));
            return;
        }
        set_fragment(&route.fragment());
        self.route.set(route);
    }

    pub fn open_folder(self, folder: String) {
        self.sidebar_open.set(false);
        let is_flagged = self.folders.with_untracked(|folders| {
            let mut list = folders.value.iter().flatten();
            list.any(|f| f.name == folder && f.flag.is_some() && !f.running)
        });
        // In the folder on screen, the flag is on another chat.
        if is_flagged
            || self
                .route
                .with_untracked(|route| route.folder.as_ref() != Some(&folder))
        {
            self.navigate(folder, None, false);
        }
    }

    /// Back to the page without a folder.
    pub fn leave_folder(self) {
        set_fragment(&Route::default().fragment());
        self.route.set(Route::default());
    }

    /// The user has confirmed that Claude may run in this folder.
    pub fn trust_folder(self, name: String) {
        spawn_local(async move {
            let Some(settings) = self.settings.try_get_value() else {
                return;
            };
            match api::trust(&settings, &name).await {
                Ok(trusted) => {
                    self.folders.try_update(|folders| {
                        let mut list = folders.value.iter_mut().flatten();
                        if let Some(folder) = list.find(|folder| folder.name == name) {
                            *folder = trusted;
                        }
                    });
                    self.refresh_folders();
                }
                Err(failure) => {
                    self.check(&failure);
                    self.sessions
                        .try_update(|sessions| sessions.error = Some(failure.message()));
                }
            }
        });
    }

    pub fn toggle_drawer(self) {
        // A terminal behind a file is out of sight, so the button brings it up.
        let behind = self.file_open.get_untracked() || untrack(|| self.changes.is_open());
        self.file_open.set(false);
        self.changes.close();
        if self.drawer.get_untracked() == Drawer::Open && !behind {
            self.sidebar_open.set(false);
            self.tabs.hide(self);
        } else {
            self.tabs.open(self);
        }
    }

    /// Whether a chat waits for an answer in a folder that is not on screen. Tracks both.
    pub fn waits_elsewhere(self) -> bool {
        let shown = self.route.with(|route| route.folder.clone());
        self.folders.with(|folders| {
            let mut folders = folders.value.iter().flatten();
            folders.any(|folder| folder.waiting && Some(&folder.name) != shown.as_ref())
        })
    }

    pub fn folder_path(self, name: &str) -> Option<String> {
        self.folders.with(|folders| {
            folders
                .value
                .as_ref()?
                .iter()
                .find(|folder| folder.name == name)
                .map(|folder| folder.path.clone())
        })
    }
}

fn store<T: Send + Sync + 'static>(
    cockpit: Cockpit,
    target: RwSignal<Remote<T>>,
    result: Result<T, Failure>,
) {
    let _ = target.try_update(|remote| match result {
        Ok(value) => {
            *remote = Remote {
                value: Some(value),
                error: None,
            }
        }
        Err(failure) => {
            remote.error = Some(failure.message());
            cockpit.check(&failure);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_are_spaced_and_never_overlap() {
        let mut watch = Watch::new(100_000);
        let mut probes = vec![];
        for second in 1..=70 {
            let now = 100_000 + second * 1_000;
            if watch.tick(now) == Check::Probe {
                probes.push(second);
            }
            // The first probe takes 25 seconds, the others one.
            let took = if probes.len() == 1 { 25 } else { 1 };
            if watch.probing && probes.last().is_some_and(|at| at + took == second) {
                watch.probed(now, true);
            }
        }
        assert_eq!(probes, [20, 65]);
    }

    #[test]
    fn a_jump_of_the_clock_is_checked_at_once() {
        let mut watch = Watch::new(100_000);
        assert_eq!(watch.tick(101_000), Check::Nothing);
        assert_eq!(watch.tick(108_000), Check::Probe);
        assert_eq!(watch.tick(116_000), Check::Nothing, "still probing");
        // Sleep outdates the probe as well.
        assert_eq!(watch.tick(900_000), Check::Reconnect);
        watch.probed(901_000, true);
        assert_eq!(watch.tick(901_000), Check::Nothing);
        // Set back by an hour, it goes on as usual from there.
        let mut watch = Watch::new(10_000_000);
        assert_eq!(watch.tick(6_400_000), Check::Nothing);
        assert_eq!(watch.tick(6_401_000), Check::Nothing);
    }

    #[test]
    fn waking_is_not_a_jump_but_keeps_overdue_probes() {
        let mut watch = Watch::new(100_000);
        watch.woke(110_000);
        assert_eq!(watch.tick(110_000), Check::Nothing);
        watch.woke(121_000);
        assert_eq!(watch.tick(121_000), Check::Probe);
        watch.probed(122_000, false);
        assert_eq!(watch.tick(122_000), Check::Probe);
    }

    #[test]
    fn folders_open_at_unsent_drafts() {
        let summary = |id: &str| SessionSummary {
            pinned: false,
            in_task: false,
            agent: Default::default(),
            session_id: id.into(),
            title: String::new(),
            updated_at_ms: 0,
            message_count: 1,
            running: false,
            waiting: false,
            open_elsewhere: false,
            flag: None,
        };
        let sessions = [summary("new"), summary("old")];
        let drafts = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect();
        assert_eq!(landing(&sessions, vec![]).as_deref(), Some("new"));
        // A draft in a chat that exists stays with that chat.
        assert_eq!(landing(&sessions, drafts(&["old"])).as_deref(), Some("new"));
        let both = drafts(&["old", "b", "a"]);
        assert_eq!(landing(&sessions, both).as_deref(), Some("b"));
        assert_eq!(landing(&[], drafts(&["a"])).as_deref(), Some("a"));
        assert_eq!(landing(&[], vec![]), None);
        // The flag that was clicked goes away only if its chat is what opens.
        let mut sessions = sessions;
        sessions[0].in_task = true;
        assert_eq!(landing(&sessions, vec![]).as_deref(), Some("old"));
        sessions[0].in_task = false;
        sessions[1].flag = Some(protocol::RunFlag::Finished);
        let draft = drafts(&["a"]);
        assert_eq!(landing(&sessions, draft).as_deref(), Some("old"));
    }
}
