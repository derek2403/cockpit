//! Completion at the start of the prompt. Selection edits the draft, never sends it.
use crate::{api, chat::Chat, route::encode, state::use_cockpit};
use leptos::{ev, prelude::*};
use std::collections::BTreeMap;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

type Rows = Vec<(String, String)>;

fn filter(all: &BTreeMap<String, String>, draft: &str) -> Rows {
    let Some(query) = draft
        .strip_prefix('/')
        .filter(|q| !q.contains(char::is_whitespace))
    else {
        return vec![];
    };
    let query = query.to_lowercase();
    all.iter()
        .filter(|(name, _)| name.to_lowercase().starts_with(&query))
        .take(80)
        .map(|(n, d)| (n.clone(), d.clone()))
        .collect()
}

#[derive(Clone, Copy)]
pub struct Menu {
    rows: Memo<Rows>,
    at: RwSignal<usize>,
    closed: RwSignal<bool>,
    pick: Callback<String>,
}
impl Menu {
    pub fn new(
        chat: Chat,
        folder: String,
        draft: RwSignal<String>,
        write: Callback<String>,
    ) -> Self {
        let cockpit = use_cockpit();
        let commands = RwSignal::new(BTreeMap::new());
        let closed = RwSignal::new(false);
        let at = RwSignal::new(0);
        let wanted = Memo::new(move |_| {
            draft
                .with(|text| text.starts_with('/') && !text.contains(char::is_whitespace))
                .then(|| chat.codex.get())
        });
        let generation = StoredValue::new(0usize);
        Effect::new(move |_| {
            generation.update_value(|n| *n += 1);
            let current = generation.get_value();
            let Some(codex) = wanted.get() else { return };
            let agent = if codex { "codex" } else { "claude" };
            let path = format!("/api/folders/{}/commands/{agent}", encode(&folder));
            let settings = cockpit.settings.get_value();
            spawn_local(async move {
                if let Ok(list) =
                    api::exchange(&settings, "GET", &path, None, api::REQUEST_TIMEOUT_MS).await
                    && generation.try_get_value() == Some(current)
                {
                    commands.try_set(list);
                }
            });
        });
        let rows = Memo::new(move |_| {
            if closed.get() {
                vec![]
            } else {
                draft.with(|d| commands.with(|all| filter(all, d)))
            }
        });
        let pick = Callback::new(move |name: String| {
            write.run(format!("/{name} "));
            if let Some(field) = chat.field.get_untracked() {
                let _ = field.focus();
            }
        });
        Self {
            rows,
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
            </div>
        </Show>
    }
}

#[test]
fn only_complete_the_first_word() {
    let all = BTreeMap::from([("btw".into(), "Ask".into()), ("clear".into(), "New".into())]);
    assert_eq!(filter(&all, "/").len(), 2);
    assert_eq!(filter(&all, "/BT")[0].0, "btw");
    for text in ["a /", "/unknown", "/btw why", "/btw "] {
        assert!(filter(&all, text).is_empty())
    }
}
