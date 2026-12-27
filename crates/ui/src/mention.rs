//! `@` in the prompt box: a list of the project's files and folders to choose from. Claude
//! Code attaches what is mentioned like this.

use std::ops::Range;

use js_sys::{Function, Reflect};
use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::FileMatch;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;

use crate::api;
use crate::dom::{on_resize, sleep};
use crate::icons::{Glyph, Icon};
use crate::state::{Cockpit, use_cockpit};

const LIST: &str = "mention-list";
/// A pause in typing after which the daemon is asked.
const PAUSE_MS: u32 = 70;
/// Between the list and what is around it.
const GAP: f64 = 6.0;

/// The mention that the cursor is in or right after. Offsets are bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Word {
    all: Range<usize>,
    /// What stands between the `@`, or the quote after it, and the cursor.
    query: String,
}

/// `cursor` counts UTF-16 units, like the browser.
fn word_at(text: &str, cursor: u32) -> Option<Word> {
    let cursor = byte_at(text, cursor);
    let (before, after) = text.split_at(cursor);
    let begins = |at: usize| {
        before[..at]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace)
    };
    if let Some(at) = before.rfind("@\"")
        && begins(at)
        && !before[at + 2..].contains(['"', '\n'])
    {
        // Only a quote that ends a word can be the one that ends this mention.
        let line = after.split('\n').next().unwrap_or_default();
        let end = line.find('"').filter(|end| {
            let rest = &line[end + 1..];
            rest.chars().next().is_none_or(|c| !c.is_alphanumeric())
        });
        return Some(Word {
            all: at..cursor + end.map_or(0, |end| end + 1),
            query: before[at + 2..].to_owned(),
        });
    }
    let start = before.rfind(char::is_whitespace).map_or(0, |at| {
        at + before[at..].chars().next().map_or(0, char::len_utf8)
    });
    let query = before[start..].strip_prefix('@')?;
    if query.contains('"') {
        return None;
    }
    let end = after.find(char::is_whitespace).unwrap_or(after.len());
    Some(Word {
        all: start..cursor + end,
        query: query.to_owned(),
    })
}

fn byte_at(text: &str, utf16: u32) -> usize {
    let mut units = 0;
    let place = text.char_indices().find(|(_, c)| {
        units += c.len_utf16() as u32;
        units > utf16
    });
    place.map_or(text.len(), |(at, _)| at)
}

fn utf16_len(text: &str) -> u32 {
    text.encode_utf16().count() as u32
}

/// As Claude Code reads it: without quotes a mention ends at a space, after its last letter
/// or digit.
fn mention(path: &str) -> String {
    let is_plain = path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c))
        && path.ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '/');
    if is_plain {
        format!("@{path}")
    } else {
        format!("@\"{path}\"")
    }
}

/// Splits a message into plain text and what looks like a mention of a file.
pub fn pieces(text: &str) -> Vec<(bool, &str)> {
    let mut pieces = Vec::new();
    let mut done = 0;
    let mut from = 0;
    while let Some(at) = text[from..].find('@').map(|at| at + from) {
        from = at + 1;
        let rest = &text[at..];
        if !text[..at]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace)
        {
            continue;
        }
        let length = match rest.strip_prefix("@\"") {
            Some(quoted) => quoted
                .find(['"', '\n'])
                .filter(|end| *end > 0 && quoted[*end..].starts_with('"'))
                .map(|end| end + 3),
            None => {
                let word = rest.split(char::is_whitespace).next().unwrap_or_default();
                let word =
                    word.trim_end_matches(|c: char| !c.is_alphanumeric() && !"/_".contains(c));
                // Without either it may well be a person.
                word[word.len().min(1)..]
                    .contains(['/', '.'])
                    .then_some(word.len())
            }
        };
        if let Some(length) = length {
            if done < at {
                pieces.push((false, &text[done..at]));
            }
            pieces.push((true, &rest[..length]));
            done = at + length;
            from = done;
        }
    }
    if done < text.len() {
        pieces.push((false, &text[done..]));
    }
    pieces
}

/// The text of a sent message.
pub fn with_mentions(text: &str) -> impl IntoView + use<> {
    let pieces = pieces(text).into_iter().map(|(is_mention, piece)| {
        let piece = piece.to_owned();
        if is_mention {
            view! { <code class="mention">{piece}</code> }.into_any()
        } else {
            piece.into_any()
        }
    });
    pieces.collect_view()
}

/// The list of one prompt box.
#[derive(Clone, Copy)]
pub struct Mentions {
    cockpit: Cockpit,
    field: NodeRef<html::Textarea>,
    /// For changes that the browser does not report as input.
    on_text: Callback<String>,
    folder: StoredValue<String>,
    word: RwSignal<Option<Word>>,
    /// Those for an earlier text stay until the new ones are here.
    matches: RwSignal<Vec<FileMatch>>,
    /// Whether `matches` are an answer to the present text.
    answered: RwSignal<bool>,
    /// The row that Enter takes. There is none right after a folder was taken.
    active: RwSignal<Option<usize>>,
    /// Counts what was asked, so that late answers can be dropped.
    asked: StoredValue<u32>,
    /// Enter was pressed before the answer was there.
    hurried: StoredValue<bool>,
    /// Where the mention begins whose list was closed with Escape.
    dismissed: StoredValue<Option<usize>>,
    /// While text is put in from here.
    busy: StoredValue<bool>,
}

impl Mentions {
    pub fn new(field: NodeRef<html::Textarea>, on_text: Callback<String>, folder: &str) -> Self {
        Self {
            cockpit: use_cockpit(),
            field,
            on_text,
            folder: StoredValue::new(folder.to_owned()),
            word: RwSignal::new(None),
            matches: RwSignal::new(Vec::new()),
            answered: RwSignal::new(false),
            active: RwSignal::new(None),
            asked: StoredValue::new(0),
            hurried: StoredValue::new(false),
            dismissed: StoredValue::new(None),
            busy: StoredValue::new(false),
        }
    }

    /// Whether the list can be seen.
    fn is_open(self) -> bool {
        self.word.with(Option::is_some)
            && (self.answered.get() || self.matches.with(|matches| !matches.is_empty()))
    }

    /// For screen readers, on the prompt box.
    pub fn list_id(self) -> Option<&'static str> {
        self.is_open().then_some(LIST)
    }

    pub fn active_id(self) -> Option<String> {
        self.active
            .get()
            .filter(|_| self.is_open())
            .map(|at| format!("{LIST}-{at}"))
    }

    fn word_now(self) -> Option<Word> {
        let field = self.field.get_untracked()?;
        let start = field.selection_start().ok()??;
        let end = field.selection_end().ok()??;
        word_at(&field.value(), start).filter(|_| start == end)
    }

    pub fn on_input(self, event: &web_sys::Event) {
        if self.busy.get_value() {
            return;
        }
        let kind = Reflect::get(event, &"inputType".into()).ok();
        let kind = kind.and_then(|kind| kind.as_string()).unwrap_or_default();
        // Not for what was pasted, dropped, deleted or undone.
        let is_typed = matches!(
            kind.as_str(),
            "" | "insertText" | "insertCompositionText" | "insertReplacementText"
        );
        self.follow(is_typed);
    }

    /// The cursor may have been moved.
    pub fn moved(self) {
        if self.word.with_untracked(Option::is_some) {
            self.follow(false);
        }
    }

    /// Follows the text and the cursor. Opens the list only if `may_open`.
    fn follow(self, may_open: bool) {
        let word = self.word_now();
        let start = word.as_ref().map(|word| word.all.start);
        if self.dismissed.get_value() != start {
            self.dismissed.set_value(None);
        }
        let shown = self.word.get_untracked();
        let is_same = shown.is_some() && shown.as_ref().map(|word| word.all.start) == start;
        match word {
            Some(word) if is_same || (may_open && self.dismissed.get_value().is_none()) => {
                let query = shown.filter(|_| is_same).map(|word| word.query);
                if query.as_ref() != Some(&word.query) {
                    self.ask(word);
                } else {
                    self.word.set(Some(word));
                }
            }
            _ => self.close(),
        }
    }

    /// Also called as the box leaves the page with the focus, when all of this is gone.
    pub fn close(self) {
        if self.word.try_with_untracked(Option::is_some) == Some(true) {
            self.word.set(None);
            self.matches.set(Vec::new());
            self.active.set(None);
            self.asked.update_value(|asked| *asked += 1);
            self.hurried.set_value(false);
        }
    }

    fn ask(self, word: Word) {
        let query = word.query.clone();
        self.word.set(Some(word));
        self.answered.set(false);
        self.hurried.set_value(false);
        self.asked.update_value(|asked| *asked += 1);
        let asked = self.asked.get_value();
        let is_current = move || self.asked.try_get_value() == Some(asked);
        let settings = self.cockpit.settings.get_value();
        let folder = self.folder.get_value();
        spawn_local(async move {
            if !query.is_empty() && !query.ends_with('/') {
                sleep(PAUSE_MS).await;
            }
            if !is_current() {
                return;
            }
            let found = api::mentioned_files(&settings, &folder, &query).await;
            if !is_current() {
                return;
            }
            // Without the list the path can still be typed.
            let Ok(found) = found else {
                return self.close();
            };
            // The next Enter would otherwise add a file to a folder that is all that is wanted.
            let first = (!found.is_empty() && !query.ends_with('/')).then_some(0);
            let hurried = self.hurried.get_value();
            self.matches.set(found);
            self.active.set(first);
            self.answered.set(true);
            if hurried {
                self.hurried.set_value(false);
                if first.is_some() {
                    self.take(0);
                }
            }
        });
    }

    /// Whether the key was for the list. Not to be asked about keys of an IME.
    pub fn on_key(self, event: &ev::KeyboardEvent) -> bool {
        if self.word.with_untracked(Option::is_none)
            || event.ctrl_key()
            || event.meta_key()
            || event.alt_key()
        {
            return false;
        }
        let count = self.matches.with_untracked(Vec::len);
        let active = self.active.get_untracked();
        let is_answered = self.answered.get_untracked();
        match event.key().as_str() {
            "Escape" => {
                let word = self.word.get_untracked();
                self.dismissed.set_value(word.map(|word| word.all.start));
                self.close();
            }
            "ArrowDown" if count > 0 => {
                self.activate(active.map_or(0, |at| (at + 1) % count));
            }
            "ArrowUp" if count > 0 => {
                self.activate(active.map_or(count - 1, |at| (at + count - 1) % count));
            }
            "Enter" | "Tab" if event.shift_key() => return false,
            "Enter" | "Tab" if !is_answered => self.hurried.set_value(true),
            "Enter" | "Tab" if count == 0 => {
                self.close();
                return false;
            }
            "Enter" => match active {
                Some(at) => {
                    if self.is_written(at) {
                        self.close();
                        return false;
                    }
                    self.take(at);
                }
                None => self.finish(),
            },
            "Tab" => self.take(active.unwrap_or(0)),
            "\"" if self.at_quote() => self.finish(),
            _ => return false,
        }
        event.prevent_default();
        event.stop_propagation();
        true
    }

    /// Whether the text has all of this file already, so that Enter can send it.
    fn is_written(self, at: usize) -> bool {
        let (Some(word), Some(field)) = (self.word_now(), self.field.get_untracked()) else {
            return false;
        };
        self.matches.with_untracked(|matches| {
            matches
                .get(at)
                .is_some_and(|found| field.value()[word.all] == mention(&found.path))
        })
    }

    /// Whether the cursor is right before the quote that ends the mention.
    fn at_quote(self) -> bool {
        let field = self.field.get_untracked();
        let quote = field.zip(self.word_now()).map(|(field, word)| {
            let text = field.value();
            let word = &text[word.all.clone()];
            word.starts_with("@\"") && word.len() > 2 && word.ends_with('"')
        });
        quote == Some(true)
    }

    fn activate(self, at: usize) {
        self.active.set(Some(at));
        // Without `scroll_into_view`, which can move the page as well.
        let row = document().get_element_by_id(&format!("{LIST}-{at}"));
        let list = document().get_element_by_id(LIST);
        if let (Some(row), Some(list)) = (row, list) {
            let row: HtmlElement = row.unchecked_into();
            let top = row.offset_top();
            let end = top + row.offset_height() - list.client_height();
            list.set_scroll_top(list.scroll_top().clamp(end, top.max(end)));
        }
    }

    /// Writes the path in place of the word. A folder keeps the list open for what is in it.
    fn take(self, at: usize) {
        let path = self
            .matches
            .with_untracked(|matches| matches.get(at).map(|found| found.path.clone()));
        let (Some(path), Some(word)) = (path, self.word_now()) else {
            return self.close();
        };
        let text = mention(&path);
        if path.ends_with('/') {
            // Behind the slash, and so before a quote, to go on from there.
            let back = u32::from(text.ends_with('"'));
            if self.put(&word.all, &text, back) {
                self.follow(true);
            }
        } else {
            self.finish_with(&word, &text);
        }
    }

    /// Leaves the mention as it is.
    fn finish(self) {
        if let (Some(field), Some(word)) = (self.field.get_untracked(), self.word_now()) {
            let text = field.value()[word.all.clone()].to_owned();
            self.finish_with(&word, &text);
        } else {
            self.close();
        }
    }

    fn finish_with(self, word: &Word, text: &str) {
        let Some(field) = self.field.get_untracked() else {
            return;
        };
        let value = field.value();
        self.close();
        // One space is enough.
        let mut all = word.all.clone();
        if value[all.end..].starts_with(' ') {
            all.end += 1;
        }
        self.put(&all, &format!("{text} "), 0);
    }

    /// Replaces a part of the text, and puts the cursor `back` units before the end of it.
    fn put(self, range: &Range<usize>, text: &str, back: u32) -> bool {
        let Some(field) = self.field.get_untracked() else {
            return false;
        };
        if field.read_only() || field.disabled() {
            return false;
        }
        let value = field.value();
        let start = utf16_len(&value[..range.start]);
        let end = start + utf16_len(&value[range.clone()]);
        let _ = field.focus();
        let _ = field.set_selection_range(start, end);
        self.busy.set_value(true);
        if !insert_as_typed(text) {
            let whole = [&value[..range.start], text, &value[range.end..]].concat();
            field.set_value(&whole);
            self.on_text.run(whole);
        }
        self.busy.set_value(false);
        let cursor = start + utf16_len(text) - back;
        let _ = field.set_selection_range(cursor, cursor);
        true
    }

    /// Types an `@` at the cursor, or closes the list.
    fn press(self) {
        let Some(field) = self.field.get_untracked() else {
            return;
        };
        // At once, as iPadOS brings up its keyboard only during the tap.
        let _ = field.focus();
        if self.word.with_untracked(Option::is_some) {
            return self.close();
        }
        self.dismissed.set_value(None);
        if self.word_now().is_none() {
            let value = field.value();
            let at = |offset: Result<Option<u32>, _>| {
                byte_at(&value, offset.ok().flatten().unwrap_or(u32::MAX))
            };
            let range = at(field.selection_start())..at(field.selection_end());
            let before = value[..range.start].chars().next_back();
            let is_apart = before.is_none_or(char::is_whitespace);
            // Else the list would search for the word that follows, and replace it.
            let follows = value[range.end..].chars().next();
            let is_free = follows.is_none_or(char::is_whitespace);
            let text = format!(
                "{}@{}",
                if is_apart { "" } else { " " },
                if is_free { "" } else { " " }
            );
            self.put(&range, &text, u32::from(!is_free));
        }
        self.follow(true);
    }
}

/// So that the browser can undo it, which it cannot after a change of the value.
fn insert_as_typed(text: &str) -> bool {
    let command = Reflect::get(&document(), &"execCommand".into())
        .ok()
        .and_then(|command| command.dyn_into::<Function>().ok());
    command
        .and_then(|command| {
            command
                .call3(
                    &document(),
                    &"insertText".into(),
                    &false.into(),
                    &text.into(),
                )
                .ok()
        })
        .is_some_and(|done| done.is_truthy())
}

/// Goes before the prompt box in the element that they share, and floats above it.
#[component]
pub fn MentionList(mentions: Mentions) -> impl IntoView {
    let is_open = Memo::new(move |_| mentions.is_open());
    view! {
        <span class="visually-hidden" role="status">
            {move || (is_open.get() && mentions.answered.get()).then(|| {
                match mentions.matches.with(Vec::len) {
                    0 => "No matches".to_owned(),
                    1 => "1 match".to_owned(),
                    count => format!("{count} matches"),
                }
            })}
        </span>
        <Show when=move || is_open.get()>
            <Rows mentions=mentions />
        </Show>
    }
}

#[component]
fn Rows(mentions: Mentions) -> impl IntoView {
    let list = NodeRef::<html::Div>::new();
    Effect::new(move || {
        let Some(list) = list.get() else { return };
        let (Some(parent), Ok(Some(chat))) = (list.parent_element(), list.closest(".chat")) else {
            return;
        };
        let fit = {
            let (parent, chat) = (parent.clone(), chat.clone());
            move || {
                let room =
                    parent.get_bounding_client_rect().top() - chat.get_bounding_client_rect().top();
                let style = web_sys::HtmlElement::style(&list);
                let _ = style.set_property("--room", &format!("{}px", room - 2.0 * GAP));
            }
        };
        fit();
        on_resize(&[&parent, &chat], fit);
    });
    // New ones begin at the top.
    Effect::new(move || {
        mentions.matches.track();
        if let Some(list) = list.get() {
            list.set_scroll_top(0);
        }
    });
    let rows = move || {
        let row = |(at, found): (usize, FileMatch)| {
            let is_active = move || mentions.active.get() == Some(at);
            let is_folder = found.path.ends_with('/');
            let (folder, name) = marked(&found);
            view! {
                <div
                    class="mention-row"
                    id=format!("{LIST}-{at}")
                    role="option"
                    aria-label=found.path.clone()
                    title=found.path
                    aria-selected=move || is_active().to_string()
                    on:click=move |_| mentions.take(at)
                >
                    <Icon glyph=if is_folder { Glyph::Folder } else { Glyph::File } />
                    <span class="mention-name">{name}</span>
                    // A CSS rule with `:has(bdi:empty)` for this crashed WebKit as the rows changed.
                    {(!folder.is_empty()).then(|| view! { <span class="mention-folder"><bdi>{folder}</bdi></span> })}
                </div>
            }
        };
        let matches = mentions.matches.get();
        if matches.is_empty() {
            return view! { <p class="mention-none">"No matches"</p> }.into_any();
        }
        matches
            .into_iter()
            .enumerate()
            .map(row)
            .collect_view()
            .into_any()
    };
    view! {
        // The box keeps the focus, and with it the keyboard on the screen.
        <div class="mentions" id=LIST role="listbox" aria-label="Files and folders" node_ref=list on:mousedown=|event| event.prevent_default()>
            {rows}
        </div>
    }
}

/// The folder that it is in, and its name, with the letters that matched.
fn marked(found: &FileMatch) -> (Vec<AnyView>, Vec<AnyView>) {
    let path = &found.path;
    let inner = path.strip_suffix('/').unwrap_or(path);
    let cut = inner.rfind('/').map_or(0, |slash| slash + 1);
    let name_at = path[..cut].chars().count();
    let show = |from: usize, text: &str| {
        let mut views = Vec::new();
        for (is_marked, run) in runs(text, from, &found.marks) {
            views.push(if is_marked {
                view! { <mark>{run}</mark> }.into_any()
            } else {
                run.into_any()
            });
        }
        views
    };
    (show(0, &path[..cut]), show(name_at, &path[cut..]))
}

/// `text`, whose first character has the index `from`, by what is marked.
fn runs(text: &str, from: usize, marks: &[u32]) -> Vec<(bool, String)> {
    let mut runs: Vec<(bool, String)> = Vec::new();
    for (at, c) in text.chars().enumerate() {
        let is_marked = marks.contains(&((from + at) as u32));
        match runs.last_mut() {
            Some((kind, run)) if *kind == is_marked => run.push(c),
            _ => runs.push((is_marked, c.to_string())),
        }
    }
    runs
}

/// Goes beside the other buttons of the prompt box.
#[component]
pub fn MentionButton(mentions: Mentions, disabled: Signal<bool>) -> impl IntoView {
    view! {
        <button
            type="button"
            class="btw-button mention-button"
            aria-label="Mention a file or folder"
            title="Mention a file or folder"
            disabled=disabled
            on:mousedown=|event| event.prevent_default()
            on:click=move |_| mentions.press()
        >
            "@"
        </button>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cursor is where the `|` is.
    fn word(text: &str) -> Option<(String, String)> {
        let (before, after) = text.split_once('|').unwrap();
        let text = [before, after].concat();
        let word = word_at(&text, utf16_len(before))?;
        Some((text[word.all].to_owned(), word.query))
    }

    fn some(all: &str, query: &str) -> Option<(String, String)> {
        Some((all.to_owned(), query.to_owned()))
    }

    #[test]
    fn the_word_at_the_cursor() {
        assert_eq!(word("@|"), some("@", ""));
        assert_eq!(word("see @src/ma| now"), some("@src/ma", "src/ma"));
        assert_eq!(
            word("see\n@src/ma|in.rs now"),
            some("@src/main.rs", "src/ma")
        );
        assert_eq!(
            word("\u{1f600} \u{e4}\u{3000}@\u{fc}b|er x"),
            some("@\u{fc}ber", "\u{fc}b")
        );
        for none in ["|@a", "a|", "me@example.org|", "@a |", "@a b|", "(@a|", "|"] {
            assert_eq!(word(none), None, "{none}");
        }
    }

    #[test]
    fn a_quoted_word_at_the_cursor() {
        assert_eq!(word("a @\"my d|"), some("@\"my d", "my d"));
        assert_eq!(
            word("a @\"my docs/|\" b"),
            some("@\"my docs/\"", "my docs/")
        );
        assert_eq!(word("@\"my |docs/\", b"), some("@\"my docs/\"", "my "));
        // Another quotation is left alone.
        assert_eq!(word("@\"my| and \"this\""), some("@\"my", "my"));
        assert_eq!(word("@\"my\" b|"), None);
        assert_eq!(word("@\"my\"|"), None);
        assert_eq!(word("@\"my\nb|"), None);
    }

    #[test]
    fn quotes_only_where_needed() {
        assert_eq!(mention("src/main.rs"), "@src/main.rs");
        assert_eq!(mention("crates/ui/"), "@crates/ui/");
        assert_eq!(mention(".github/a-b_c+d.yml"), "@.github/a-b_c+d.yml");
        assert_eq!(mention("with space.txt"), "@\"with space.txt\"");
        assert_eq!(mention("my docs/"), "@\"my docs/\"");
        for odd in ["a#L1", "a(1)", "\u{e9}t\u{e9}", "a-", "[id].tsx", "a:b"] {
            assert_eq!(mention(odd), format!("@\"{odd}\""));
        }
    }

    #[test]
    fn mentions_in_a_sent_message() {
        let found = |text| {
            let pieces = pieces(text);
            let whole: String = pieces.iter().map(|(_, piece)| *piece).collect();
            assert_eq!(whole, text);
            let mentions = pieces.into_iter().filter(|(is_mention, _)| *is_mention);
            mentions.map(|(_, piece)| piece).collect::<Vec<_>>()
        };
        assert_eq!(
            found("see @src/a.rs, @b/ and @\"c d\"."),
            ["@src/a.rs", "@b/", "@\"c d\""]
        );
        assert_eq!(
            found("ask @someone or me@example.org @ @. @\"open"),
            [""; 0]
        );
        assert_eq!(found("@\u{fc}.rs?"), ["@\u{fc}.rs"]);
    }

    #[test]
    fn marked_runs() {
        let run = |kind, text: &str| (kind, text.to_owned());
        assert_eq!(
            runs("m\u{e4}in", 4, &[5, 6]),
            [run(false, "m"), run(true, "\u{e4}i"), run(false, "n")]
        );
        assert!(runs("", 0, &[]).is_empty());
    }
}
