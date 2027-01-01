//! The terminals this page knows, as the tabs of its drawer: which of them it has, which one
//! is in front in each folder, and what a reload has to find again.
//!
//! A page takes free terminals only at moments when somebody is using it: when it loads, when
//! the drawer opens and when another folder is chosen. If it took them whenever another device
//! went to sleep, that device would have to ask for its own terminals back all the time.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use leptos::prelude::*;
use protocol::{MAX_TERMINALS, TerminalInfo};
use serde::{Deserialize, Serialize};

use crate::api::Link;
use crate::dom::{listen, media, page_origin, storage};
use crate::settings::Settings;
use crate::state::{Cockpit, Drawer};
use crate::terminal::Shell;

/// What the daemon starts.
const SHELL: &str = "zsh";

/// The panel with the folders lies over the page there. As in app.rs and app.css.
const NARROW: &str = "(max-width: 800px)";

/// A folder, or `None` for the directory that holds all of them.
pub type Place = Option<String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Runs on the Mac, and no device has it.
    Free,
    /// Another device or browser tab has it.
    Elsewhere,
    Starting,
    Running,
    Reconnecting,
    Ended(String),
    /// xterm.js could not be fetched.
    NotLoaded,
}

impl State {
    /// Whether this page has the terminal, or is about to.
    pub fn is_held(&self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Reconnecting)
    }
}

/// What a tab's screen is to connect to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    New,
    Return {
        /// Also from another device.
        take: bool,
    },
}

/// One terminal. Clones share their signals.
#[derive(Clone)]
pub struct Tab {
    pub key: u32,
    pub folder: Place,
    /// The daemon's id, once there is one.
    pub id: ArcRwSignal<Option<String>>,
    /// Its latest entry in the daemon's list.
    pub info: ArcRwSignal<Option<TerminalInfo>>,
    pub state: ArcRwSignal<State>,
    /// Taken by the screen as soon as it can act on it.
    pub want: ArcRwSignal<Option<Want>>,
    /// Printed something while out of sight.
    pub news: ArcRwSignal<bool>,
    /// Another folder in which it was opened from the list, and has a tab as well.
    guest_in: ArcRwSignal<Option<Place>>,
}

impl PartialEq for Tab {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Tab {
    fn new(folder: Place, state: State) -> Self {
        thread_local!(static KEYS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });
        Self {
            key: KEYS.replace(KEYS.get() + 1),
            folder,
            id: ArcRwSignal::new(None),
            info: ArcRwSignal::new(None),
            state: ArcRwSignal::new(state),
            want: ArcRwSignal::new(None),
            news: ArcRwSignal::new(false),
            guest_in: ArcRwSignal::new(None),
        }
    }

    fn listed(info: &TerminalInfo) -> Self {
        let tab = Self::new(info.folder.clone(), listed_state(info));
        tab.id.set(Some(info.id.clone()));
        tab.info.set(Some(info.clone()));
        tab
    }

    fn started(folder: Place) -> Self {
        let tab = Self::new(folder, State::Starting);
        tab.want.set(Some(Want::New));
        tab
    }

    fn is_in(&self, place: &Place) -> bool {
        self.folder == *place || self.guest_in.with(|guest| guest.as_ref() == Some(place))
    }

    pub fn connect(&self, want: Want) {
        self.state.set(State::Starting);
        self.want.set(Some(want));
    }

    /// Connects again after a failure to load xterm.js, to the same shell if there is one.
    pub fn retry(&self) {
        let known = self.id.with_untracked(Option::is_some);
        self.connect(if known {
            Want::Return { take: false }
        } else {
            Want::New
        });
    }

    /// The name of the saved command that it is for, if any.
    pub fn command(&self) -> Option<String> {
        self.info.with(|info| info.as_ref()?.command.clone())
    }

    /// The program that runs in it, or else the shell, and a number: `zsh 1`.
    pub fn name(&self) -> String {
        let ended = self.state.with(|state| matches!(state, State::Ended(_)));
        self.info.with(|info| match info {
            Some(info) if info.command.is_some() => name(info),
            // Whatever ran last is of no interest any more.
            Some(info) if ended => numbered(SHELL, info.number),
            Some(info) => name(info),
            None => SHELL.into(),
        })
    }
}

pub fn name(info: &TerminalInfo) -> String {
    if let Some(command) = &info.command {
        return command.clone();
    }
    numbered(info.program.as_deref().unwrap_or(SHELL), info.number)
}

fn numbered(name: &str, number: u32) -> String {
    match number {
        0 => name.to_owned(),
        number => format!("{name} {number}"),
    }
}

fn listed_state(info: &TerminalInfo) -> State {
    if info.attached {
        State::Elsewhere
    } else {
        State::Free
    }
}

/// The tab that comes to the front when the one at `index` goes, of `len` before that.
fn neighbour(index: usize, len: usize) -> Option<usize> {
    if index + 1 < len {
        Some(index + 1)
    } else {
        index.checked_sub(1)
    }
}

/// What this device returns to after a reload. iPadOS discards apps in the background along
/// with their session storage, hence local storage, which all browser tabs share.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    /// The ids of the terminals this device had, to ask for them again.
    held: Vec<String>,
    /// The id of the tab in front, by folder. The empty name stands for no folder.
    front: BTreeMap<String, String>,
}

impl Saved {
    fn key(settings: &Settings) -> String {
        format!("cockpit.terminal:{}", settings.origin(&page_origin()))
    }

    fn load(settings: &Settings) -> Self {
        storage::get(&Self::key(settings))
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default()
    }

    fn update(settings: &Settings, change: impl FnOnce(&mut Self)) {
        let mut saved = Self::load(settings);
        change(&mut saved);
        if let Ok(json) = serde_json::to_string(&saved) {
            storage::set(&Self::key(settings), &json);
        }
    }

    fn hold(&mut self, id: &str) {
        self.release(id);
        self.held.push(id.to_owned());
    }

    fn release(&mut self, id: &str) {
        self.held.retain(|held| held != id);
    }

    fn keep_only(&mut self, exists: impl Fn(&str) -> bool) {
        self.held.retain(|id| exists(id));
        self.front.retain(|_, id| exists(id));
    }

    /// Never open: a reload shows the chat, and the terminals are one press away.
    fn drawer(&self) -> Drawer {
        if self.held.is_empty() {
            Drawer::Closed
        } else {
            Drawer::Minimised
        }
    }
}

pub fn drawer_at_start(settings: &Settings) -> Drawer {
    Saved::load(settings).drawer()
}

/// What this page calls itself, so that the daemon knows its dead connections from other
/// devices. The name survives a reload in the session storage. It is not there while the page
/// lives, as a duplicated browser tab gets a copy of everything in it.
fn client() -> String {
    const KEY: &str = "cockpit.client";
    thread_local!(static NAME: RefCell<Option<String>> = const { RefCell::new(None) });
    let session = || window().session_storage().ok().flatten();
    if let Some(name) = NAME.with_borrow(Clone::clone) {
        return name;
    }
    let left = session().and_then(|session| session.get_item(KEY).ok().flatten());
    let name = left.filter(|name| !name.is_empty()).unwrap_or_else(|| {
        let part = || (js_sys::Math::random() * f64::from(u32::MAX)) as u32;
        format!("{:08x}{:08x}", part(), part())
    });
    NAME.set(Some(name.clone()));
    name
}

fn keep_client_name() {
    const KEY: &str = "cockpit.client";
    let name = client();
    let session = || window().session_storage().ok().flatten();
    let forget = move || {
        if let Some(session) = session() {
            let _ = session.remove_item(KEY);
        }
    };
    forget();
    listen(&window(), "pagehide", move |_| {
        if let Some(session) = session() {
            let _ = session.set_item(KEY, &name);
        }
    });
    listen(&window(), "pageshow", move |_| forget());
}

/// What the user asked of the drawer. Done once the terminals of the Mac are known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    /// Show what there is, or start a shell if there is nothing.
    Open,
    /// Start a shell in any case.
    New,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortcut {
    New,
    Previous,
    Next,
}

/// The shell gets nothing for any of these from a terminal, and browsers leave them alone.
pub fn shortcut(event: &web_sys::KeyboardEvent) -> Option<Shortcut> {
    if !event.ctrl_key() || !event.shift_key() || event.alt_key() || event.meta_key() {
        return None;
    }
    match event.code().as_str() {
        "Backquote" => Some(Shortcut::New),
        "BracketLeft" => Some(Shortcut::Previous),
        "BracketRight" => Some(Shortcut::Next),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub struct Tabs {
    /// Of all folders, as the page keeps its shells while another folder is on screen.
    all: RwSignal<Vec<Tab>>,
    front: RwSignal<HashMap<Place, u32>>,
    request: RwSignal<Option<Request>>,
    /// The number of a terminal that is to come to the front in this folder.
    wanted: RwSignal<Option<(Place, u32)>>,
    /// The folder on screen since the free terminals were last taken.
    visited: StoredValue<Option<Place>>,
    /// Whether the terminals from before a reload have been taken back.
    restored: StoredValue<bool>,
    /// Terminals ended here. The list may still name them for a moment.
    ended: StoredValue<HashSet<String>>,
    /// Whether the terminal gets the focus when its tab comes to the front.
    pub focus: StoredValue<bool>,
    /// The tab that waits for the user to confirm that it is to be closed.
    pub closing: RwSignal<Option<Tab>>,
    pub shells: StoredValue<HashMap<u32, Rc<Shell>>, LocalStorage>,
    links: StoredValue<HashMap<u32, Link>, LocalStorage>,
}

impl Tabs {
    pub fn new() -> Self {
        keep_client_name();
        Self {
            all: RwSignal::default(),
            front: RwSignal::default(),
            request: RwSignal::new(None),
            wanted: RwSignal::new(None),
            visited: StoredValue::new(None),
            restored: StoredValue::new(false),
            ended: StoredValue::default(),
            focus: StoredValue::new(true),
            closing: RwSignal::new(None),
            shells: StoredValue::new_local(HashMap::new()),
            links: StoredValue::new_local(HashMap::new()),
        }
    }

    pub fn all(self) -> Vec<Tab> {
        self.all.get()
    }

    fn place(cockpit: Cockpit) -> Place {
        cockpit.route.with(|route| route.folder.clone())
    }

    /// The tabs of the folder on screen.
    pub fn bar(self, cockpit: Cockpit) -> Vec<Tab> {
        let place = Self::place(cockpit);
        let mut bar = self.all.get();
        bar.retain(|tab| tab.is_in(&place));
        bar
    }

    /// The tab whose screen the drawer shows.
    pub fn front(self, cockpit: Cockpit) -> Option<Tab> {
        let mut bar = self.bar(cockpit);
        let key = self
            .front
            .with(|front| front.get(&Self::place(cockpit)).copied());
        let index = bar.iter().position(|tab| Some(tab.key) == key);
        match index {
            Some(index) => Some(bar.swap_remove(index)),
            None => bar.pop(),
        }
    }

    pub fn is_front(self, cockpit: Cockpit, key: u32) -> bool {
        self.front(cockpit).is_some_and(|tab| tab.key == key)
    }

    /// Whether somebody can see what this tab prints.
    pub fn is_shown(self, cockpit: Cockpit, key: u32) -> bool {
        cockpit.drawer.get() == Drawer::Open && self.is_front(cockpit, key)
    }

    /// Like [`Self::is_shown`], and nothing lies over it.
    pub fn is_in_sight(self, cockpit: Cockpit, key: u32) -> bool {
        let is_covered = cockpit.file_open.get()
            || cockpit.changes.is_open()
            || cockpit.mac.screen_open.get()
            || cockpit.sidebar_open.get() && media(NARROW);
        self.is_shown(cockpit, key) && !is_covered
    }

    fn holds_any(self) -> bool {
        self.all
            .with(|all| all.iter().any(|tab| tab.state.with(State::is_held)))
    }

    // Links, for the page to look after.

    pub fn links(self) -> Vec<Link> {
        let links = self.links.try_with_value(|l| l.values().cloned().collect());
        links.unwrap_or_default()
    }

    /// Remembers that this page has the terminal of `tab`.
    pub fn attached(self, cockpit: Cockpit, tab: &Tab, id: &str, link: &Link) {
        tab.id.set(Some(id.to_owned()));
        tab.state.set(State::Running);
        self.links.update_value(|links| {
            links.insert(tab.key, link.clone());
        });
        self.save(cockpit, |saved| saved.hold(id));
        self.save_front(cockpit);
    }

    /// Notes that this page does not have the terminal of `tab` any more.
    pub fn detached(self, cockpit: Cockpit, tab: &Tab, state: State) {
        self.links.update_value(|links| {
            links.remove(&tab.key);
        });
        // One that is in use elsewhere may be so in another tab of this browser, which has the
        // same storage. Asking for it again does no harm.
        if let (State::Ended(_), Some(id)) = (&state, tab.id.get_untracked()) {
            self.save(cockpit, |saved| saved.release(&id));
        }
        tab.state.set(state);
    }

    /// The screen has gone, with its connection.
    pub fn dropped(self, key: u32) {
        let _ = self.links.try_update_value(|links| links.remove(&key));
        let _ = self.shells.try_update_value(|shells| shells.remove(&key));
    }

    fn save(self, cockpit: Cockpit, change: impl FnOnce(&mut Saved)) {
        cockpit
            .settings
            .with_value(|settings| Saved::update(settings, change));
    }

    fn save_front(self, cockpit: Cockpit) {
        let front = untrack(|| self.front(cockpit).and_then(|tab| tab.id.get()));
        if let Some(id) = front {
            let place = untrack(|| Self::place(cockpit)).unwrap_or_default();
            self.save(cockpit, |saved| {
                saved.front.insert(place, id);
            });
        }
    }

    /// The parameters for the daemon that tell who asks.
    pub fn caller(take: bool) -> String {
        let take = if take { "&take=true" } else { "" };
        format!("&client={}{take}", client())
    }

    // What the user does.

    /// Whether pressing something with the mouse or a finger also moves the focus into the
    /// terminal. On touch that would bring up the keyboard for somebody who only looks.
    pub fn focus_after_press(self) {
        let typing = || {
            let active = document().active_element();
            active.is_some_and(|element| matches!(element.closest(".screen"), Ok(Some(_))))
        };
        self.focus
            .set_value(!media("(pointer: coarse)") || typing());
    }

    pub fn open(self, cockpit: Cockpit) {
        self.focus.set_value(true);
        cockpit.sidebar_open.set(false);
        if self.request.get_untracked().is_none() {
            self.request.set(Some(Request::Open));
        }
        cockpit.drawer.set(Drawer::Open);
    }

    pub fn start(self, cockpit: Cockpit) {
        self.request.set(Some(Request::New));
        self.open(cockpit);
    }

    pub fn hide(self, cockpit: Cockpit) {
        self.request.set(None);
        cockpit.drawer.set(if untrack(|| self.holds_any()) {
            Drawer::Minimised
        } else {
            Drawer::Closed
        });
    }

    /// False if the shortcut means nothing now.
    pub fn run(self, cockpit: Cockpit, shortcut: Shortcut) -> bool {
        if matches!(document().query_selector("dialog[open]"), Ok(Some(_))) {
            return false;
        }
        let step = match shortcut {
            Shortcut::New => {
                self.start(cockpit);
                return true;
            }
            Shortcut::Previous => -1,
            Shortcut::Next => 1,
        };
        if cockpit.drawer.get_untracked() != Drawer::Open {
            return false;
        }
        self.focus.set_value(true);
        self.step(cockpit, step);
        true
    }

    /// Goes some tabs further, and around at the ends.
    pub fn step(self, cockpit: Cockpit, by: isize) {
        let bar = untrack(|| self.bar(cockpit));
        let front = untrack(|| self.front(cockpit));
        if let Some(index) = bar.iter().position(|tab| Some(tab) == front.as_ref()) {
            let next = (index as isize + by).rem_euclid(bar.len() as isize);
            self.select(cockpit, &bar[next as usize]);
        }
    }

    pub fn select(self, cockpit: Cockpit, tab: &Tab) {
        let place = untrack(|| Self::place(cockpit));
        self.front.update(|front| {
            front.insert(place, tab.key);
        });
        tab.news.set(false);
        if tab.state.get_untracked() == State::Free {
            tab.connect(Want::Return { take: false });
        }
        self.save_front(cockpit);
    }

    /// Shows a terminal from the list, as a guest if it belongs to another folder.
    pub fn show(self, cockpit: Cockpit, id: &str) {
        let place = untrack(|| Self::place(cockpit));
        let known = self.all.with_untracked(|all| {
            let mut all = all.iter();
            all.find(|tab| tab.id.with_untracked(|own| own.as_deref() == Some(id)))
                .cloned()
        });
        if let Some(tab) = known {
            if tab.folder != place {
                tab.guest_in.set(Some(place));
            }
            self.focus_after_press();
            self.select(cockpit, &tab);
        }
    }

    /// Shows the output of a saved command, which may have ended.
    pub fn show_command(self, cockpit: Cockpit, folder: String, command: String, id: &str) {
        let folder = Some(folder);
        let is_it = |tab: &Tab| tab.id.with_untracked(|own| own.as_deref() == Some(id));
        // Those of its earlier runs have nothing to say any more.
        let is_old = |tab: &Tab| {
            tab.folder == folder
                && untrack(|| tab.command()).as_ref() == Some(&command)
                && matches!(tab.state.get_untracked(), State::Ended(_))
        };
        self.all
            .update(|all| all.retain(|tab| is_it(tab) || !is_old(tab)));
        let known = self
            .all
            .with_untracked(|all| all.iter().find(|tab| is_it(tab)).cloned());
        let tab = known.unwrap_or_else(|| {
            let tab = Tab::new(folder.clone(), State::Free);
            tab.id.set(Some(id.to_owned()));
            tab.info.set(Some(TerminalInfo {
                id: id.to_owned(),
                folder,
                opened_at_ms: 0,
                attached: false,
                number: 0,
                program: None,
                command: Some(command),
            }));
            self.all.update(|all| all.push(tab.clone()));
            tab
        });
        self.focus_after_press();
        self.select(cockpit, &tab);
        cockpit.sidebar_open.set(false);
        cockpit.file_open.set(false);
        cockpit.changes.close();
        cockpit.brain.planning.set(false);
        cockpit.drawer.set(Drawer::Open);
    }

    /// Goes to a folder and brings its terminal with this number to the front, if that is
    /// still there.
    pub fn show_number(self, cockpit: Cockpit, folder: Place, number: u32) {
        cockpit.file_open.set(false);
        cockpit.changes.close();
        cockpit.brain.planning.set(false);
        self.wanted.set(Some((folder.clone(), number)));
        if untrack(|| Self::place(cockpit)) != folder {
            match folder {
                Some(folder) => cockpit.navigate(folder, None, false),
                None => cockpit.leave_folder(),
            }
        }
        self.open(cockpit);
        self.focus_after_press();
    }

    /// Closes a tab, after asking if that ends more than an idle shell.
    pub fn ask_to_close(self, cockpit: Cockpit, tab: &Tab) {
        let busy = match tab.state.get_untracked() {
            State::Elsewhere => true,
            State::Ended(_) => false,
            _ => tab.info.with_untracked(|info| {
                info.as_ref()
                    .is_some_and(|info| info.program.is_some() || info.command.is_some())
            }),
        };
        if busy {
            self.closing.set(Some(tab.clone()));
        } else {
            self.close(cockpit, tab);
        }
    }

    /// Ends the shell of a tab, and removes the tab.
    pub fn close(self, cockpit: Cockpit, tab: &Tab) {
        let id = tab.id.get_untracked();
        let shell = self
            .shells
            .with_value(|shells| shells.get(&tab.key).cloned());
        match (tab.state.get_untracked(), shell, &id) {
            (State::Ended(_), ..) => {}
            (state, Some(shell), _) if state.is_held() => shell.end(),
            (_, _, Some(id)) => cockpit.terminals.end(cockpit, id.clone()),
            _ => {}
        }
        if let Some(id) = id {
            self.save(cockpit, |saved| saved.release(&id));
            self.ended.update_value(|ended| {
                ended.insert(id);
            });
        }
        self.remove(cockpit, tab);
    }

    /// Removes the tab of a terminal that was ended from the list.
    pub fn close_ended(self, cockpit: Cockpit, id: &str) {
        let known = self.all.try_with_untracked(|all| {
            let mut all = all.iter();
            all.find(|tab| tab.id.with_untracked(|own| own.as_deref() == Some(id)))
                .cloned()
        });
        if let Some(tab) = known.flatten() {
            self.save(cockpit, |saved| saved.release(id));
            self.remove(cockpit, &tab);
        }
    }

    /// Ending it has failed, so its tab has to come back.
    pub fn not_ended(self, id: &str) {
        self.ended.update_value(|ended| {
            ended.remove(id);
        });
    }

    fn remove(self, cockpit: Cockpit, tab: &Tab) {
        let bar = untrack(|| self.bar(cockpit));
        let was_front = untrack(|| self.is_front(cockpit, tab.key));
        let next = bar
            .iter()
            .position(|other| other == tab)
            .and_then(|index| neighbour(index, bar.len()))
            .map(|index| bar[index].clone());
        self.all.update(|all| all.retain(|other| other != tab));
        if bar == [tab.clone()] {
            // Shells of other folders that this page has must stay with it.
            self.hide(cockpit);
        } else if let Some(next) = next.filter(|_| was_front) {
            self.select(cockpit, &next);
        }
    }

    /// Replaces a tab whose shell has ended by one with a new shell.
    pub fn restart(self, cockpit: Cockpit, old: &Tab) {
        if self.is_full(cockpit) {
            return cockpit.terminals.show();
        }
        let tab = Tab::started(old.folder.clone());
        tab.guest_in.set(old.guest_in.get_untracked());
        self.focus_after_press();
        self.all.update(|all| {
            if let Some(place) = all.iter_mut().find(|other| *other == old) {
                *place = tab.clone();
            }
        });
        self.select(cockpit, &tab);
    }

    pub fn is_full(self, cockpit: Cockpit) -> bool {
        cockpit.terminals.count() >= MAX_TERMINALS
    }

    // What the daemon's list says.

    /// To be run whenever the list, the folder, the drawer or `request` has changed.
    pub fn follow(self, cockpit: Cockpit) {
        let place = Self::place(cockpit);
        let open = cockpit.drawer.get() == Drawer::Open;
        let request = self.request.get();
        let wanted = self.wanted.get();
        let Some(list) = cockpit.terminals.list() else {
            return;
        };
        untrack(|| {
            self.sync(cockpit, &list);
            if !open {
                self.visited.set_value(None);
                return;
            }
            if self.visited.get_value().as_ref() != Some(&place) {
                self.visited.set_value(Some(place.clone()));
                self.take_free(cockpit);
            }
            if let Some((_, number)) = wanted.filter(|(folder, _)| *folder == place) {
                self.wanted.set(None);
                let bar = self.bar(cockpit);
                let is_it = |tab: &&Tab| {
                    tab.folder == place
                        && (tab.info).with(|i| i.as_ref().is_some_and(|i| i.number == number))
                };
                if let Some(tab) = bar.iter().find(is_it) {
                    self.select(cockpit, tab);
                }
            }
            if let Some(request) = request {
                self.request.set(None);
                if request == Request::New || self.bar(cockpit).is_empty() {
                    if list.len() >= MAX_TERMINALS {
                        cockpit.terminals.show();
                    } else {
                        let tab = Tab::started(place);
                        self.all.update(|all| all.push(tab.clone()));
                        self.select(cockpit, &tab);
                    }
                }
            }
        });
    }

    fn sync(self, cockpit: Cockpit, list: &[TerminalInfo]) {
        let first = !self.restored.get_value();
        let saved = cockpit.settings.with_value(Saved::load);
        let find = |id: &str| list.iter().find(|info| info.id == id);
        let mut all = self.all.get();
        let before = all.len();
        all.retain(|tab| {
            let Some(id) = tab.id.get() else { return true };
            let Some(info) = find(&id) else {
                // The connection of one that this page has tells more.
                return !matches!(tab.state.get(), State::Free | State::Elsewhere);
            };
            if tab.info.with(|known| known.as_ref() != Some(info)) {
                tab.info.set(Some(info.clone()));
            }
            let state = tab.state.get();
            if matches!(state, State::Free | State::Elsewhere) && state != listed_state(info) {
                tab.state.set(listed_state(info));
            }
            true
        });
        let mut changed = all.len() != before;
        for info in list {
            let known = all
                .iter()
                .any(|tab| tab.id.with(|id| id.as_ref() == Some(&info.id)));
            if known || self.ended.with_value(|ended| ended.contains(&info.id)) {
                continue;
            }
            let tab = Tab::listed(info);
            let place = info.folder.clone();
            if saved.front.get(place.as_deref().unwrap_or_default()) == Some(&info.id) {
                self.front.update(|front| {
                    front.entry(place).or_insert(tab.key);
                });
            }
            all.push(tab);
            changed = true;
        }
        if changed {
            self.all.set(all);
        }
        if first {
            self.save(cockpit, |saved| saved.keep_only(|id| find(id).is_some()));
            let nothing_left = saved.held.iter().all(|id| find(id).is_none());
            if nothing_left && cockpit.drawer.get() == Drawer::Minimised {
                cockpit.drawer.set(Drawer::Closed);
            }
        }
    }

    /// Connects to the free terminals of the folder on screen. The first time, also to those
    /// of any folder that this device had before.
    fn take_free(self, cockpit: Cockpit) {
        let mut take = self.bar(cockpit);
        take.retain(|tab| tab.state.get() == State::Free);
        if !self.restored.get_value() {
            self.restored.set_value(true);
            let saved = cockpit.settings.with_value(Saved::load);
            for tab in self.all.get() {
                let ours = tab
                    .id
                    .with(|id| id.as_ref().is_some_and(|id| saved.held.contains(id)));
                // One that is in use may be so by a connection from before the reload.
                if ours && !tab.state.get().is_held() && !take.contains(&tab) {
                    take.push(tab);
                }
            }
        }
        for tab in take {
            tab.connect(Want::Return { take: false });
        }
        // From now on, a terminal opened elsewhere does not come to the front by itself.
        if let Some(tab) = self.front(cockpit) {
            self.select(cockpit, &tab);
        }
    }

    /// The drawer has been closed. Next time it starts from what the daemon says.
    pub fn clear(self) {
        let _ = self.all.try_set(Vec::new());
        let _ = self.front.try_set(HashMap::new());
        let _ = self.visited.try_update_value(|visited| *visited = None);
        let _ = self.closing.try_set(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let mut info = TerminalInfo {
            id: "x".into(),
            folder: None,
            opened_at_ms: 0,
            attached: false,
            number: 2,
            program: None,
            command: None,
        };
        assert_eq!(name(&info), "zsh 2");
        info.program = Some("vim".into());
        assert_eq!(name(&info), "vim 2");
        info.number = 0;
        assert_eq!(name(&info), "vim");
    }

    #[test]
    fn the_next_tab_takes_the_place_of_a_closed_one() {
        assert_eq!(neighbour(0, 3), Some(1));
        assert_eq!(neighbour(1, 3), Some(2));
        assert_eq!(neighbour(2, 3), Some(1));
        assert_eq!(neighbour(0, 1), None);
    }

    #[test]
    fn what_a_device_returns_to() {
        // Written by a version that had a single terminal.
        let mut saved: Saved =
            serde_json::from_str(r#"{"id":"a","folder":"app","open":true}"#).unwrap();
        assert_eq!(saved.drawer(), Drawer::Closed);
        saved.hold("a");
        saved.hold("b");
        saved.hold("a");
        assert_eq!(saved.held, ["b", "a"]);
        assert_eq!(saved.drawer(), Drawer::Minimised);
        saved.front.insert("app".into(), "a".into());
        saved.keep_only(|id| id == "b");
        assert_eq!(saved.held, ["b"]);
        assert!(saved.front.is_empty());
        saved.release("b");
        assert_eq!(saved.drawer(), Drawer::Closed);
    }
}
