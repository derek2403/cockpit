//! Quick prompts: a row of saved prompts above the prompt box, and their editor. The
//! daemon keeps them, so that all devices show the same ones.

use leptos::ev;
use leptos::html;
use leptos::portal::Portal;
use leptos::prelude::*;
use protocol::{
    MAX_PROMPT_BYTES, MAX_PROMPT_LABEL, MAX_SAVED_PROMPTS, Prompts, RecentPrompt, SavePrompts,
    SavedPrompt,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;

use crate::api::{self, Failure};
use crate::dom::storage;
use crate::icons::{Glyph, Icon};
use crate::state::{Cockpit, use_cockpit};

const HIDDEN_KEY: &str = "cockpit.quick.hidden";
/// Set while the daemon is too old for this, so that no room is kept for the row.
const MISSING_KEY: &str = "cockpit.quick.missing";
/// Recent prompts shown at once.
const RECENT: usize = 5;
const CAPTION_CHARS: usize = 36;
const TOOLTIP_CHARS: usize = 400;

const PENCIL: &str = "M3 13l.6-2.8 7.2-7.2 2.2 2.2-7.2 7.2L3 13ZM9.4 4.4l2.2 2.2";
const PIN: &str = "M6 2.5h4M6.5 2.5v4L4.5 9h7l-2-2.5v-4M8 9v4.5";
const TRASH: &str = "M3 4.5h10M6.5 4.5v-2h3v2M4.5 4.5l.5 9h6l.5-9M7 7v4M9 7v4";
const UP: &str = "M8 13V3M4 7l4-4 4 4";
const BOXES: &str = "M2 3.5h5v3H2zM9 3.5h5v3H9zM2 9.5h12v3H2z";

/// What the daemon has said so far.
#[derive(Debug, Clone, PartialEq)]
enum Supply {
    Loading,
    /// The daemon predates quick prompts.
    Missing,
    Failed(String),
    Ready(Prompts),
}

/// The prompt being written in the editor.
#[derive(Debug, Clone, Default, PartialEq)]
struct Form {
    /// The saved prompt as it was when editing began; `None` for a new one.
    base: Option<SavedPrompt>,
    label: String,
    text: String,
    /// What another device has made of `base` since.
    theirs: Option<SavedPrompt>,
    /// The text came from a recent prompt that was kept only in part.
    truncated: bool,
}

impl Form {
    fn edit(prompt: SavedPrompt) -> Self {
        Self {
            label: prompt.label.clone(),
            text: prompt.text.clone(),
            base: Some(prompt),
            ..Self::default()
        }
    }

    fn from_recent(prompt: RecentPrompt) -> Self {
        Self {
            text: prompt.text,
            truncated: prompt.truncated,
            ..Self::default()
        }
    }

    fn is_dirty(&self) -> bool {
        match &self.base {
            Some(base) => self.label != base.label || self.text != base.text,
            None => !self.label.trim().is_empty() || !self.text.trim().is_empty(),
        }
    }

    fn change(&self) -> Change {
        let label = self.label.trim().to_owned();
        let text = self.text.clone();
        match &self.base {
            Some(base) => Change::Edit {
                base: base.clone(),
                label,
                text,
            },
            None => Change::Add { label, text },
        }
    }
}

/// One edit of the saved prompts. It is applied to the list as it is by then, which
/// another device may have changed.
#[derive(Debug, Clone, PartialEq)]
enum Change {
    Add {
        label: String,
        text: String,
    },
    Edit {
        base: SavedPrompt,
        label: String,
        text: String,
    },
    Remove(SavedPrompt),
    Move {
        id: u64,
        up: bool,
    },
}

/// Why a change was not made.
#[derive(Debug, Clone, PartialEq)]
enum Trouble {
    /// Another device has changed this prompt, which now reads like this.
    Changed(SavedPrompt),
    /// Another device has deleted it.
    Gone,
    Other(String),
}

impl Change {
    /// A change that is there already, as after a lost answer, leaves the list as it is.
    fn apply(&self, saved: &[SavedPrompt]) -> Result<Vec<SavedPrompt>, Trouble> {
        let mut list = saved.to_vec();
        let find = |id: u64| saved.iter().position(|prompt| prompt.id == id);
        match self {
            Change::Add { label, text } => {
                if saved.iter().any(|p| p.label == *label && p.text == *text) {
                    return Ok(list);
                }
                if saved.len() >= MAX_SAVED_PROMPTS {
                    return Err(Trouble::Other(format!(
                        "{MAX_SAVED_PROMPTS} prompts are saved already. Delete one to add another."
                    )));
                }
                list.push(SavedPrompt {
                    id: 0,
                    label: label.clone(),
                    text: text.clone(),
                });
            }
            Change::Edit { base, label, text } => {
                let at = find(base.id).ok_or(Trouble::Gone)?;
                let wanted = SavedPrompt {
                    id: base.id,
                    label: label.clone(),
                    text: text.clone(),
                };
                if saved[at] != *base && saved[at] != wanted {
                    return Err(Trouble::Changed(saved[at].clone()));
                }
                list[at] = wanted;
            }
            Change::Remove(base) => {
                if let Some(at) = find(base.id) {
                    if saved[at] != *base {
                        return Err(Trouble::Changed(saved[at].clone()));
                    }
                    list.remove(at);
                }
            }
            Change::Move { id, up } => {
                let at = find(*id).ok_or(Trouble::Gone)?;
                let to = if *up {
                    at.checked_sub(1)
                } else {
                    Some(at + 1).filter(|to| *to < list.len())
                };
                if let Some(to) = to {
                    list.swap(at, to);
                }
            }
        }
        Ok(list)
    }
}

/// The start of a text on one line, cut after a word if possible.
pub fn first_words(text: &str, limit: usize) -> String {
    let mut words = String::new();
    let mut length = 0;
    for word in text.split_whitespace() {
        let more = word.chars().count() + usize::from(length > 0);
        if length + more > limit {
            if length == 0 {
                words.extend(word.chars().take(limit));
            }
            words.push('\u{2026}');
            break;
        }
        if length > 0 {
            words.push(' ');
        }
        words += word;
        length += more;
    }
    words
}

fn caption(prompt: &SavedPrompt) -> String {
    if prompt.label.is_empty() {
        first_words(&prompt.text, CAPTION_CHARS)
    } else {
        prompt.label.clone()
    }
}

/// Puts `prompt` into `text` at a cursor counted in UTF-16 units, as browsers do, set off
/// from what is around it. Returns the new text and the cursor after the prompt.
fn insert(text: &str, cursor: u32, prompt: &str) -> (String, u32) {
    let mut units = 0;
    let at = text
        .char_indices()
        .find(|(_, c)| {
            let reached = units >= cursor;
            units += c.len_utf16() as u32;
            reached
        })
        .map_or(text.len(), |(at, _)| at);
    let (before, after) = text.split_at(at);
    let gap = if prompt.contains('\n') { "\n" } else { " " };
    let gap_if = |needed: bool| if needed { gap } else { "" };
    let lead = gap_if(before.ends_with(|c: char| !c.is_whitespace()));
    let trail = gap_if(after.starts_with(|c: char| !c.is_whitespace()));
    let head = format!("{before}{lead}{prompt}");
    let cursor = head.encode_utf16().count() as u32;
    (format!("{head}{trail}{after}"), cursor)
}

/// Why this text cannot be saved.
fn check(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return Some("Write the prompt first.".into());
    }
    (text.len() > MAX_PROMPT_BYTES).then(|| {
        format!(
            "This prompt is longer than {} MB, the most that can be sent.",
            MAX_PROMPT_BYTES >> 20
        )
    })
}

#[derive(Clone, Copy)]
pub struct Quick {
    supply: RwSignal<Supply>,
    /// On this device only.
    hidden: RwSignal<bool>,
    editor: RwSignal<bool>,
    /// Outlives a closed editor while it holds something unsaved.
    form: RwSignal<Option<Form>>,
    /// The editor was opened just for the form and closes with it.
    form_only: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    /// Said to screen readers.
    news: RwSignal<String>,
    busy: StoredValue<bool>,
    /// Identifies the latest request; answers to earlier ones are dropped.
    turn: StoredValue<u32>,
}

impl Quick {
    pub fn new() -> Self {
        let supply = if storage::get(MISSING_KEY).is_some() {
            Supply::Missing
        } else {
            Supply::Loading
        };
        Self {
            supply: RwSignal::new(supply),
            hidden: RwSignal::new(storage::get(HIDDEN_KEY).is_some()),
            editor: RwSignal::new(false),
            form: RwSignal::new(None),
            form_only: RwSignal::new(false),
            error: RwSignal::new(None),
            news: RwSignal::default(),
            busy: StoredValue::new(false),
            turn: StoredValue::new(0),
        }
    }

    pub fn refresh(self, cockpit: Cockpit) {
        spawn_local(async move {
            let _ = self.fetch(cockpit).await;
        });
    }

    async fn fetch(self, cockpit: Cockpit) -> Result<(), Failure> {
        let turn = self.next_turn();
        let Some(settings) = cockpit.settings.try_get_value() else {
            return Ok(());
        };
        let result = api::prompts(&settings).await;
        if turn.is_none() || self.turn.try_get_value() != turn {
            return Ok(());
        }
        let failure = match result {
            Ok(prompts) => {
                self.settle(Supply::Ready(prompts));
                return Ok(());
            }
            Err(failure) => failure,
        };
        cockpit.check(&failure);
        if failure == Failure::NotFound {
            self.settle(Supply::Missing);
        } else {
            // What was there before is still good.
            let _ = self.supply.try_update(|supply| {
                if !matches!(supply, Supply::Ready(_)) {
                    *supply = Supply::Failed(failure.message());
                }
            });
        }
        Err(failure)
    }

    fn next_turn(self) -> Option<u32> {
        self.turn.try_update_value(|turn| {
            *turn = turn.wrapping_add(1);
            *turn
        })
    }

    fn settle(self, supply: Supply) {
        let missing = supply == Supply::Missing;
        storage::set(MISSING_KEY, if missing { "1" } else { "" });
        self.supply.try_set(supply);
    }

    fn hide(self, hidden: bool) {
        storage::set(HIDDEN_KEY, if hidden { "1" } else { "" });
        self.hidden.set(hidden);
        focus_later(if hidden { "quick-show" } else { "quick-edit" }.into());
    }

    fn with_ready<T: Default>(self, read: impl FnOnce(&Prompts) -> T) -> T {
        self.supply.with(|supply| match supply {
            Supply::Ready(prompts) => read(prompts),
            _ => T::default(),
        })
    }

    fn saved(self) -> Vec<SavedPrompt> {
        self.with_ready(|prompts| prompts.saved.clone())
    }

    fn recent(self) -> Vec<RecentPrompt> {
        self.with_ready(|prompts| prompts.recent.iter().take(RECENT).cloned().collect())
    }

    /// Makes one change on the daemon, on top of whatever other devices have done.
    async fn change(self, cockpit: Cockpit, change: Change) -> Result<(), Trouble> {
        if self
            .busy
            .try_update_value(|busy| std::mem::replace(busy, true))
            != Some(false)
        {
            return Err(Trouble::Other(
                "The last change is still being saved.".into(),
            ));
        }
        let result = self.attempt(cockpit, &change).await;
        self.busy.try_set_value(false);
        result
    }

    async fn attempt(self, cockpit: Cockpit, change: &Change) -> Result<(), Trouble> {
        let fail = |failure: Failure| {
            cockpit.check(&failure);
            Trouble::Other(failure.message())
        };
        for _ in 0..4 {
            let (Some(Supply::Ready(prompts)), Some(settings)) = (
                self.supply.try_get_untracked(),
                cockpit.settings.try_get_value(),
            ) else {
                break;
            };
            let wanted = SavePrompts {
                revision: prompts.revision,
                saved: change.apply(&prompts.saved)?,
            };
            match api::save_prompts(&settings, &wanted).await {
                Ok(prompts) => {
                    self.next_turn();
                    self.settle(Supply::Ready(prompts));
                    // A request that this just outdated may have known more.
                    self.refresh(cockpit);
                    return Ok(());
                }
                Err(Failure::Conflict) => self.fetch(cockpit).await.map_err(fail)?,
                Err(failure) => {
                    self.refresh(cockpit);
                    return Err(fail(failure));
                }
            }
        }
        Err(Trouble::Other("This could not be saved. Try again.".into()))
    }

    fn open_editor(self) {
        self.error.set(None);
        self.news.set(String::new());
        let first = untrack(|| self.saved()).first().map(|prompt| prompt.id);
        if let Some(first) = first {
            self.form_only.set(false);
            self.editor.set(true);
            focus_later(opener(first));
        } else {
            self.open_form(Form::default(), true);
        }
    }

    /// Something unsaved from before comes first, so that it does not get lost.
    fn open_form(self, form: Form, only: bool) {
        self.error.set(None);
        self.form_only.set(only);
        self.form.update(|current| {
            if !current.as_ref().is_some_and(Form::is_dirty) {
                *current = Some(form);
            }
        });
        self.editor.set(true);
        focus_later("quick-text".into());
    }

    fn close_form(self) {
        self.error.set(None);
        self.form.set(None);
        if self.form_only.get_untracked() {
            self.editor.set(false);
        } else {
            focus_later("quick-add".into());
        }
    }

    fn save_form(self, cockpit: Cockpit) {
        let Some(form) = self.form.get_untracked() else {
            return;
        };
        if let Some(problem) = check(&form.text) {
            self.error.set(Some(problem));
            focus_later("quick-text".into());
            return;
        }
        self.error.set(None);
        spawn_local(async move {
            match self.change(cockpit, form.change()).await {
                Ok(()) => {
                    // Typing goes on while this is saved.
                    let same = self.form.try_get_untracked().flatten().as_ref() == Some(&form);
                    if same {
                        self.close_form();
                    }
                }
                Err(trouble) => self.explain(trouble),
            }
        });
    }

    /// Saves a recent prompt. If that takes more than a click, the editor opens with it.
    fn pin(self, cockpit: Cockpit, prompt: RecentPrompt) {
        let form = Form::from_recent(prompt);
        if form.truncated {
            return self.open_form(form, true);
        }
        spawn_local(async move {
            match self.change(cockpit, form.change()).await {
                Ok(()) => focus_later("quick-edit".into()),
                Err(trouble) => {
                    self.open_form(form, true);
                    self.explain(trouble);
                }
            }
        });
    }

    fn remove(self, cockpit: Cockpit, prompt: SavedPrompt) {
        self.error.set(None);
        spawn_local(async move {
            match self.change(cockpit, Change::Remove(prompt)).await {
                Ok(()) => {
                    self.news.try_set("Deleted".into());
                    focus_later("quick-add".into());
                }
                Err(trouble) => self.explain(trouble),
            }
        });
    }

    fn shift(self, cockpit: Cockpit, id: u64, up: bool) {
        self.error.set(None);
        spawn_local(async move {
            if let Err(trouble) = self.change(cockpit, Change::Move { id, up }).await {
                return self.explain(trouble);
            }
            let saved = untrack(|| self.saved());
            let Some(place) = saved.iter().position(|prompt| prompt.id == id) else {
                return;
            };
            self.news
                .try_set(format!("Now number {} of {}", place + 1, saved.len()));
            // The button at the end of the list is disabled, so its neighbour takes over.
            let up = place > 0 && (up || place + 1 == saved.len());
            focus_later(mover(id, up));
        });
    }

    fn explain(self, trouble: Trouble) {
        let _ = self.form.try_update(|form| {
            let Some(form) = form else { return };
            match &trouble {
                Trouble::Changed(theirs) => {
                    form.base = Some(theirs.clone());
                    form.theirs = Some(theirs.clone());
                }
                Trouble::Gone => {
                    form.base = None;
                    form.theirs = None;
                }
                Trouble::Other(_) => {}
            }
        });
        let editing = self
            .form
            .try_with_untracked(Option::is_some)
            .unwrap_or_default();
        self.error.try_set(Some(match trouble {
            Trouble::Changed(_) if editing => {
                "Another device has changed this prompt meanwhile. Its version is below; \
                 saving again replaces it."
                    .into()
            }
            Trouble::Changed(_) => {
                "Another device has just changed this prompt. Look at it before you delete it."
                    .into()
            }
            Trouble::Gone if editing => {
                "Another device has deleted this prompt meanwhile. Saving again adds it as a new one."
                    .into()
            }
            Trouble::Gone => "Another device has deleted this prompt.".into(),
            Trouble::Other(message) => message,
        }));
    }
}

fn opener(id: u64) -> String {
    format!("quick-open-{id}")
}

fn mover(id: u64, up: bool) -> String {
    format!("quick-{}-{id}", if up { "up" } else { "down" })
}

/// Focuses an element once what was just changed is on the page.
fn focus_later(id: String) {
    request_animation_frame(move || {
        let element = document().get_element_by_id(&id);
        if let Some(element) = element.and_then(|e| e.dyn_into::<HtmlElement>().ok()) {
            let _ = element.focus();
        }
    });
}

/// Arrow keys, Home and End move between the buttons of the row.
fn on_arrows(event: ev::KeyboardEvent) {
    let key = event.key();
    if !matches!(key.as_str(), "ArrowLeft" | "ArrowRight" | "Home" | "End") {
        return;
    }
    let row = event
        .current_target()
        .and_then(|row| row.dyn_into::<web_sys::Element>().ok());
    let Some(buttons) = row.and_then(|r| r.query_selector_all("button:not(:disabled)").ok()) else {
        return;
    };
    let focused = document().active_element();
    let buttons: Vec<HtmlElement> = (0..buttons.length())
        .filter_map(|i| buttons.item(i)?.dyn_into().ok())
        // Some are left out on narrow screens.
        .filter(|button: &HtmlElement| button.offset_width() > 0)
        .collect();
    let at = buttons
        .iter()
        .position(|button| focused.as_ref() == Some(button.as_ref()));
    let (Some(at), Some(last)) = (at, buttons.len().checked_sub(1)) else {
        return;
    };
    let to = match key.as_str() {
        "ArrowLeft" => at.saturating_sub(1),
        "ArrowRight" => (at + 1).min(last),
        "Home" => 0,
        _ => last,
    };
    event.prevent_default();
    let _ = buttons[to].focus();
}

#[component]
fn Mark(path: &'static str) -> impl IntoView {
    view! {
        <svg class="icon" viewBox="0 0 16 16" width="16" height="16" aria-hidden="true" focusable="false">
            <path d=path />
        </svg>
    }
}

/// The row above the prompt box, with the editor. `on_text` receives the new text of
/// `field` when a prompt is put into it.
#[component]
pub fn QuickPrompts(
    field: NodeRef<html::Textarea>,
    #[prop(into)] on_text: Callback<String>,
    /// Sends a prompt at once, or tells that this is not possible now.
    #[prop(into)]
    on_send: Callback<String, bool>,
    /// The field cannot be edited now.
    disabled: Signal<bool>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let quick = cockpit.quick;
    let put = Callback::new(move |prompt: String| {
        let Some(field) = field.get_untracked() else {
            return;
        };
        let end = field.selection_end().ok().flatten().unwrap_or(u32::MAX);
        let (text, cursor) = insert(&field.value(), end, &prompt);
        field.set_value(&text);
        on_text.run(text);
        let _ = field.focus();
        let _ = field.set_selection_range(cursor, cursor);
        request_animation_frame(move || {
            // By now the field has grown as far as it can.
            if field.value().encode_utf16().count() as u32 == cursor {
                field.set_scroll_top(field.scroll_height());
            }
        });
    });
    let give = move |prompt: String| {
        if !on_send.run(prompt.clone()) {
            put.run(prompt);
        }
    };
    let saved = Memo::new(move |_| quick.saved());
    let recent = Memo::new(move |_| {
        if saved.with(Vec::is_empty) {
            quick.recent()
        } else {
            Vec::new()
        }
    });
    let ready = Memo::new(move |_| quick.supply.with(|s| matches!(s, Supply::Ready(_))));
    let failed = Memo::new(move |_| {
        quick.supply.with(|supply| match supply {
            Supply::Failed(reason) => Some(reason.clone()),
            _ => None,
        })
    });
    let shown =
        Memo::new(move |_| !quick.hidden.get() && quick.supply.with(|s| *s != Supply::Missing));
    let has_room =
        move || ready.get() && saved.with(Vec::len) + recent.with(Vec::len) < MAX_SAVED_PROMPTS;
    let has_recent = move || !recent.with(Vec::is_empty);

    let saved_box = move |prompt: SavedPrompt| {
        let caption = caption(&prompt);
        let title = first_words(&prompt.text, TOOLTIP_CHARS);
        view! {
            <li class="quick-item">
                <button type="button" class="quick-use" title=title disabled=disabled on:click=move |_| give(prompt.text.clone())>
                    <span>{caption}</span>
                </button>
            </li>
        }
    };
    let recent_box = move |prompt: RecentPrompt| {
        let words = first_words(&prompt.text, CAPTION_CHARS);
        let title = first_words(&prompt.text, TOOLTIP_CHARS);
        let pin = format!("Save as a quick prompt: {words}");
        let text = prompt.text.clone();
        // Only its start is known, so the user has to complete it.
        let is_whole = !prompt.truncated;
        view! {
            <li class="quick-item is-recent">
                <button type="button" class="quick-use" title=title disabled=disabled on:click=move |_| if is_whole { give(text.clone()) } else { put.run(text.clone()) }>
                    <span>{words}</span>
                    {prompt.truncated.then(|| view! { <small>"start only"</small> })}
                </button>
                <button type="button" class="quick-pin" aria-label=pin title="Save as a quick prompt" on:click=move |_| quick.pin(cockpit, prompt.clone())>
                    <Mark path=PIN />
                </button>
            </li>
        }
    };

    view! {
        <Show when=move || shown.get()>
            <div class="quick" role="group" aria-label="Quick prompts" aria-busy=move || (!ready.get() && failed.get().is_none()).to_string() on:keydown=on_arrows>
                <div class="quick-scroll">
                    <Show when=has_recent>
                        <span class="quick-tag" id="quick-recent">"Recent"</span>
                    </Show>
                    <ul class="quick-list" aria-labelledby=move || has_recent().then_some("quick-recent")>
                        {move || saved.get().into_iter().map(saved_box).collect_view()}
                        {move || recent.get().into_iter().map(recent_box).collect_view()}
                    </ul>
                    {move || failed.get().map(|reason| view! {
                        <span class="quick-tag" title=reason>"Quick prompts could not be loaded"</span>
                        <button type="button" class="quick-new" on:click=move |_| quick.refresh(cockpit)>"Try again"</button>
                    })}
                </div>
                <Show when=has_room>
                    <button type="button" class="icon-button" aria-label="Add prompt" title="Add prompt" on:click=move |_| quick.open_form(Form::default(), true)>
                        <Icon glyph=Glyph::Plus />
                    </button>
                </Show>
                <button type="button" class="icon-button" id="quick-edit" aria-label="Edit quick prompts" title="Edit quick prompts" disabled=move || !ready.get() on:click=move |_| quick.open_editor()>
                    <Mark path=PENCIL />
                </button>
                <button type="button" class="icon-button quick-hide" aria-label="Hide quick prompts" title="Hide quick prompts on this device" on:click=move |_| quick.hide(true)>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
        </Show>
        // Outside the form of the prompt box, which Enter in the editor would submit.
        <Portal>
            <Editor cockpit=cockpit />
        </Portal>
    }
}

/// Brings a hidden row back. Goes beside the send button.
#[component]
pub fn ShowQuickPrompts() -> impl IntoView {
    let quick = use_cockpit().quick;
    let offered = move || quick.hidden.get() && quick.supply.with(|s| *s != Supply::Missing);
    view! {
        <Show when=offered>
            <button type="button" class="icon-button quick-show" id="quick-show" aria-label="Show quick prompts" title="Show quick prompts" on:click=move |_| quick.hide(false)>
                <Mark path=BOXES />
            </button>
        </Show>
    }
}

#[component]
fn Editor(cockpit: Cockpit) -> impl IntoView {
    let quick = cockpit.quick;
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if quick.editor.get() && !dialog.open() {
            crate::dom::show_modal(&dialog);
        } else if !quick.editor.get() && dialog.open() {
            dialog.close();
        }
    });
    let on_close = move |_| {
        quick.editor.set(false);
        quick.error.set(None);
        quick.form.update(|form| {
            if !form.as_ref().is_some_and(Form::is_dirty) {
                *form = None;
            }
        });
        // The browser returns the focus to what opened the editor, if it still exists.
        let lost = document()
            .active_element()
            .is_none_or(|element| element.tag_name() == "BODY");
        if lost {
            focus_later("quick-edit".into());
        }
    };
    let writing = Memo::new(move |_| quick.form.with(Option::is_some));
    let title = move || {
        quick.form.with(|form| match form {
            None => "Quick prompts",
            Some(Form { base: None, .. }) => "Add a quick prompt",
            Some(_) => "Edit quick prompt",
        })
    };
    view! {
        <dialog class="dialog quick-dialog" node_ref=dialog aria-labelledby="quick-title" on:close=on_close>
            <div class="dialog-head">
                <h2 id="quick-title">{title}</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| quick.editor.set(false)>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <Show when=move || quick.error.with(Option::is_some)>
                <div class="error-box" role="alert">
                    <Icon glyph=Glyph::Alert />
                    <span>{move || quick.error.get()}</span>
                </div>
            </Show>
            <Show when=move || quick.editor.get()>
                <Show when=move || writing.get() fallback=move || view! { <SavedList cockpit=cockpit /> }>
                    <PromptForm cockpit=cockpit />
                </Show>
            </Show>
            <p class="visually-hidden" role="status">{quick.news}</p>
        </dialog>
    }
}

#[component]
fn SavedList(cockpit: Cockpit) -> impl IntoView {
    let quick = cockpit.quick;
    let saved = Memo::new(move |_| quick.saved());
    // Deleting asks first, in the row of the prompt.
    let asking = RwSignal::new(None::<u64>);
    let row = move |(at, prompt): (usize, SavedPrompt)| {
        let id = prompt.id;
        let caption = caption(&prompt);
        let words = first_words(&prompt.text, 90);
        let last = saved.with_untracked(Vec::len) == at + 1;
        let labelled = !prompt.label.is_empty();
        let (edited, removed) = (prompt.clone(), prompt);
        let ask = format!("Delete {caption}");
        let (raise, lower) = (format!("Move {caption} up"), format!("Move {caption} down"));
        let name = if labelled {
            caption.clone()
        } else {
            words.clone()
        };
        view! {
            <li class="quick-saved">
                <button type="button" class="quick-open" id=opener(id) title="Edit" on:click=move |_| quick.open_form(Form::edit(edited.clone()), false)>
                    <strong>{name}</strong>
                    {labelled.then(|| view! { <span>{words}</span> })}
                </button>
                {move || if asking.get() == Some(id) {
                    let removed = removed.clone();
                    view! {
                        <button type="button" class="button" id="quick-keep" on:click=move |_| {
                            asking.set(None);
                            focus_later(format!("quick-delete-{id}"));
                        }>"Keep"</button>
                        <button type="button" class="button quick-confirm" on:click=move |_| {
                            asking.set(None);
                            quick.remove(cockpit, removed.clone());
                        }>"Delete"</button>
                    }.into_any()
                } else {
                    view! {
                        <button type="button" class="icon-button" id=mover(id, true) aria-label=raise.clone() title="Move up" disabled={at == 0} on:click=move |_| quick.shift(cockpit, id, true)>
                            <Mark path=UP />
                        </button>
                        <button type="button" class="icon-button" id=mover(id, false) aria-label=lower.clone() title="Move down" disabled=last on:click=move |_| quick.shift(cockpit, id, false)>
                            <Icon glyph=Glyph::ArrowDown />
                        </button>
                        <button type="button" class="icon-button" id=format!("quick-delete-{id}") aria-label=ask.clone() title="Delete" on:click=move |_| {
                            asking.set(Some(id));
                            focus_later("quick-keep".into());
                        }>
                            <Mark path=TRASH />
                        </button>
                    }.into_any()
                }}
            </li>
        }
    };
    let is_full = move || saved.with(Vec::len) >= MAX_SAVED_PROMPTS;
    view! {
        <p class="muted">"They are the same on all your devices."</p>
        <ol class="quick-all">
            {move || saved.get().into_iter().enumerate().map(row).collect_view()}
        </ol>
        <Show
            when=move || !is_full()
            fallback=move || view! {
                <p class="muted" id="quick-add" tabindex="-1">
                    {format!("All {MAX_SAVED_PROMPTS} places are taken. Delete one to add another.")}
                </p>
            }
        >
            <button type="button" class="button" id="quick-add" on:click=move |_| quick.open_form(Form::default(), false)>
                <Icon glyph=Glyph::Plus /> "Add prompt"
            </button>
        </Show>
        <button type="button" class="button is-quiet" on:click=move |_| {
            quick.editor.set(false);
            quick.hide(true);
        }>
            "Hide the row on this device"
        </button>
    }
}

#[component]
fn PromptForm(cockpit: Cockpit) -> impl IntoView {
    let quick = cockpit.quick;
    let read = move |read: fn(&Form) -> String| {
        move || {
            quick
                .form
                .with(|form| form.as_ref().map(read).unwrap_or_default())
        }
    };
    let write = move |change: &dyn Fn(&mut Form)| {
        quick.form.update(|form| {
            if let Some(form) = form {
                change(form);
            }
        });
    };
    let theirs = Memo::new(move |_| quick.form.with(|form| form.as_ref()?.theirs.clone()));
    let truncated = Memo::new(move |_| {
        quick
            .form
            .with(|form| form.as_ref().is_some_and(|f| f.truncated))
    });
    // Only an empty form offers them, so that nothing typed gets replaced.
    let recent = Memo::new(move |_| {
        let empty = |form: &Form| form.base.is_none() && form.text.trim().is_empty();
        if quick.form.with(|form| form.as_ref().is_some_and(empty)) {
            quick.recent()
        } else {
            Vec::new()
        }
    });
    let pick = move |prompt: RecentPrompt| {
        let words = first_words(&prompt.text, 90);
        view! {
            <li>
                <button type="button" class="quick-open" on:click=move |_| {
                    write(&|form| {
                        form.text.clone_from(&prompt.text);
                        form.truncated = prompt.truncated;
                    });
                    focus_later("quick-text".into());
                }>
                    <span>{words}</span>
                </button>
            </li>
        }
    };
    let on_keydown = move |event: ev::KeyboardEvent| {
        let composing = event.is_composing() || event.key_code() == 229;
        let in_text = event
            .target()
            .is_some_and(|t| t.dyn_ref::<web_sys::HtmlTextAreaElement>().is_some());
        let save = !in_text || event.meta_key() || event.ctrl_key();
        if event.key() == "Enter" && save && !composing {
            event.prevent_default();
            quick.save_form(cockpit);
        }
    };
    view! {
        <div class="quick-form">
            <label>
                <span>"Label " <small>"optional"</small></span>
                <input
                    type="text"
                    autocomplete="off"
                    maxlength=MAX_PROMPT_LABEL.to_string()
                    prop:value=read(|form| form.label.clone())
                    on:input=move |event| {
                        let value = event_target_value(&event);
                        write(&|form| form.label.clone_from(&value));
                    }
                    on:keydown=on_keydown
                />
            </label>
            <label>
                <span>"Prompt"</span>
                <textarea
                    id="quick-text"
                    rows="7"
                    prop:value=read(|form| form.text.clone())
                    on:input=move |event| {
                        let value = event_target_value(&event);
                        write(&|form| form.text.clone_from(&value));
                    }
                    on:keydown=on_keydown
                ></textarea>
            </label>
            <Show when=move || truncated.get()>
                <p class="muted">"Only the start of this long prompt was kept. Add the rest before you save it."</p>
            </Show>
            {move || theirs.get().map(|theirs| {
                let shown = theirs.clone();
                view! {
                    <section class="quick-theirs" aria-label="Version of the other device">
                        <strong>{if shown.label.is_empty() { "On the other device".to_owned() } else { format!("On the other device: {}", shown.label) }}</strong>
                        <pre tabindex="0">{shown.text}</pre>
                        <button type="button" class="button" on:click=move |_| {
                            quick.error.set(None);
                            quick.form.set(Some(Form::edit(theirs.clone())));
                            focus_later("quick-text".into());
                        }>"Use that version"</button>
                    </section>
                }
            })}
            <Show when=move || !recent.with(Vec::is_empty)>
                <section aria-labelledby="quick-sent">
                    <h3 id="quick-sent">"Or start from one you sent recently"</h3>
                    <ul class="quick-sent">{move || recent.get().into_iter().map(pick).collect_view()}</ul>
                </section>
            </Show>
            <div class="quick-actions">
                <button type="button" class="button" on:click=move |_| quick.close_form()>"Cancel"</button>
                <button type="button" class="button is-primary" on:click=move |_| quick.save_form(cockpit)>"Save"</button>
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(id: u64, label: &str, text: &str) -> SavedPrompt {
        SavedPrompt {
            id,
            label: label.into(),
            text: text.into(),
        }
    }

    #[test]
    fn captions_are_short_and_on_one_line() {
        assert_eq!(caption(&prompt(1, "Review", "long text")), "Review");
        let words = caption(&prompt(1, "", "\n  Fix the\n\nfailing tests"));
        assert_eq!(words, "Fix the failing tests");
        assert_eq!(first_words("one two three", 8), "one two\u{2026}");
        assert_eq!(first_words("one two", 7), "one two");
        assert_eq!(
            first_words(&"\u{e9}".repeat(9), 4),
            "\u{e9}\u{e9}\u{e9}\u{e9}\u{2026}"
        );
        assert_eq!(first_words(" \n", 4), "");
    }

    #[test]
    fn prompts_go_in_at_the_cursor() {
        assert_eq!(insert("", 0, "do it"), ("do it".into(), 5));
        assert_eq!(insert("", u32::MAX, "a\nb "), ("a\nb ".into(), 4));
        assert_eq!(insert("first", 5, "do it"), ("first do it".into(), 11));
        assert_eq!(insert("first ", 6, "do it"), ("first do it".into(), 11));
        assert_eq!(insert("ab", 1, "X"), ("a X b".into(), 3));
        assert_eq!(insert("ab", 0, "X\nY"), ("X\nY\nab".into(), 3));
        // An emoji is two units long and never split.
        let (text, cursor) = insert("\u{1f600}b", 2, "X");
        assert_eq!((text.as_str(), cursor), ("\u{1f600} X b", 4));
        assert_eq!(insert("\u{1f600}b", 1, "X").0, "\u{1f600} X b");
    }

    #[test]
    fn changes_apply_to_the_list_of_the_moment() {
        let list = [prompt(1, "", "a"), prompt(2, "", "b"), prompt(3, "", "c")];
        let ids = |change: Change| -> Vec<u64> {
            let list = change.apply(&list).unwrap();
            list.iter().map(|prompt| prompt.id).collect()
        };
        assert_eq!(ids(Change::Move { id: 3, up: true }), [1, 3, 2]);
        assert_eq!(ids(Change::Move { id: 1, up: true }), [1, 2, 3]);
        assert_eq!(ids(Change::Move { id: 1, up: false }), [2, 1, 3]);
        assert_eq!(ids(Change::Move { id: 3, up: false }), [1, 2, 3]);
        assert_eq!(ids(Change::Remove(list[1].clone())), [1, 3]);
        assert_eq!(ids(Change::Remove(prompt(9, "", "x"))), [1, 2, 3]);
        let add = |text: &str| Change::Add {
            label: String::new(),
            text: text.into(),
        };
        assert_eq!(ids(add("new")), [1, 2, 3, 0]);
        assert_eq!(ids(add("b")), [1, 2, 3], "there already");
        let full = vec![prompt(1, "", "a"); MAX_SAVED_PROMPTS];
        assert!(matches!(add("x").apply(&full), Err(Trouble::Other(_))));
    }

    #[test]
    fn edits_of_other_devices_are_not_lost() {
        let base = prompt(1, "", "old");
        let edit = Change::Edit {
            base: base.clone(),
            label: "L".into(),
            text: "mine".into(),
        };
        let mine = prompt(1, "L", "mine");
        assert_eq!(edit.apply(std::slice::from_ref(&base)).unwrap()[0], mine);
        assert_eq!(edit.apply(std::slice::from_ref(&mine)).unwrap()[0], mine);
        let theirs = prompt(1, "", "theirs");
        let changed = Err(Trouble::Changed(theirs.clone()));
        assert_eq!(edit.apply(std::slice::from_ref(&theirs)), changed);
        assert_eq!(Change::Remove(base).apply(&[theirs]), changed);
        assert_eq!(edit.apply(&[]), Err(Trouble::Gone));
    }

    #[test]
    fn unsaved_work_is_noticed() {
        assert!(!Form::default().is_dirty());
        let mut form = Form::edit(prompt(1, "L", "text"));
        assert!(!form.is_dirty());
        form.text.push('!');
        assert!(form.is_dirty());
        let recent = RecentPrompt {
            text: "t".into(),
            truncated: true,
        };
        let form = Form::from_recent(recent);
        assert!(form.is_dirty() && form.truncated);
    }

    #[test]
    fn limits_are_explained() {
        assert!(check(" \n").is_some());
        assert_eq!(check(&"x".repeat(MAX_PROMPT_BYTES)), None);
        let long = "x".repeat(MAX_PROMPT_BYTES + 1);
        assert!(check(&long).unwrap().contains("1 MB"));
    }
}
