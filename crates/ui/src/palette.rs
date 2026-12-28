//! Quick open: files of the project on screen, chats of all projects and actions, by a few
//! letters of their names.

mod actions;
mod fuzzy;

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{Agent, SessionSummary};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;

use crate::agent::AgentMark;
use crate::api::{self, REQUEST_TIMEOUT_MS};
use crate::changes::folder_on_screen;
use crate::dom::{listen, now_ms, show_modal, sleep, storage};
use crate::files::Files;
use crate::filetypes::TypeIcon;
use crate::icons::{Glyph, Icon};
use crate::library::library;
use crate::panel::use_side;
use crate::route::encode;
use crate::state::{Cockpit, use_cockpit};
use crate::textsearch::TextSearch;
use actions::{ACTIONS, Action, Doors};
use fuzzy::{has_words, score};

const LIST: &str = "palette-list";
const RECENT_KEY: &str = "cockpit.recent";
const MAX_RECENT: usize = 40;
const ROWS: usize = 50;
/// Of each kind while nothing is typed, after what was used last.
const FIRST: usize = 8;
const PAUSE_MS: u32 = 60;
/// The chats of all projects are asked for again after this long.
const CHATS_MS: u64 = 60_000;

/// Whether the palette is open.
#[derive(Clone, Copy)]
pub struct Door(RwSignal<bool>);

impl Door {
    pub fn new() -> Self {
        Self(RwSignal::new(false))
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Chat {
    folder: String,
    id: String,
    title: String,
    agent: Agent,
    at_ms: u64,
}

impl Chat {
    fn new(folder: &str, summary: SessionSummary) -> Self {
        Self {
            folder: folder.to_owned(),
            id: summary.session_id,
            title: summary.title,
            agent: summary.agent,
            at_ms: summary.updated_at_ms,
        }
    }
}

#[derive(Clone)]
enum Go {
    /// Relative to the project on screen.
    File(String),
    Chat(Chat),
    Action(&'static Action),
}

#[derive(Clone)]
struct Item {
    /// Also how it is remembered.
    key: String,
    go: Go,
    marks: Vec<u32>,
    /// In `marks`, where the path of a file matched and not only its name.
    in_path: bool,
}

/// What was typed, taken apart.
#[derive(Debug, PartialEq)]
struct Wanted {
    only_actions: bool,
    words: String,
    line: Option<usize>,
}

impl Wanted {
    fn parse(text: &str) -> Self {
        let text = text.trim();
        if let Some(words) = text.strip_prefix('>') {
            return Self {
                only_actions: true,
                words: words.trim().to_owned(),
                line: None,
            };
        }
        // `file:12`, `file:12:3`, and `file:` before the number is typed.
        let mut words = text;
        let mut line = None;
        while let Some((before, number)) = words.rsplit_once(':') {
            if !number.chars().all(|c| c.is_ascii_digit()) {
                break;
            }
            line = number.parse().ok().or(line);
            words = before;
        }
        Self {
            only_actions: false,
            words: words.trim_start_matches("./").to_owned(),
            line: line.filter(|line| *line > 0),
        }
    }
}

fn file_key(folder: &str, path: &str) -> String {
    format!("f\n{folder}\n{path}")
}

fn chat_key(folder: &str, id: &str) -> String {
    format!("c\n{folder}\n{id}")
}

fn remembered() -> Vec<String> {
    let stored = storage::get(RECENT_KEY);
    let stored = stored.and_then(|json| serde_json::from_str(&json).ok());
    stored.unwrap_or_default()
}

/// Puts it first among what was used last.
fn remember(key: String) {
    let mut recent = remembered();
    recent.retain(|other| *other != key);
    recent.insert(0, key);
    recent.truncate(MAX_RECENT);
    if let Ok(json) = serde_json::to_string(&recent) {
        storage::set(RECENT_KEY, &json);
    }
}

fn file_item(folder: &str, path: &str) -> Item {
    Item {
        key: file_key(folder, path),
        go: Go::File(path.to_owned()),
        marks: Vec::new(),
        in_path: false,
    }
}

fn chat_item(chat: &Chat) -> Item {
    Item {
        key: chat_key(&chat.folder, &chat.id),
        go: Go::Chat(chat.clone()),
        marks: Vec::new(),
        in_path: false,
    }
}

fn action_item(action: &'static Action) -> Item {
    Item {
        key: format!("a\n{}", action.name),
        go: Go::Action(action),
        marks: Vec::new(),
        in_path: false,
    }
}

/// The item with its marks, and how well it fits.
fn rated(mut item: Item, words: &str) -> Option<(i32, Item)> {
    // Below the same match in a name itself.
    const ELSEWHERE: i32 = 35;
    // Not to be seen in the name, so only for the beginnings of whole words.
    let loose = |text: &str| has_words(text, words).then(|| (80 - ELSEWHERE, Vec::new()));
    let (points, marks) = match &item.go {
        Go::File(path) => {
            let name = path.rsplit('/').next().unwrap_or_default();
            let in_name = score(name, words);
            item.in_path = in_name.is_none();
            in_name.or_else(|| score(path, words).map(|(n, marks)| (n - ELSEWHERE, marks)))?
        }
        Go::Chat(chat) => score(&chat.title, words)
            .or_else(|| loose(&format!("{} {}", chat.title, chat.folder)))?,
        Go::Action(action) => score(action.name, words)
            .or_else(|| loose(&format!("{} {}", action.name, action.also)))?,
    };
    item.marks = marks;
    Some((points, item))
}

/// The best first. What was used lately wins over what fits a little better.
fn arrange(items: Vec<Item>, words: &str, recent: &[String]) -> Vec<Item> {
    let place = |item: &Item| recent.iter().position(|key| *key == item.key);
    let mut rows: Vec<(i32, Item)> = if words.trim().is_empty() {
        let last = |item: &Item| place(item).map_or(i32::MIN, |at| -(at as i32));
        items.into_iter().map(|item| (last(&item), item)).collect()
    } else {
        let rated = items.into_iter().filter_map(|item| rated(item, words));
        let bonus = |item: &Item| place(item).map_or(0, |at| 15 - at.min(12) as i32);
        rated
            .map(|(points, item)| (points + bonus(&item), item))
            .collect()
    };
    rows.sort_by_key(|(points, _)| std::cmp::Reverse(*points));
    rows.truncate(ROWS);
    rows.into_iter().map(|(_, item)| item).collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shortcut {
    Palette,
    Search,
}

fn has_focus_in(selector: &str) -> bool {
    document()
        .active_element()
        .is_some_and(|e| e.closest(selector).is_ok_and(|found| found.is_some()))
}

/// Command works everywhere. Control has a meaning of its own in terminals and editors, and
/// on Apple devices in every field for text.
fn shortcut(event: &web_sys::KeyboardEvent) -> Option<Shortcut> {
    let is_plain = !event.alt_key() && event.meta_key() != event.ctrl_key();
    if !is_plain || event.is_composing() || event.default_prevented() {
        return None;
    }
    let shortcut = match (event.key().to_lowercase().as_str(), event.shift_key()) {
        ("p" | "k", false) => Shortcut::Palette,
        ("f", true) => Shortcut::Search,
        _ => return None,
    };
    let platform = window().navigator().platform().unwrap_or_default();
    let is_apple = platform.starts_with("Mac") || platform.starts_with("iP");
    let is_taken = event.ctrl_key()
        && (has_focus_in(".xterm, .cm-editor")
            || is_apple
                && shortcut == Shortcut::Palette
                && has_focus_in("input, textarea, [contenteditable]"));
    (!is_taken && !is_there(".mac-screen")).then_some(shortcut)
}

fn is_there(selector: &str) -> bool {
    let found = document().query_selector(selector);
    found.is_ok_and(|found| found.is_some())
}

/// In the top bar, where there is room for it.
#[component]
pub fn PaletteButton() -> impl IntoView {
    let Door(open) = expect_context();
    view! {
        <button type="button" class="icon-button palette-button" aria-label="Go to a file, chat or action" title="Go to a file, chat or action (\u{2318}P or Ctrl P)" aria-haspopup="dialog" on:click=move |_| open.set(true)>
            <Icon glyph=Glyph::Search />
        </button>
    }
}

/// Above the chats, for screens whose top bar has no room.
#[component]
pub fn PaletteRow() -> impl IntoView {
    let Door(open) = expect_context();
    view! {
        <button type="button" class="foot-button search-chats palette-row" aria-haspopup="dialog" on:click=move |_| open.set(true)>
            <Icon glyph=Glyph::Search /><span>"Go to a file, chat or action"</span>
        </button>
    }
}

/// What the palette knows, and what it does with it.
#[derive(Clone, Copy)]
struct Quick {
    cockpit: Cockpit,
    doors: Doors,
    text: RwSignal<String>,
    files: RwSignal<Vec<String>>,
    /// Whether the files for the present text are still on their way.
    pending: RwSignal<bool>,
    asked: StoredValue<u32>,
    chats: RwSignal<Vec<Chat>>,
    chats_at: StoredValue<u64>,
    recent: RwSignal<Vec<String>>,
}

impl Quick {
    fn ask_files(self, folder: String, words: String) {
        self.asked.update_value(|n| *n += 1);
        let ask = self.asked.get_value();
        self.pending.set(true);
        spawn_local(async move {
            if !words.is_empty() {
                sleep(PAUSE_MS).await;
            }
            if self.asked.try_get_value() != Some(ask) {
                return;
            }
            let Some(settings) = self.cockpit.settings.try_get_value() else {
                return;
            };
            // The Mac looks for the letters in their order, wherever they stand.
            let letters: String = words.split_whitespace().collect();
            let found = api::mentioned_files(&settings, &folder, &letters).await;
            if self.asked.try_get_value() != Some(ask) {
                return;
            }
            // Without them there are still chats and actions.
            let found = found.unwrap_or_default().into_iter();
            let paths = found.map(|found| found.path);
            self.files
                .set(paths.filter(|path| !path.ends_with('/')).collect());
            self.pending.set(false);
        });
    }

    /// One project after the other, so that the files need not wait for all of them.
    fn load_chats(self) {
        if now_ms().saturating_sub(self.chats_at.get_value()) < CHATS_MS {
            return;
        }
        // Right after a start they are not known yet.
        let Some(folders) = (self.cockpit.folders).with_untracked(|f| f.value.clone()) else {
            return;
        };
        self.chats_at.set_value(now_ms());
        let has_codex = untrack(|| self.cockpit.has_codex());
        spawn_local(async move {
            let mut all = Vec::new();
            let mut has_failed = false;
            for folder in folders {
                for agent in ["claude", "codex"] {
                    let is_codex = agent == "codex";
                    if folder.missing || is_codex && !(has_codex && folder.trusted) {
                        continue;
                    }
                    let Some(settings) = self.cockpit.settings.try_get_value() else {
                        return;
                    };
                    let name = encode(&folder.name);
                    let path = format!("/api/folders/{name}/library?agent={agent}&archived=false");
                    let list = api::exchange::<Vec<SessionSummary>>(
                        &settings,
                        "GET",
                        &path,
                        None,
                        REQUEST_TIMEOUT_MS,
                    );
                    let list = list.await;
                    has_failed |= list.is_err();
                    let list = list.unwrap_or_default().into_iter();
                    let list = list.filter(|chat| !chat.in_task);
                    all.extend(list.map(|chat| Chat::new(&folder.name, chat)));
                    let known: Vec<Chat> = all.clone();
                    // Those from the last time stay until all are here.
                    if self.chats.try_with_untracked(Vec::len).unwrap_or(0) < known.len() {
                        self.chats.try_set(known);
                    }
                }
            }
            if has_failed {
                // What is known from before stays, and the next time asks again.
                self.chats_at.try_set_value(0);
            } else {
                self.chats.try_set(all);
            }
        });
    }

    /// Tracks them. The latest first, and each once.
    fn all_chats(self) -> Vec<Chat> {
        let folder = self.cockpit.route.with(|route| route.folder.clone());
        let mut chats = self.chats.get();
        self.cockpit.sessions.with(|sessions| {
            let own = sessions.value.iter().flatten().filter(|chat| !chat.in_task);
            for chat in own {
                if let Some(folder) = &folder
                    && !chats.iter().any(|known| known.id == chat.session_id)
                {
                    chats.push(Chat::new(folder, chat.clone()));
                }
            }
        });
        chats.sort_by_key(|chat| std::cmp::Reverse(chat.at_ms));
        chats
    }

    /// Tracks all that is in it.
    fn rows(self) -> Vec<Item> {
        let wanted = Wanted::parse(&self.text.get());
        let is_empty = wanted.words.trim().is_empty();
        let recent = self.recent.get();
        let actions = ACTIONS.iter().filter(|action| action.is_there(self.doors));
        let actions = actions.map(action_item);
        if wanted.only_actions {
            return arrange(actions.collect(), &wanted.words, &recent);
        }
        let mut items = Vec::new();
        if let Some(folder) = folder_on_screen(self.cockpit) {
            let mut paths = self.files.get();
            if is_empty {
                // Also those that have not changed for long.
                let start = file_key(&folder, "");
                let used = recent.iter().filter_map(|key| key.strip_prefix(&start));
                let used: Vec<_> = used.map(str::to_owned).collect();
                paths.retain(|path| !used.contains(path));
                paths.truncate(FIRST);
                paths.splice(0..0, used);
            }
            items.extend(paths.iter().map(|path| file_item(&folder, path)));
        }
        if wanted.line.is_none() {
            let mut fresh = 0;
            let chats = self.all_chats().into_iter().map(|chat| chat_item(&chat));
            items.extend(chats.filter(|chat| {
                let is_used = recent.contains(&chat.key);
                fresh += usize::from(!is_used);
                !is_empty || is_used || fresh <= FIRST
            }));
            items.extend(actions);
        }
        if is_empty {
            // What is on screen now needs no way there.
            let shown = self.shown();
            items.retain(|item| !shown.contains(&item.key));
        }
        arrange(items, &wanted.words, &recent)
    }

    fn shown(self) -> Vec<String> {
        let files: Files = expect_context();
        let route = self.cockpit.route.get();
        let chat = route.folder.as_ref().zip(route.session.as_ref());
        let chat = chat.map(|(folder, id)| chat_key(folder, id));
        self.file_key(files.alone())
            .into_iter()
            .chain(chat)
            .collect()
    }

    /// Of a file on screen, if it is in the project. Tracks the folder.
    fn file_key(self, path: Option<String>) -> Option<String> {
        let folder = folder_on_screen(self.cockpit)?;
        let root = self.cockpit.folder_path(&folder)?;
        let path = path?;
        let inside = path.strip_prefix(&root)?.strip_prefix('/')?;
        Some(file_key(&folder, inside))
    }
}

#[component]
pub fn Palette() -> impl IntoView {
    let cockpit = use_cockpit();
    let side = use_side();
    let files: Files = expect_context();
    let search: TextSearch = expect_context();
    let Door(open) = expect_context();
    let quick = Quick {
        cockpit,
        doors: Doors {
            cockpit,
            library: library(),
            search,
        },
        text: RwSignal::default(),
        files: RwSignal::default(),
        pending: RwSignal::new(false),
        asked: StoredValue::new(0),
        chats: RwSignal::default(),
        chats_at: StoredValue::new(0),
        recent: RwSignal::default(),
    };
    let text = quick.text;
    let dialog = NodeRef::<html::Dialog>::new();
    let field = NodeRef::<html::Input>::new();

    // Whatever opens a file or a chat, it counts as used.
    Effect::new(move || {
        if let Some(key) = quick.file_key(files.alone()) {
            remember(key);
        }
    });
    let chat = Memo::new(move |_| {
        let route = cockpit.route.get();
        Some(chat_key(&route.folder?, &route.session?))
    });
    Effect::new(move || {
        if let Some(key) = chat.get() {
            remember(key);
        }
    });

    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if !open.get() {
            if dialog.open() {
                dialog.close();
            }
        } else if !dialog.open() {
            text.set(String::new());
            quick.recent.set(remembered());
            show_modal(&dialog);
            if let Some(field) = field.get_untracked() {
                let _ = field.focus();
            }
        }
    });
    let has_folders = Memo::new(move |_| cockpit.folders.with(|f| f.value.is_some()));
    Effect::new(move || {
        if open.get() && has_folders.get() {
            quick.load_chats();
        }
    });
    let asks = Memo::new(move |_| {
        let wanted = Wanted::parse(&text.get());
        let folder = folder_on_screen(cockpit).filter(|_| open.get() && !wanted.only_actions)?;
        Some((folder, wanted.words))
    });
    Effect::new(move |before: Option<Option<String>>| {
        let Some((folder, words)) = asks.get() else {
            quick.asked.update_value(|n| *n += 1);
            quick.pending.set(false);
            return before.flatten();
        };
        if before.flatten().as_ref() != Some(&folder) {
            quick.files.set(Vec::new());
        }
        quick.ask_files(folder.clone(), words);
        Some(folder)
    });

    let rows = Memo::new_with_compare(
        move |_| if open.get() { quick.rows() } else { Vec::new() },
        |_, _| true,
    );
    // The row that was gone to with the arrows, or else the first one.
    let chosen = RwSignal::new(None::<String>);
    Effect::new(move || {
        text.track();
        chosen.set(None);
        if let Ok(Some(list)) = document().query_selector(&format!("#{LIST}")) {
            list.set_scroll_top(0);
        }
    });
    let active = Memo::new(move |_| {
        rows.with(|rows| {
            let at = chosen.with(|key| rows.iter().position(|row| Some(&row.key) == key.as_ref()));
            at.unwrap_or(0)
        })
    });

    let take = move |item: Item| {
        let line = untrack(|| Wanted::parse(&text.get())).line;
        // The focus goes back first, to where the next one can give it back.
        if let Some(dialog) = dialog.get_untracked() {
            dialog.close();
        }
        open.set(false);
        match item.go {
            Go::File(path) => {
                let folder = untrack(|| folder_on_screen(cockpit));
                let root = folder.and_then(|folder| untrack(|| cockpit.folder_path(&folder)));
                if let Some(root) = root {
                    cockpit.changes.close();
                    files.open_at(format!("{root}/{path}"), line);
                }
            }
            Go::Chat(chat) => {
                cockpit.sidebar_open.set(false);
                if untrack(|| side.is_covering()) {
                    side.close();
                }
                cockpit.changes.close();
                cockpit.navigate(chat.folder, Some(chat.id), false);
            }
            Go::Action(action) => {
                remember(item.key);
                action.run(quick.doors);
            }
        }
    };
    let take_active = move || {
        let item = rows.with_untracked(|rows| rows.get(active.get_untracked()).cloned());
        if let Some(item) = item {
            take(item);
        }
    };
    // Enter was pressed before the files were there.
    let hurried = StoredValue::new(false);
    Effect::new(move || {
        if !quick.pending.get() && hurried.get_value() {
            hurried.set_value(false);
            if open.get_untracked() {
                take_active();
            }
        }
    });
    let step = move |by: i64| {
        let count = rows.with_untracked(Vec::len) as i64;
        if count == 0 {
            return;
        }
        let at = (active.get_untracked() as i64 + by).rem_euclid(count) as usize;
        chosen.set(rows.with_untracked(|rows| rows.get(at).map(|row| row.key.clone())));
        let row = document().get_element_by_id(&format!("{LIST}-{at}"));
        if let Some(row) = row.and_then(|row| row.dyn_into::<HtmlElement>().ok()) {
            let options = web_sys::ScrollIntoViewOptions::new();
            options.set_block(web_sys::ScrollLogicalPosition::Nearest);
            row.scroll_into_view_with_scroll_into_view_options(&options);
        }
    };
    let on_key = move |event: ev::KeyboardEvent| {
        if event.is_composing() {
            return;
        }
        match event.key().as_str() {
            // The browser closes it, and nothing behind it.
            "Escape" => return event.stop_propagation(),
            "ArrowDown" => step(1),
            "ArrowUp" => step(-1),
            "Enter" if quick.pending.get_untracked() => hurried.set_value(true),
            "Enter" => take_active(),
            _ => return,
        }
        event.prevent_default();
    };

    listen(&window(), "keydown", move |event| {
        let event: web_sys::KeyboardEvent = event.unchecked_into();
        let Some(shortcut) = shortcut(&event) else {
            return;
        };
        // Also where there is nothing to do, as the browser would print the page.
        event.prevent_default();
        let is_open = open.get_untracked();
        if event.repeat() || !is_open && is_there("dialog[open]") {
            return;
        }
        match shortcut {
            Shortcut::Palette => open.set(!is_open),
            Shortcut::Search => {
                if let Some(dialog) = dialog.get_untracked().filter(|_| is_open) {
                    dialog.close();
                }
                open.set(false);
                search.show();
            }
        }
    });

    let nothing = move || {
        let is_waiting = quick.pending.get();
        rows.with(Vec::is_empty).then_some(match is_waiting {
            true => "Searching\u{2026}",
            false => "Nothing matches.",
        })
    };
    view! {
        <dialog
            class="dialog palette"
            node_ref=dialog
            aria-label="Go to a file, chat or action"
            on:close=move |_| { hurried.set_value(false); open.set(false) }
            on:keydown=on_key
            on:click=move |event| {
                // Beside it, as it fills the dialog.
                let target = event.target().and_then(|t| t.dyn_into::<web_sys::Element>().ok());
                if target.is_some_and(|target| target.matches("dialog").unwrap_or(false)) {
                    open.set(false);
                }
            }
        >
            <div class="palette-field">
                <Icon glyph=Glyph::Search />
                <input
                    node_ref=field
                    type="text"
                    role="combobox"
                    aria-expanded="true"
                    aria-controls=LIST
                    aria-activedescendant=move || format!("{LIST}-{}", active.get())
                    aria-label="Go to a file, chat or action"
                    placeholder="File, chat or action. > for actions only"
                    autocomplete="off"
                    autocapitalize="off"
                    spellcheck="false"
                    enterkeyhint="go"
                    maxlength="200"
                    prop:value=text
                    on:input=move |event| {
                        // An Enter from before was for another text.
                        hurried.set_value(false);
                        text.set(event_target_value(&event));
                    }
                />
                <button type="button" class="icon-button" aria-label="Close" title="Close (Esc)" on:click=move |_| open.set(false)>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <div class="palette-list" id=LIST role="listbox" aria-label="Matches">
                {move || rows.get().into_iter().enumerate().map(|(at, item)| {
                    let row = item.clone();
                    view! {
                        <div
                            class="mention-row"
                            id=format!("{LIST}-{at}")
                            role="option"
                            aria-selected=move || (active.get() == at).to_string()
                            // The field keeps the focus.
                            on:mousedown=|event| event.prevent_default()
                            on:click=move |_| take(item.clone())
                        >
                            <Row item=row />
                        </div>
                    }
                }).collect_view()}
                {move || nothing().map(|text| view! { <p class="mention-none" role="status">{text}</p> })}
            </div>
        </dialog>
    }
}

/// A text with the characters that matched marked, beginning with the one at `from`.
fn marked(text: &str, from: usize, marks: &[u32]) -> impl IntoView + use<> {
    let mut pieces: Vec<(bool, String)> = Vec::new();
    for (at, c) in text.chars().enumerate() {
        let is_marked = marks.contains(&((from + at) as u32));
        match pieces.last_mut() {
            Some((was_marked, piece)) if *was_marked == is_marked => piece.push(c),
            _ => pieces.push((is_marked, c.to_string())),
        }
    }
    let pieces = pieces
        .into_iter()
        .map(|(is_marked, piece)| match is_marked {
            true => view! { <mark>{piece}</mark> }.into_any(),
            false => piece.into_any(),
        });
    pieces.collect_view()
}

#[component]
fn Row(item: Item) -> impl IntoView {
    let Item {
        go, marks, in_path, ..
    } = item;
    match go {
        Go::File(path) => {
            let (parents, name) = path.rsplit_once('/').unwrap_or(("", &path));
            let start = path.chars().count() - name.chars().count();
            let (in_name, in_parents) = match in_path {
                true => (start, &marks[..]),
                false => (0, &[][..]),
            };
            view! {
                <TypeIcon name=name.to_owned() is_folder=false />
                <span class="mention-name">{marked(name, in_name, &marks)}</span>
                <span class="mention-folder"><bdi>{marked(parents, 0, in_parents)}</bdi></span>
            }
            .into_any()
        }
        Go::Chat(chat) => view! {
            <span class="palette-mark"><AgentMark agent=chat.agent /></span>
            <span class="mention-name">{marked(&chat.title, 0, &marks)}</span>
            <span class="mention-folder"><bdi>{chat.folder}</bdi></span>
        }
        .into_any(),
        Go::Action(action) => view! {
            <Icon glyph=action.glyph />
            <span class="mention-name">{marked(action.name, 0, &marks)}</span>
        }
        .into_any(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_typed() {
        let parse = |text| {
            let wanted = Wanted::parse(text);
            (wanted.only_actions, wanted.words, wanted.line)
        };
        assert_eq!(parse(" cart.rs "), (false, "cart.rs".into(), None));
        assert_eq!(parse("cart.rs:12"), (false, "cart.rs".into(), Some(12)));
        assert_eq!(parse("cart.rs:12:3"), (false, "cart.rs".into(), Some(12)));
        assert_eq!(parse("./cart.rs:"), (false, "cart.rs".into(), None));
        assert_eq!(parse("a:b"), (false, "a:b".into(), None));
        assert_eq!(parse("a:0"), (false, "a".into(), None));
        assert_eq!(parse("> new"), (true, "new".into(), None));
    }

    fn names(items: Vec<Item>) -> Vec<String> {
        let name = |item: Item| match item.go {
            Go::File(path) => path,
            Go::Chat(chat) => chat.title,
            Go::Action(action) => action.name.to_owned(),
        };
        items.into_iter().map(name).collect()
    }

    fn items() -> Vec<Item> {
        let chat = |title: &str| {
            chat_item(&Chat {
                folder: "shop".into(),
                id: title.into(),
                title: title.into(),
                agent: Agent::Claude,
                at_ms: 0,
            })
        };
        let mut items: Vec<_> = ["src/cart.rs", "cart/view.rs", "src/discount.rs"]
            .map(|path| file_item("shop", path))
            .into();
        items.extend([chat("Fix the cart"), chat("Release notes")]);
        items.extend(ACTIONS.iter().map(action_item));
        items
    }

    #[test]
    fn best_and_recent_first() {
        assert_eq!(
            names(arrange(items(), "cart", &[])),
            ["src/cart.rs", "Fix the cart", "cart/view.rs"]
        );
        let recent = [file_key("shop", "src/discount.rs"), "a\nSettings".into()];
        let first = names(arrange(items(), "", &recent));
        assert_eq!(first[..3], ["src/discount.rs", "Settings", "src/cart.rs"]);
        // By the project of a chat, and by other words for an action.
        assert_eq!(
            names(arrange(items(), "shop release", &[])),
            ["Release notes"]
        );
        assert_eq!(
            names(arrange(items(), "theme", &[]))[0],
            "Switch between light and dark"
        );
    }

    #[test]
    fn actions_differ() {
        for (at, action) in ACTIONS.iter().enumerate() {
            assert!(ACTIONS[..at].iter().all(|other| other.name != action.name));
        }
    }
}
