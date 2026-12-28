//! Completion at the start of the prompt. Selection edits the draft, never sends it.
use crate::{api, chat::Chat, mention::fit, panel::Setup, route::encode, state::use_cockpit};
use leptos::{ev, html, prelude::*};
use std::collections::BTreeMap;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

type Rows = Vec<(String, String)>;

// Settings shortcuts are handled in the composer. Selecting one only fills in
// the draft, just like a skill. Submitting it opens the existing control.
const SETTINGS: &[(&str, &str, &str)] = &[
    ("model", "Choose a model", "model"),
    ("effort", "Choose reasoning effort", "effort"),
    ("fast", "Show Fast mode settings", "fast"),
    ("plan", "Show plan mode settings", "plan"),
    ("status", "Show usage limits", "limits"),
    ("usage", "Show usage limits", "limits"),
];

/// These work only as the first word, so they are not offered further on.
const FIRST_ONLY: &[&str] = &["clear", "compact", "context", "cost", "diff"];

fn setting(text: &str) -> Option<&'static str> {
    let name = text.trim().strip_prefix('/')?;
    SETTINGS
        .iter()
        .find(|(key, _, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, _, section)| *section)
}

/// What is typed after the `/` of the last word, and whether that is the first word too.
fn query(draft: &str) -> Option<(&str, bool)> {
    let word = draft.rsplit(char::is_whitespace).next()?;
    let is_first = draft.trim_start().len() == word.len();
    Some((word.strip_prefix('/')?, is_first))
}

/// How well a name fits. `docx` also finds `office:docx`.
fn rank(name: &str, query: &str) -> Option<u8> {
    let name = name.to_lowercase();
    let short = name.rsplit(':').next().unwrap_or_default();
    if name.starts_with(query) {
        Some(0)
    } else if short.starts_with(query) {
        Some(1)
    } else {
        name.contains(query).then_some(2)
    }
}

fn filter(
    all: &BTreeMap<String, String>,
    draft: &str,
    codex: bool,
    offers: impl Fn(&str) -> bool,
) -> Rows {
    let Some((query, is_first)) = query(draft) else {
        return vec![];
    };
    // Codex takes a skill only at the start.
    if codex && !is_first {
        return vec![];
    }
    let query = query.to_lowercase();
    // Keep the first rows stable while skills load, even for very large catalogs.
    let settings = SETTINGS
        .iter()
        .filter(|(name, _, section)| offers(section) && (codex || !all.contains_key(*name)))
        .map(|&(name, label, _)| (name, label));
    let skills = all
        .iter()
        .filter(|(name, _)| {
            !protocol::CHAT_COMMANDS.iter().any(|(key, _)| key == name)
                && !(codex && SETTINGS.iter().any(|(key, _, _)| key == name))
        })
        .map(|(name, label)| (name.as_str(), label.as_str()));
    let mut found: Vec<_> = protocol::CHAT_COMMANDS
        .iter()
        .copied()
        .chain(settings)
        .filter(|_| is_first)
        .chain(skills.filter(|(name, _)| is_first || !FIRST_ONLY.contains(name)))
        .filter_map(|row| Some((rank(row.0, &query)?, row)))
        // Within a sentence it may well be a path.
        .filter(|(rank, _)| is_first || *rank < 2)
        .collect();
    found.sort_by_key(|(rank, _)| *rank);
    found
        .into_iter()
        .take(80)
        .map(|(_, (n, d))| (n.to_owned(), d.to_owned()))
        .collect()
}

#[derive(Clone, Copy)]
pub struct Menu {
    chat: Chat,
    draft: RwSignal<String>,
    commands: RwSignal<(bool, BTreeMap<String, String>)>,
    rows: Memo<Rows>,
    /// A command was typed that is not there.
    unknown: Memo<bool>,
    unavailable: RwSignal<bool>,
    at: RwSignal<usize>,
    closed: RwSignal<bool>,
    pick: Callback<String>,
}
impl Menu {
    pub fn new(
        chat: Chat,
        setup: Setup,
        folder: String,
        draft: RwSignal<String>,
        write: Callback<String>,
    ) -> Self {
        let cockpit = use_cockpit();
        let commands = RwSignal::new((false, BTreeMap::new()));
        let unavailable = RwSignal::new(false);
        let closed = RwSignal::new(false);
        let at = RwSignal::new(0);
        let wanted = Memo::new(move |_| {
            draft
                .with(|text| query(text).is_some())
                .then(|| chat.codex.get())
        });
        let generation = StoredValue::new(0usize);
        Effect::new(move |_| {
            generation.update_value(|n| *n += 1);
            let current = generation.get_value();
            unavailable.set(false);
            let Some(codex) = wanted.get() else { return };
            let agent = if codex { "codex" } else { "claude" };
            let path = format!("/api/folders/{}/commands/{agent}", encode(&folder));
            let settings = cockpit.settings.get_value();
            spawn_local(async move {
                let response =
                    api::exchange(&settings, "GET", &path, None, api::REQUEST_TIMEOUT_MS).await;
                if generation.try_get_value() != Some(current) {
                    return;
                }
                match response {
                    Ok(list) => {
                        commands.try_set((codex, list));
                    }
                    Err(_) => {
                        unavailable.try_set(true);
                    }
                }
            });
        });
        let rows = Memo::new(move |_| {
            let Some(codex) = wanted.get() else {
                return vec![];
            };
            if closed.get() {
                return vec![];
            }
            commands.with(|(source, all)| {
                let empty = BTreeMap::new();
                let available = if *source == codex { all } else { &empty };
                draft.with(|d| filter(available, d, codex, |section| setup.offers(section)))
            })
        });
        let unknown = Memo::new(move |_| {
            let is_loaded =
                commands.with(|(source, all)| !all.is_empty() && Some(*source) == wanted.get());
            // With another slash it is a path.
            is_loaded
                && !closed.get()
                && rows.with(Vec::is_empty)
                && draft.with(|d| query(d).is_some_and(|(q, first)| first && !q.contains('/')))
        });
        let pick = Callback::new(move |name: String| {
            let text = draft.with_untracked(|text| {
                let typed = query(text).map_or(0, |(query, _)| query.len() + 1);
                format!("{}/{name} ", &text[..text.len() - typed])
            });
            write.run(text);
            if let Some(field) = chat.field.get_untracked() {
                let _ = field.focus();
            }
        });
        Self {
            chat,
            draft,
            commands,
            rows,
            unknown,
            unavailable,
            at,
            closed,
            pick,
        }
    }
    pub fn reset(self) {
        self.at.set(0);
        // The list is for the last word, so not while an earlier one is changed.
        let is_elsewhere = self.draft.with_untracked(|text| {
            let cursor = self
                .chat
                .field
                .get_untracked()
                .and_then(|f| f.selection_end().ok()?);
            query(text).is_some_and(|(_, is_first)| !is_first)
                && cursor.is_some_and(|at| (at as usize) < text.encode_utf16().count())
        });
        self.closed.set(is_elsewhere)
    }
    /// The section of the settings that the draft asks for. A command of the project with
    /// the same name goes first.
    pub fn setting(self) -> Option<&'static str> {
        let text = self.draft.get_untracked();
        let name = text.trim().trim_start_matches('/').to_lowercase();
        let is_own = !self.chat.codex.get_untracked()
            && self
                .commands
                .with_untracked(|(codex, all)| !codex && all.contains_key(&name));
        setting(&text).filter(|_| !is_own)
    }
    pub fn close(self) {
        self.closed.set(true)
    }
    pub fn id(self) -> Option<&'static str> {
        self.rows
            .with(|r| (!r.is_empty()).then_some("command-list"))
    }
    pub fn active(self) -> Option<String> {
        self.id().map(|id| format!("{id}-{}", self.at.get()))
    }
    pub fn key(self, event: &ev::KeyboardEvent) -> bool {
        let len = self.rows.with_untracked(Vec::len);
        if len == 0 || event.shift_key() || event.ctrl_key() || event.meta_key() || event.alt_key()
        {
            return false;
        }
        let at = self.at.get_untracked().min(len - 1);
        match event.key().as_str() {
            "Escape" => self.close(),
            "ArrowDown" | "ArrowUp" => {
                let next = if event.key() == "ArrowDown" {
                    (at + 1) % len
                } else {
                    (at + len - 1) % len
                };
                self.at.set(next);
                if let Some(row) = document().get_element_by_id(&format!("command-list-{next}"))
                    && let Some(list) = row.parent_element()
                {
                    let el: web_sys::HtmlElement = row.unchecked_into();
                    let top = el.offset_top();
                    let end = top + el.offset_height() - list.client_height();
                    list.set_scroll_top(list.scroll_top().clamp(end, top.max(end)));
                }
            }
            // Typed in full, so there is nothing left to choose.
            "Enter"
                if self.rows.with_untracked(|rows| {
                    self.draft.with_untracked(|d| {
                        query(d).is_some_and(|(q, _)| q.eq_ignore_ascii_case(&rows[at].0))
                    })
                }) =>
            {
                self.close();
                return false;
            }
            "Enter" | "Tab" => self.pick.run(self.rows.with_untracked(|r| r[at].0.clone())),
            _ => return false,
        }
        event.prevent_default();
        event.stop_propagation();
        true
    }
}

#[component]
pub fn CommandList(menu: Menu) -> impl IntoView {
    view! {
        <Show when=move || menu.id().is_some()>
            <Rows menu=menu />
        </Show>
        <Show when=move || menu.unknown.get()>
            <div class="mentions"><p class="mention-none" role="status">"No command or skill with this name"</p></div>
        </Show>
    }
}

#[component]
fn Rows(menu: Menu) -> impl IntoView {
    let list = NodeRef::<html::Div>::new();
    fit(list);
    view! {
            <div id="command-list" class="mentions" role="listbox" aria-label="Commands and skills" node_ref=list>
                {move ||menu.rows.get().into_iter().enumerate().map(|(i,(name,description))|{
                    let label=format!("/{name}");
                    view!{
                        <button type="button" tabindex="-1" class="mention-row" id=format!("command-list-{i}")
                            role="option" aria-selected=move || (menu.at.get()==i).to_string()
                            on:mousedown=|ev|ev.prevent_default()
                            on:click=move |_|menu.pick.run(name.clone())>
                            <span class="mention-name">{label}</span><span class="mention-folder"><bdi>{description}</bdi></span>
                        </button>
                    }
                }).collect_view()}
                <Show when=move || menu.unavailable.get()>
                    <div class="mention-none" role="status">"Couldn’t refresh skills. Type / again to retry."</div>
                </Show>
            </div>
    }
}

#[test]
fn only_complete_the_first_word() {
    let all = BTreeMap::from([("btw".into(), "Ask".into()), ("clear".into(), "New".into())]);
    assert_eq!(filter(&all, "/", false, |_| false).len(), 3);
    assert_eq!(filter(&all, "/BT", false, |_| false)[0].0, "btw");
    for text in ["a /", "a /b", "/unknown", "/btw why", "/btw ", "and/or", ""] {
        assert!(filter(&all, text, false, |_| false).is_empty())
    }
}

#[test]
fn codex_commands_remain_available_before_and_after_skills_load() {
    let initial = filter(&BTreeMap::new(), "/", true, |_| true);
    let mut all: BTreeMap<_, _> = (0..120)
        .map(|i| (format!("a{i}"), "skill".into()))
        .collect();
    all.insert("btw".into(), "duplicate".into());
    all.insert("model".into(), "duplicate".into());
    let loaded = filter(&all, "/", true, |_| true);
    assert!(loaded.starts_with(&initial));
    for key in [
        "btw", "clear", "compact", "model", "effort", "plan", "status", "fast",
    ] {
        assert_eq!(loaded.iter().filter(|(name, _)| name == key).count(), 1);
    }
    assert_eq!(filter(&all, "/a119", true, |_| true)[0].0, "a119");
    assert!(filter(&all, "/fast", true, |_| false).is_empty());
    assert_eq!(
        filter(&BTreeMap::new(), "/model", false, |_| true)[0].0,
        "model"
    );
}

#[test]
fn skills_are_found_by_their_short_name_and_within_a_sentence() {
    let all: BTreeMap<_, _> = ["office:docx", "docx-check", "own-docx", "compact", "src"]
        .map(|name| (name.to_owned(), "skill".to_owned()))
        .into();
    let names = |draft, codex| -> Vec<String> {
        let rows = filter(&all, draft, codex, |_| true);
        rows.into_iter().map(|(name, _)| name).collect()
    };
    assert_eq!(
        names("/docx", false),
        ["docx-check", "office:docx", "own-docx"]
    );
    assert_eq!(names("use /DOCX", false), ["docx-check", "office:docx"]);
    assert!(names("use /docx", true).is_empty());
    assert!(names("use /comp", false).is_empty());
    assert!(names("see /src/main.rs", false).is_empty());
    assert_eq!(names("/usage", false), ["usage"]);
}

#[test]
fn settings_shortcuts_require_the_whole_command() {
    assert_eq!(setting(" /MoDel "), Some("model"));
    assert_eq!(setting("/status"), Some("limits"));
    for text in [
        "/model-notes",
        "/model with arguments",
        "text /fast",
        "/other",
    ] {
        assert_eq!(setting(text), None);
    }
}
