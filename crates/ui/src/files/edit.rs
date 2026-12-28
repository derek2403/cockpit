//! Editing a text file. `vendor/codemirror/entry.js` is the editor itself, which is loaded only
//! for this. What is typed is kept as a draft until it is saved.

use js_sys::{Object, Reflect};
use leptos::html;
use leptos::prelude::*;
use protocol::{LineEnding, SaveText, SavedText, TextFile};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{Element, HtmlElement};

use super::Files;
use super::drafts::Draft;
use super::items::name_of;
use crate::api::{self, Failure, REQUEST_TIMEOUT_MS};
use crate::dom::{is_hidden, listen, load_script, media, on_wake, sleep};
use crate::highlight::file_language;
use crate::icons::{Glyph, Icon};
use crate::route::encode;
use crate::settings::Settings;

const SCRIPT: &str = "vendor/codemirror/codemirror.min.js";
const DRAFT_AFTER_MS: u32 = 400;
/// Agents change files at any time.
const LOOK_EVERY_MS: u32 = 4_000;

#[wasm_bindgen]
extern "C" {
    type Text;
    #[wasm_bindgen(js_namespace = cockpitEditor, js_name = open, catch)]
    fn open_editor(
        host: &HtmlElement,
        options: &Object,
        say: &Closure<dyn FnMut(String, String)>,
    ) -> Result<Text, JsValue>;
    #[wasm_bindgen(method)]
    fn text(this: &Text) -> String;
    #[wasm_bindgen(method)]
    fn is(this: &Text, text: &str) -> bool;
    #[wasm_bindgen(method)]
    fn saved(this: &Text, text: &str);
    #[wasm_bindgen(method)]
    fn load(this: &Text, text: &str, ending: &str);
    #[wasm_bindgen(method)]
    fn keep(this: &Text, text: &str, ending: &str);
    #[wasm_bindgen(method)]
    fn compare(this: &Text, text: Option<&str>);
    #[wasm_bindgen(method)]
    fn wrap(this: &Text, on: bool);
    #[wasm_bindgen(method)]
    fn find(this: &Text);
    #[wasm_bindgen(method)]
    fn undo(this: &Text);
    #[wasm_bindgen(method)]
    fn redo(this: &Text);
    #[wasm_bindgen(method)]
    fn focus(this: &Text);
    #[wasm_bindgen(method)]
    fn place(this: &Text) -> usize;
    #[wasm_bindgen(method)]
    fn close(this: &Text);
}

async fn read_text(
    settings: &Settings,
    path: &str,
    known: Option<&str>,
) -> Result<TextFile, Failure> {
    let known = known.map_or(String::new(), |known| format!("&known={known}"));
    let path = format!("/api/files/text?path={}{known}", encode(path));
    api::exchange(settings, "GET", &path, None, REQUEST_TIMEOUT_MS).await
}

async fn save_text(settings: &Settings, wanted: &SaveText) -> Result<SavedText, Failure> {
    let json = serde_json::to_string(wanted).ok();
    let path = "/api/files/text";
    api::exchange(settings, "PUT", path, json, REQUEST_TIMEOUT_MS).await
}

/// Makes an empty file. A name in use is a [`Failure::Conflict`].
pub async fn new_file(settings: &Settings, path: String) -> Result<(), Failure> {
    let wanted = SaveText {
        path,
        text: String::new(),
        version: None,
    };
    save_text(settings, &wanted).await.map(drop)
}

/// A draft keeps its own line ends, as its file can be gone. One line alone has none.
fn ending_of(draft: &str, of_file: LineEnding) -> LineEnding {
    if draft.contains(['\r', '\n']) {
        LineEnding::of(draft)
    } else {
        of_file
    }
}

struct Open {
    text: Text,
    _say: Closure<dyn FnMut(String, String)>,
}

/// What the editor begins with.
#[derive(Clone)]
struct Start {
    text: String,
    saved: TextFile,
    ending: LineEnding,
    line: usize,
}

/// The editor of the one file on screen, whether it is open or not.
#[derive(Clone, Copy)]
pub struct Editing {
    files: Files,
    path: StoredValue<String>,
    pub on: RwSignal<bool>,
    /// Whether there is text to edit.
    pub possible: RwSignal<bool>,
    opening: RwSignal<bool>,
    dirty: RwSignal<bool>,
    saving: RwSignal<bool>,
    /// Whether the draft outlives the page.
    kept: RwSignal<bool>,
    /// Whether to ask what becomes of the changes.
    asking: RwSignal<bool>,
    /// The file on the Mac, if it is not the one that was changed here.
    theirs: RwSignal<Option<TextFile>>,
    comparing: RwSignal<bool>,
    /// Of the file that is being changed.
    version: StoredValue<Option<String>>,
    start: StoredValue<Option<Start>>,
    open: StoredValue<Option<Open>, LocalStorage>,
    /// Where the reader goes on after editing.
    line: StoredValue<Option<usize>>,
    /// Counts what makes an answer that is on its way outdated.
    turn: StoredValue<u32>,
    /// Asked for while another version was still being saved.
    again: StoredValue<bool>,
    leaves: StoredValue<bool>,
    draft_due: StoredValue<bool>,
    /// Whether the text has changed since it was last kept.
    is_newer: StoredValue<bool>,
    /// Whether the draft is from here. Another tab can have one of the same file.
    has_draft: StoredValue<bool>,
}

impl Editing {
    pub fn new(files: Files, path: String) -> Self {
        let editing = Self {
            files,
            path: StoredValue::new(path.clone()),
            on: RwSignal::new(false),
            possible: RwSignal::new(false),
            opening: RwSignal::new(false),
            dirty: RwSignal::new(false),
            saving: RwSignal::new(false),
            kept: RwSignal::new(true),
            asking: RwSignal::new(false),
            theirs: RwSignal::new(None),
            comparing: RwSignal::new(false),
            version: StoredValue::new(None),
            start: StoredValue::new(None),
            open: StoredValue::new_local(None),
            line: StoredValue::new(None),
            turn: StoredValue::new(0),
            again: StoredValue::new(false),
            leaves: StoredValue::new(false),
            draft_due: StoredValue::new(false),
            is_newer: StoredValue::new(false),
            has_draft: StoredValue::new(false),
        };
        let is_new = files
            .edit_next
            .try_update_value(|next| next.take_if(|next| *next == path).is_some());
        if is_new == Some(true) {
            editing.begin(Reader::default());
        }
        editing
    }

    /// The first line to show after editing.
    pub fn place(self) -> Option<usize> {
        self.line.get_value()
    }

    fn with<T>(self, act: impl FnOnce(&Text) -> T) -> Option<T> {
        self.open
            .try_with_value(|open| open.as_ref().map(|open| act(&open.text)))
            .flatten()
    }

    // ------------------------------------------------------------ opening and leaving

    fn begin(self, reader: Reader) {
        if self.opening.get_untracked() || self.on.get_untracked() {
            return;
        }
        self.opening.set(true);
        self.files.error.set(None);
        spawn_local(async move {
            let ready = self.prepare(reader).await;
            if self.on.is_disposed() {
                return;
            }
            self.opening.set(false);
            match ready {
                Ok(()) => self.on.set(true),
                Err(failure) => self.files.failed(&failure),
            }
        });
    }

    async fn prepare(self, reader: Reader) -> Result<(), Failure> {
        let settings = self.files.cockpit.settings.try_get_value();
        let settings = settings.ok_or(Failure::Unreachable)?;
        let path = self.path.try_get_value().ok_or(Failure::Unreachable)?;
        let found = read_text(&settings, &path, None).await;
        load_script(SCRIPT, "cockpitEditor")
            .await
            .map_err(|()| Failure::Refused("The editor could not be loaded. Try again.".into()))?;
        let draft = self.files.drafts.get(&path);
        self.has_draft.try_set_value(draft.is_some());
        let mut is_readable = true;
        let file = match found {
            Ok(file) => file,
            // It is no text any more, or even its folder is gone, but not what was typed.
            Err(failure @ Failure::Refused(_)) if draft.is_some() => {
                self.files.failed(&failure);
                is_readable = false;
                TextFile::default()
            }
            Err(failure) => return Err(failure),
        };
        if draft.is_none() {
            let gone = file.version.is_none();
            let gone =
                gone.then(|| format!("This file is no longer on {}.", crate::host::current().name));
            if let Some(why) = gone.or(file.locked.clone()) {
                return Err(Failure::Refused(why));
            }
        }
        let on_mac = file.text.clone().unwrap_or_default();
        let (version, text) = match draft {
            Some(draft) if file.version.is_none() || draft.text != on_mac => {
                (draft.version, draft.text)
            }
            _ => (file.version.clone(), on_mac),
        };
        let is_same = version == file.version;
        self.theirs
            .try_set((is_readable && !is_same).then(|| file.clone()));
        self.version.try_set_value(version);
        self.start.try_set_value(Some(Start {
            line: reader.line(&text),
            ending: if is_same {
                file.ending
            } else {
                ending_of(&text, file.ending)
            },
            text,
            saved: file,
        }));
        Ok(())
    }

    /// Puts the editor on the page.
    fn mount(self, host: &HtmlElement) {
        let Some(start) = self.start.try_update_value(Option::take).flatten() else {
            return;
        };
        let touch = media("(pointer: coarse)");
        let wrap = self.files.cockpit.wrap_code.get_untracked();
        let language = self.path.with_value(|path| file_language(name_of(path)));
        let saved = start.saved.text.unwrap_or_default();
        let options = Object::new();
        for (key, value) in [
            ("text", JsValue::from(&start.text)),
            ("saved", JsValue::from(&saved)),
            ("ending", start.ending.name().into()),
            ("language", language.into()),
            ("line", (start.line as f64).into()),
            ("wrap", wrap.into()),
            ("touch", touch.into()),
        ] {
            let _ = Reflect::set(&options, &key.into(), &value);
        }
        let say = Closure::new(move |_word: String, detail: String| {
            self.changed(!detail.is_empty());
        });
        match open_editor(host, &options, &say) {
            Ok(text) => {
                // A keyboard on the screen comes only with a tap into the text.
                if !touch {
                    text.focus();
                }
                let is_new = self.version.with_value(Option::is_none);
                self.dirty.set(is_new || !text.is(&saved));
                self.open.set_value(Some(Open { text, _say: say }));
                self.is_newer.set_value(true);
                self.keep_draft();
            }
            Err(_) => {
                self.on.set(false);
                let text = "This browser cannot show the editor.";
                self.files.error.set(Some(text.into()));
            }
        }
    }

    fn unmount(self) {
        self.keep_draft();
        if let Some(Some(open)) = self.open.try_update_value(Option::take) {
            open.text.close();
        }
    }

    /// Asks first if something is unsaved.
    fn done(self) {
        if self.dirty.get_untracked() {
            self.asking.set(true);
        } else {
            self.leave();
        }
    }

    /// Back to reading. What is unsaved stays as a draft.
    fn leave(self) {
        self.leaves.set_value(false);
        self.line.set_value(self.with(Text::place));
        self.unmount();
        self.on.set(false);
        self.asking.set(false);
        self.comparing.set(false);
        self.theirs.set(None);
        self.dirty.set(false);
    }

    fn discard(self) {
        self.dirty.set(false);
        self.is_newer.set_value(true);
        self.leave();
    }

    // ------------------------------------------------------------ typing

    fn changed(self, dirty: bool) {
        if self.dirty.try_get_untracked().is_none() {
            return;
        }
        self.is_newer.set_value(true);
        // One that is not on the Mac is never saved.
        let dirty = dirty || self.version.get_value().is_none();
        if self.dirty.get_untracked() != dirty {
            self.dirty.set(dirty);
        }
        if !dirty {
            self.asking.set(false);
        }
        if self.draft_due.get_value() {
            return;
        }
        self.draft_due.set_value(true);
        spawn_local(async move {
            sleep(DRAFT_AFTER_MS).await;
            if self.draft_due.try_set_value(false).is_none() {
                self.keep_draft();
            }
        });
    }

    fn keep_draft(self) {
        let Some(text) = self.with(Text::text) else {
            return;
        };
        let (Some(dirty), Some(path)) = (self.dirty.try_get_untracked(), self.path.try_get_value())
        else {
            return;
        };
        if self.is_newer.try_update_value(std::mem::take) != Some(true) {
            return;
        }
        if dirty {
            self.has_draft.set_value(true);
            let version = self.version.get_value();
            let kept = self.files.drafts.keep(&path, Draft { version, text });
            if self.kept.get_untracked() != kept {
                self.kept.set(kept);
            }
        } else if self.has_draft.try_update_value(std::mem::take) == Some(true) {
            self.files.drafts.forget(&path);
        }
    }

    // ------------------------------------------------------------ saving

    fn save(self) {
        // What is on the Mac is only replaced by somebody who knows of it.
        if self.theirs.with_untracked(Option::is_some) || !self.dirty.get_untracked() {
            return;
        }
        if self.saving.get_untracked() {
            self.again.set_value(true);
            return;
        }
        let Some(text) = self.with(Text::text) else {
            return;
        };
        self.saving.set(true);
        self.files.error.set(None);
        self.turn.update_value(|turn| *turn += 1);
        self.keep_draft();
        spawn_local(async move {
            let Some(settings) = self.files.cockpit.settings.try_get_value() else {
                return;
            };
            let wanted = SaveText {
                path: self.path.try_get_value().unwrap_or_default(),
                text,
                version: self.version.try_get_value().flatten(),
            };
            let done = save_text(&settings, &wanted).await;
            if self.saving.is_disposed() {
                // The draft of a view that was closed meanwhile.
                if let Ok(saved) = done {
                    self.files.forget_saved(&wanted, saved.version);
                }
                return;
            }
            self.saving.set(false);
            self.turn.update_value(|turn| *turn += 1);
            let again = self.again.try_update_value(std::mem::take) == Some(true);
            let leaves = self.leaves.get_value();
            if done.is_err() {
                self.leaves.set_value(false);
            }
            match done {
                Ok(saved) => {
                    if !self.on.get_untracked() {
                        return self.files.forget_saved(&wanted, saved.version);
                    }
                    self.version.set_value(Some(saved.version));
                    self.with(|editor| editor.saved(&wanted.text));
                    self.keep_draft();
                    if (again || leaves) && self.dirty.get_untracked() {
                        self.save();
                    } else if leaves {
                        self.leave();
                    }
                }
                Err(Failure::Conflict) => {
                    if let Err(failure) = self.look().await {
                        self.files.failed(&failure);
                    }
                }
                Err(failure) => self.files.failed(&failure),
            }
        });
    }

    // ------------------------------------------------------------ changes on the Mac

    /// Looks whether the file is still the same.
    async fn look(self) -> Result<(), Failure> {
        let turn = self.turn.try_get_value();
        let (Some(settings), Some(path)) = (
            self.files.cockpit.settings.try_get_value(),
            self.path.try_get_value(),
        ) else {
            return Ok(());
        };
        let theirs = self
            .theirs
            .try_with_untracked(|theirs| theirs.as_ref().and_then(|file| file.version.clone()));
        let known = theirs
            .flatten()
            .or_else(|| self.version.try_get_value().flatten());
        let file = read_text(&settings, &path, known.as_deref()).await?;
        let is_open = self.on.try_get_untracked() == Some(true);
        if is_open && self.turn.try_get_value() == turn {
            self.compare_with(file);
        }
        Ok(())
    }

    fn compare_with(self, file: TextFile) {
        let is_known = self.theirs.with_untracked(|theirs| {
            theirs.as_ref().map(|theirs| &theirs.version) == Some(&file.version)
        });
        if is_known {
            return;
        }
        if file.version == self.version.get_value() {
            return self.settle();
        }
        let ending = file.ending.name();
        match &file.text {
            // Written by somebody else, or an answer to saving that never came.
            Some(text) if self.with(|editor| editor.text() == *text) == Some(true) => {
                self.take(&file, |editor, text| editor.saved(text));
            }
            Some(_) if !self.dirty.get_untracked() => self.take(&file, |editor, text| {
                editor.load(text, ending);
                editor.saved(text);
            }),
            _ => {
                if self.comparing.get_untracked() {
                    self.with(|editor| editor.compare(file.text.as_deref()));
                }
                self.theirs.set(Some(file));
            }
        }
    }

    /// Goes on from the file that is on the Mac now.
    fn take(self, file: &TextFile, act: impl FnOnce(&Text, &str)) {
        self.turn.update_value(|turn| *turn += 1);
        self.version.set_value(file.version.clone());
        self.settle();
        self.with(|editor| act(editor, file.text.as_deref().unwrap_or_default()));
        self.keep_draft();
    }

    /// There is nothing to decide any more.
    fn settle(self) {
        if self.comparing.get_untracked() {
            self.show_both(false);
        }
        if self.theirs.with_untracked(Option::is_some) {
            self.theirs.set(None);
        }
    }

    fn show_both(self, on: bool) {
        self.comparing.set(on);
        let theirs = self.theirs.get_untracked().and_then(|file| file.text);
        self.with(|editor| editor.compare(theirs.as_deref().filter(|_| on)));
    }

    fn keep_mine(self) {
        let Some(file) = self.theirs.get_untracked() else {
            return;
        };
        let ending = file.ending.name();
        self.take(&file, |editor, text| {
            if file.text.is_some() {
                editor.keep(text, ending);
                editor.saved(text);
            }
        });
        self.changed(true);
        self.save();
    }

    fn load_theirs(self) {
        let Some(file) = self.theirs.get_untracked() else {
            return;
        };
        let ending = file.ending.name();
        self.take(&file, |editor, text| {
            editor.load(text, ending);
            editor.saved(text);
        });
    }
}

impl Files {
    /// Lets the draft go that has just been saved. What was typed since goes on from there.
    fn forget_saved(self, saved: &SaveText, version: String) {
        let Some(draft) = self.drafts.get(&saved.path) else {
            return;
        };
        if draft.text == saved.text {
            self.drafts.forget(&saved.path);
        } else if draft.version == saved.version {
            let version = Some(version);
            self.drafts.keep(&saved.path, Draft { version, ..draft });
        }
    }
}

// ---------------------------------------------------------------- the place of the reader

/// What is at the top while reading.
#[derive(Default, Clone, Copy)]
struct Reader {
    line: Option<usize>,
    /// How far down, for what does not show its lines.
    share: f64,
}

impl Reader {
    fn of(body: &Element, line: Option<usize>) -> Self {
        let height = f64::from(body.scroll_height()).max(1.0);
        let is_page = body.query_selector(".file-page").is_ok_and(|e| e.is_some());
        Self {
            line: first_in_view(body).or(line),
            share: if is_page {
                f64::from(body.scroll_top()) / height
            } else {
                0.0
            },
        }
    }

    fn line(self, text: &str) -> usize {
        let count = text.lines().count();
        self.line
            .unwrap_or(1 + (self.share * count as f64) as usize)
    }
}

fn first_in_view(body: &Element) -> Option<usize> {
    let lines = body.query_selector_all(".source-line").ok()?;
    let top = body.get_bounding_client_rect().top();
    let is_above = |at: u32| {
        let line = lines.get(at).and_then(|e| e.dyn_into::<Element>().ok());
        line.is_some_and(|line| line.get_bounding_client_rect().bottom() <= top)
    };
    let (mut low, mut high) = (0, lines.length());
    if high == 0 {
        return None;
    }
    while low < high {
        let middle = (low + high) / 2;
        if is_above(middle) {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    Some(low as usize + 1)
}

/// Scrolls the file that is being drawn to this line.
pub fn show_line(code: NodeRef<html::Pre>, line: usize) {
    request_animation_frame(move || {
        let Some(Some(code)) = code.try_get_untracked() else {
            return;
        };
        let lines = code.query_selector_all(".source-line").ok();
        let line = lines.and_then(|lines| lines.get(line.saturating_sub(1) as u32));
        let line = line.and_then(|line| line.dyn_into::<Element>().ok());
        if let (Some(line), Ok(Some(body))) = (line, code.closest(".file-body")) {
            let top = |e: &Element| e.get_bounding_client_rect().top();
            body.set_scroll_top(body.scroll_top() + (top(&line) - top(&body)) as i32);
        }
    });
}

// ---------------------------------------------------------------- on the page

#[component]
pub fn EditButton(
    editing: Editing,
    body: NodeRef<html::Div>,
    line: Option<usize>,
) -> impl IntoView {
    let begin = move |_| {
        let body = body.get_untracked();
        editing.begin(body.map_or_else(Reader::default, |body| Reader::of(&body, line)));
    };
    view! {
        <Show when=move || editing.possible.get()>
            <button type="button" class="icon-button" aria-label="Edit" title="Edit" aria-busy=move || editing.opening.get().to_string() on:click=begin>
                <Icon glyph=Glyph::Pencil />
            </button>
        </Show>
    }
}

/// Says in the title of the file whether everything is saved.
#[component]
pub fn EditState(editing: Editing) -> impl IntoView {
    view! {
        <span class="edit-state" class:is-unsaved=editing.dirty role="status">
            {move || match () {
                () if editing.saving.get() => "Saving\u{2026}",
                () if !editing.dirty.get() => "Saved",
                () if editing.kept.get() => "Unsaved",
                () => "Unsaved, too long to keep as a draft",
            }}
        </span>
    }
}

/// The buttons of the file while it is edited.
#[component]
pub fn EditTools(editing: Editing) -> impl IntoView {
    let tool = move |label: &'static str, title: &'static str, glyph: Glyph, act: fn(&Text)| {
        view! {
            <button type="button" class="icon-button" aria-label=label title=title on:mousedown=keep_focus on:click=move |_| { editing.with(act); }>
                <Icon glyph=glyph />
            </button>
        }
    };
    let is_idle = move || {
        !editing.dirty.get() || editing.saving.get() || editing.theirs.with(Option::is_some)
    };
    view! {
        <div class="edit-tools">
            {tool("Undo", "Undo", Glyph::Undo, Text::undo)}
            {tool("Redo", "Redo", Glyph::Redo, Text::redo)}
            {tool("Find and replace", "Find and replace", Glyph::Search, Text::find)}
            <crate::theme::WrapCode />
        </div>
        <div class="edit-ends">
            <button type="button" class="button is-quiet" title="Back to reading" on:click=move |_| editing.done()>"Done"</button>
            <button type="button" class="button is-primary" title="Save (Command or Ctrl+S)" disabled=is_idle on:mousedown=keep_focus on:click=move |_| editing.save()>"Save"</button>
        </div>
    }
}

/// The text keeps the focus, and with it an on-screen keyboard.
fn keep_focus(event: web_sys::MouseEvent) {
    event.prevent_default();
}

/// While reading: there is more than what the Mac has.
#[component]
pub fn DraftNote(editing: Editing) -> impl IntoView {
    let has_draft = Memo::new(move |_| {
        let drafts = editing.files.drafts;
        !editing.on.get() && editing.path.with_value(|path| drafts.has(path))
    });
    view! {
        <Show when=move || has_draft.get()>
            <div class="edit-note" role="status">
                <span>"You have unsaved changes to this file. They are not shown here."</span>
                <button type="button" class="button" on:click=move |_| editing.begin(Reader::default())>"Continue editing"</button>
            </div>
        </Show>
    }
}

#[component]
pub fn Editor(editing: Editing) -> impl IntoView {
    let host = NodeRef::<html::Div>::new();
    Effect::new(move || {
        if let Some(host) = host.get() {
            untrack(|| editing.mount(&host));
        }
    });
    on_cleanup(move || editing.unmount());
    let wrap = editing.files.cockpit.wrap_code;
    Effect::new(move || {
        let on = wrap.get();
        editing.with(|editor| editor.wrap(on));
    });
    listen(&window(), "pagehide", move |_| editing.keep_draft());
    listen(&document(), "visibilitychange", move |_| {
        if is_hidden() {
            editing.keep_draft();
        }
    });
    listen(&window(), "keydown", move |event| {
        let event: web_sys::KeyboardEvent = event.unchecked_into();
        let held = event.meta_key() || event.ctrl_key();
        if held && !event.alt_key() && !event.shift_key() && event.key().eq_ignore_ascii_case("s") {
            save_key(editing, host, &event);
        }
    });

    let look = move || {
        if !is_hidden() && !editing.saving.get_untracked() {
            spawn_local(async move {
                // Without an answer the next look tells.
                let _ = editing.look().await;
            });
        }
    };
    on_wake(move |_| look());
    listen(&window(), "focus", move |_| look());
    let here = StoredValue::new(());
    spawn_local(async move {
        loop {
            sleep(LOOK_EVERY_MS).await;
            if here.is_disposed() {
                return;
            }
            look();
        }
    });
    view! {
        <Questions editing=editing />
        <div class="edit-text" node_ref=host></div>
    }
}

/// Without this the browser would save the page. With two editors on screen it means the one
/// that has the focus, or else the one over the chat.
fn save_key(editing: Editing, host: NodeRef<html::Div>, event: &web_sys::KeyboardEvent) {
    let view_of = |element: &Element| element.closest(".file-view").ok().flatten();
    let own = host.get_untracked().and_then(|host| view_of(&host));
    let focused = document().active_element().and_then(|e| view_of(&e));
    let is_alone = own
        .as_ref()
        .is_some_and(|own| own.class_list().contains("is-alone"));
    let is_meant = match &focused {
        Some(focused) => Some(focused) == own.as_ref(),
        None => is_alone || !editing.files.cockpit.file_open.get_untracked(),
    };
    let is_behind = document()
        .query_selector("dialog[open]")
        .is_ok_and(|d| d.is_some());
    event.prevent_default();
    if is_meant && !is_behind && !event.repeat() {
        editing.save();
    }
}

/// What the user has to decide.
#[component]
fn Questions(editing: Editing) -> impl IntoView {
    let choice = move |label: &'static str, primary: bool, act: fn(Editing)| {
        view! {
            <button type="button" class="button" class:is-primary=primary on:mousedown=keep_focus on:click=move |_| act(editing)>{label}</button>
        }
    };
    let is_gone = Memo::new(move |_| {
        editing
            .theirs
            .with(|theirs| Some(theirs.as_ref()?.version.is_none()))
    });
    let both = move || {
        let on = editing.comparing.get();
        view! {
            <button type="button" class="button" aria-pressed=on.to_string() on:mousedown=keep_focus on:click=move |_| editing.show_both(!on)>
                {if on { "Hide the new one" } else { "Show both" }}
            </button>
        }
    };
    let changed = move || {
        match is_gone.get()? {
        true => Some(
            view! {
                <div class="edit-note is-question" role="alert">
                    <span>{format!("This file is no longer on {}.", crate::host::current().name)}</span>
                    {choice("Save it again", true, Editing::keep_mine)}
                </div>
            }
            .into_any(),
        ),
        false => Some(
            view! {
                <div class="edit-note is-question" role="alert">
                    <span>{format!("The file on {} has changed while you were editing.", crate::host::current().name)}</span>
                    {both}
                    {choice("Load the new one", false, Editing::load_theirs)}
                    {choice("Keep mine", true, Editing::keep_mine)}
                </div>
            }
            .into_any(),
        ),
    }
    };
    let save = |editing: Editing| {
        editing.asking.set(false);
        editing
            .leaves
            .set_value(editing.theirs.with_untracked(Option::is_none));
        editing.save();
    };
    let ask = move || {
        editing.asking.get().then(|| {
            view! {
                <div class="edit-note is-question" role="alert">
                    <span>"Save your changes? For later they stay on this device."</span>
                    {choice("Discard", false, Editing::discard)}
                    {choice("Later", false, Editing::leave)}
                    {choice("Save", true, save)}
                </div>
            }
        })
    };
    view! { {changed} {ask} }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draft_keeps_its_line_ends() {
        let of = |draft| ending_of(draft, LineEnding::Cr);
        assert_eq!(of("a\r\nb"), LineEnding::Crlf);
        assert_eq!(of("a\nb"), LineEnding::Lf);
        assert_eq!(of("a"), LineEnding::Cr);
    }

    #[test]
    fn a_page_opens_about_where_it_was() {
        let text = "a\n".repeat(200);
        let at = |line, share| Reader { line, share }.line(&text);
        assert_eq!((at(None, 0.0), at(None, 0.5)), (1, 101));
        assert_eq!(at(Some(7), 0.5), 7);
    }
}
