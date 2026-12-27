//! Completion at the start of the prompt. Selection edits the draft, never sends it.
use crate::{api, chat::Chat, panel::Setup, route::encode, state::use_cockpit};
use leptos::{ev, prelude::*};
use std::collections::BTreeMap;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

type Rows = Vec<(String, String)>;

// Settings shortcuts are handled in the composer. Selecting one only fills in
// the draft, just like a skill. Submitting it opens the existing control.
const CODEX_SETTINGS: &[(&str, &str, &str)] = &[
    ("model", "Choose a Codex model", "model"),
    ("effort", "Choose reasoning effort", "effort"),
    ("fast", "Show Fast mode settings", "fast"),
    ("plan", "Show plan mode settings", "plan"),
    ("status", "Show usage limits", "limits"),
];

pub fn setting(text: &str) -> Option<&'static str> {
    let name = text.trim().strip_prefix('/')?;
    CODEX_SETTINGS
        .iter()
        .find(|(key, _, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, _, section)| *section)
}

fn query(draft: &str) -> Option<&str> {
    draft
        .trim_start()
        .strip_prefix('/')
        .filter(|q| !q.contains(char::is_whitespace))
}

fn filter(
    all: &BTreeMap<String, String>,
    draft: &str,
    codex: bool,
    offers: impl Fn(&str) -> bool,
) -> Rows {
    let Some(query) = query(draft) else {
        return vec![];
    };
    let query = query.to_lowercase();
    // Keep the first rows stable while skills load, even for very large catalogs.
    let settings = CODEX_SETTINGS
        .iter()
        .filter(|(_, _, section)| codex && offers(section))
        .map(|&(name, label, _)| (name, label));
    let skills = all
        .iter()
        .filter(|(name, _)| {
            !protocol::CHAT_COMMANDS.iter().any(|(key, _)| key == name)
                && !(codex && CODEX_SETTINGS.iter().any(|(key, _, _)| key == name))
        })
        .map(|(name, label)| (name.as_str(), label.as_str()));
    protocol::CHAT_COMMANDS
        .iter()
        .copied()
        .chain(settings)
        .chain(skills)
        .filter(|(name, _)| name.to_lowercase().starts_with(&query))
        .take(80)
        .map(|(n, d)| (n.to_owned(), d.to_owned()))
        .collect()
}

#[derive(Clone, Copy)]
pub struct Menu {
    rows: Memo<Rows>,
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
        let pick = Callback::new(move |name: String| {
            write.run(format!("/{name} "));
            if let Some(field) = chat.field.get_untracked() {
                let _ = field.focus();
            }
        });
        Self {
            rows,
            unavailable,
            at,
            closed,
            pick,
        }
    }
    pub fn reset(self) {
        self.at.set(0);
        self.closed.set(false)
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
            <div id="command-list" class="mentions" role="listbox" aria-label="Commands and skills">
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
        </Show>
    }
}

#[test]
fn only_complete_the_first_word() {
    let all = BTreeMap::from([("btw".into(), "Ask".into()), ("clear".into(), "New".into())]);
    assert_eq!(filter(&all, "/", false, |_| false).len(), 3);
    assert_eq!(filter(&all, "/BT", false, |_| false)[0].0, "btw");
    for text in ["a /", "/unknown", "/btw why", "/btw "] {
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
    assert!(filter(&BTreeMap::new(), "/model", false, |_| true).is_empty());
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
