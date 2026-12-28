//! Text in the files of the project, as the other half of the search box of the Explorer.

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{FileHits, LineHit, TextHits, TextQuery};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{AbortController, Element, HtmlElement, HtmlInputElement};

use crate::api::{self, Failure, REQUEST_TIMEOUT_MS};
use crate::changes::folder_on_screen;
use crate::dom::sleep;
use crate::files::Files;
use crate::filetypes::TypeIcon;
use crate::icons::{Glyph, Icon};
use crate::left::{self, Page};
use crate::markdown::escape;
use crate::route::encode;
use crate::state::{Cockpit, use_cockpit};

const PAUSE_MS: u32 = 250;
/// Lines of one file at first.
const LINES: usize = 20;
const FIELD: &str = ".tree-head + .filter input";
const ROWS: &str = ".text-hits .tree-open, .text-hits .text-line";

/// Lives as long as the page, so that what was found is still there after a look elsewhere.
#[derive(Clone, Copy)]
pub struct TextSearch {
    cockpit: Cockpit,
    /// Of the search box, whichever half it serves.
    pub text: RwSignal<String>,
    /// Whether it looks into the files, and not at their names.
    pub on: RwSignal<bool>,
    /// The text in it is not used.
    options: RwSignal<TextQuery>,
    narrows: RwSignal<bool>,
    /// With the folder that it was found in.
    found: RwSignal<Option<(String, TextHits)>>,
    error: RwSignal<Option<String>>,
    busy: RwSignal<bool>,
    /// Counts what the user wants, so that late answers can be dropped.
    latest: RwSignal<u32>,
    again: RwSignal<u32>,
    asking: StoredValue<Option<AbortController>, LocalStorage>,
}

impl TextSearch {
    pub fn new(cockpit: Cockpit) -> Self {
        Self {
            cockpit,
            text: RwSignal::default(),
            on: RwSignal::new(false),
            options: RwSignal::default(),
            narrows: RwSignal::new(false),
            found: RwSignal::new(None),
            error: RwSignal::new(None),
            busy: RwSignal::new(false),
            latest: RwSignal::new(0),
            again: RwSignal::new(0),
            asking: StoredValue::new_local(None),
        }
    }

    /// Whether what was found takes the place of the tree. Tracks it.
    pub fn is_shown(self) -> bool {
        self.on.get() && self.text.with(|text| !text.trim().is_empty())
    }

    /// Brings the search up from anywhere, ready to type.
    pub fn show(self) {
        self.on.set(true);
        left::show(self.cockpit, Page::Explorer);
        request_animation_frame(|| {
            if let Some(field) = find(FIELD).and_then(|f| f.dyn_into::<HtmlInputElement>().ok()) {
                let _ = field.focus();
                field.select();
            }
        });
    }

    /// Tracks all that a search depends on.
    fn wanted(self) -> Option<(String, TextQuery, u32)> {
        let folder = folder_on_screen(self.cockpit)?;
        let query = TextQuery {
            text: self.text.get(),
            ..self.options.get()
        };
        self.is_shown().then(|| (folder, query, self.again.get()))
    }

    /// Drops the search that is under way. The Mac stops it as well.
    fn stop(self) {
        self.latest.update(|n| *n += 1);
        self.busy.set(false);
        let asking = self.asking.try_update_value(Option::take).flatten();
        if let Some(asking) = asking {
            asking.abort();
        }
    }

    fn start(self, wanted: Option<(String, TextQuery, u32)>) {
        self.stop();
        self.error.set(None);
        let Some((folder, query, _)) = wanted else {
            return self.found.set(None);
        };
        let is_elsewhere = |found: &Option<(String, TextHits)>| {
            found.as_ref().is_some_and(|(place, _)| *place != folder)
        };
        if self.found.with_untracked(is_elsewhere) {
            self.found.set(None);
        }
        self.busy.set(true);
        let ask = self.latest.get_untracked();
        let is_latest = move || self.latest.try_get_untracked() == Some(ask);
        spawn_local(async move {
            sleep(PAUSE_MS).await;
            let Some(settings) = self.cockpit.settings.try_get_value() else {
                return;
            };
            let Some(asking) = AbortController::new().ok().filter(|_| is_latest()) else {
                return;
            };
            self.asking.set_value(Some(asking.clone()));
            let signal = asking.signal();
            spawn_local(async move {
                sleep(REQUEST_TIMEOUT_MS).await;
                asking.abort();
            });
            let path = format!("/api/folders/{}/search", encode(&folder));
            let json = serde_json::to_string(&query).ok();
            let result = api::exchange_until(&settings, "POST", &path, json, &signal).await;
            if !is_latest() {
                return;
            }
            self.busy.set(false);
            match result {
                Ok(hits) => self.found.set(Some((folder, hits))),
                Err(failure) => {
                    self.found.set(None);
                    self.error.set(Some(match failure {
                        Failure::NotFound => {
                            format!(
                                "cockpit on {} is too old for this. Update it there.",
                                crate::host::current().name
                            )
                        }
                        ref other => other.message(),
                    }));
                    self.cockpit.check(&failure);
                }
            }
        });
    }

    /// Keys of the search box while it looks into the files.
    pub fn on_key(self, event: &ev::KeyboardEvent) {
        if !self.on.get_untracked() || event.is_composing() {
            return;
        }
        match event.key().as_str() {
            "Enter" => self.again.update(|n| *n += 1),
            "ArrowDown" => {
                event.prevent_default();
                if let Some(row) = find(ROWS).and_then(|row| row.dyn_into::<HtmlElement>().ok()) {
                    let _ = row.focus();
                }
            }
            _ => {}
        }
    }

    pub fn placeholder(self) -> &'static str {
        match self.on.get() {
            true => "Search text",
            false => "Search files",
        }
    }
}

fn find(selector: &str) -> Option<Element> {
    document().query_selector(selector).ok().flatten()
}

/// `12,345`
fn grouped(count: u32) -> String {
    let digits = count.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn counted(count: u32, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{} {noun}{plural}", grouped(count))
}

/// What to know about a result: how much there is, and what is not in it.
fn summary(hits: &TextHits) -> String {
    let files = counted(hits.files.len() as u32, "file");
    let mut words = vec![match hits {
        TextHits { lines: 0, .. } => "Nothing found.".to_owned(),
        TextHits { cut: true, .. } => format!(
            "First {} shown, in {files}. Type more to find less.",
            counted(hits.lines, "line")
        ),
        _ => format!("{} in {files}", counted(hits.lines, "line")),
    }];
    if hits.timed_out {
        words.push("Not all files were read, as it took too long.".into());
    }
    if hits.private > 0 {
        let files = counted(hits.private, "file");
        let were = if hits.private == 1 { "was" } else { "were" };
        words.push(format!("{files} that may hold keys {were} left out."));
    }
    if hits.long_lines > 0 {
        let lines = counted(hits.long_lines, "very long line");
        let were = if hits.long_lines == 1 { "was" } else { "were" };
        words.push(format!("{lines} {were} left out."));
    }
    let end = if words.len() > 1 && !words[0].ends_with('.') {
        "."
    } else {
        ""
    };
    words[0] += end;
    words.join(" ")
}

/// The text of a line, divided where matches begin and end.
fn pieces(hit: &LineHit) -> Vec<(bool, String)> {
    let chars: Vec<char> = hit.text.chars().collect();
    let part = |from: usize, to: usize| chars[from..to].iter().collect::<String>();
    let mut pieces = Vec::new();
    let mut done = 0;
    for &(start, end) in &hit.marks {
        let (start, end) = (start as usize, (end as usize).min(chars.len()));
        if start < done || start >= end {
            continue;
        }
        if done < start {
            pieces.push((false, part(done, start)));
        }
        pieces.push((true, part(start, end)));
        done = end;
    }
    if done < chars.len() {
        pieces.push((false, part(done, chars.len())));
    }
    pieces
}

/// The line without most of what stands before the first match, if that would push the match
/// out of a narrow list.
fn shortened(hit: &LineHit) -> LineHit {
    const FITS: u32 = 26;
    const KEPT: u32 = 10;
    let mut hit = hit.clone();
    if let Some(&(start, end)) = hit.marks.first()
        && end > FITS
        && start > KEPT
    {
        let gone = start - KEPT;
        let rest = hit.text.chars().skip(gone as usize + 1);
        hit.text = std::iter::once('\u{2026}').chain(rest).collect();
        for (start, end) in &mut hit.marks {
            (*start, *end) = (start.saturating_sub(gone), end.saturating_sub(gone));
        }
    }
    hit
}

/// The first match, and what stands before it in the line.
fn first_match(hit: &LineHit) -> Option<(String, String)> {
    let pieces = pieces(hit);
    let at = pieces.iter().position(|(is_match, _)| *is_match)?;
    let before = pieces[..at].iter().map(|(_, text)| text.as_str());
    let before: String = before.collect();
    let before = before.trim_start_matches('\u{2026}').to_owned();
    Some((before, pieces[at].1.clone()))
}

/// Marks the match in the line that the file was opened at, and brings it on screen, as the
/// line may be longer than that.
async fn mark_in_file(before: String, found: String) {
    for _ in 0..40 {
        sleep(75).await;
        let Some(line) = find(".file-view.is-alone mark.file-line") else {
            continue;
        };
        let text = line.text_content().unwrap_or_default();
        let Some(at) = text.find(&format!("{before}{found}")) else {
            continue;
        };
        let (start, end) = (at + before.len(), at + before.len() + found.len());
        line.set_inner_html(&format!(
            "{}<b class=\"text-found\">{}</b>{}",
            escape(&text[..start]),
            escape(&text[start..end]),
            escape(&text[end..])
        ));
        if let Ok(Some(found)) = line.query_selector(".text-found") {
            let options = web_sys::ScrollIntoViewOptions::new();
            options.set_block(web_sys::ScrollLogicalPosition::Center);
            options.set_inline(web_sys::ScrollLogicalPosition::Nearest);
            found.scroll_into_view_with_scroll_into_view_options(&options);
        }
        return;
    }
}

/// Whether the search box finds files by their names or by what is in them. Within the box.
#[component]
pub fn SearchKind() -> impl IntoView {
    let search: TextSearch = expect_context();
    let choice = move |on: bool, glyph: Glyph, name: &'static str| {
        let choose = move |_| {
            search.on.set(on);
            if let Some(field) = find(FIELD).and_then(|f| f.dyn_into::<HtmlElement>().ok()) {
                let _ = field.focus();
            }
        };
        view! {
            <button type="button" class="icon-button" aria-label=name title=name aria-pressed=move || (search.on.get() == on).to_string() on:click=choose>
                <Icon glyph=glyph />
            </button>
        }
    };
    view! {
        <span class="search-kind" role="group" aria-label="Search for">
            {choice(false, Glyph::File, "Search file names")}
            {choice(true, Glyph::Text, "Search text in files")}
        </span>
    }
}

/// How to search for text, below the search box.
#[component]
pub fn TextOptions() -> impl IntoView {
    let search: TextSearch = expect_context();
    let option = move |sign: &'static str,
                       name: &'static str,
                       part: fn(&mut TextQuery) -> &mut bool| {
        let is_on = move || search.options.with(|options| *part(&mut options.clone()));
        let toggle = move |_| {
            search.options.update(|options| {
                let part = part(options);
                *part = !*part;
            });
        };
        view! {
            <button type="button" class="icon-button text-option" aria-label=name title=name aria-pressed=move || is_on().to_string() on:click=toggle>{sign}</button>
        }
    };
    let narrow = move |_| {
        let on = !search.narrows.get_untracked();
        search.narrows.set(on);
        if !on {
            search.options.update(|options| options.within.clear());
        }
    };
    let field = NodeRef::<html::Input>::new();
    Effect::new(move || {
        if let Some(field) = field.get()
            && search
                .options
                .with_untracked(|options| options.within.is_empty())
        {
            let _ = field.focus();
        }
    });
    view! {
        <Show when=move || search.on.get()>
            <div class="text-options" role="group" aria-label="Options">
                {option("Aa", "Match case", |options| &mut options.match_case)}
                {option("ab", "Whole word", |options| &mut options.whole_word)}
                {option(".*", "Regular expression", |options| &mut options.regex)}
                <button type="button" class="icon-button text-option" aria-label="Only in some folders or files" title="Only in some folders or files" aria-pressed=move || search.narrows.get().to_string() on:click=narrow>
                    <Icon glyph=Glyph::Folder />
                </button>
            </div>
        </Show>
        <Show when=move || search.on.get() && search.narrows.get()>
            <div class="filter text-within">
                <Icon glyph=Glyph::Folder />
                <input
                    node_ref=field
                    type="search"
                    placeholder="Only in: src, *.rs, !tests"
                    aria-label="Only in these folders or files, divided by commas. An exclamation mark leaves one out."
                    autocomplete="off"
                    autocapitalize="off"
                    spellcheck="false"
                    maxlength="500"
                    prop:value=move || search.options.with(|options| options.within.clone())
                    on:input=move |event| search.options.update(|options| options.within = event_target_value(&event))
                />
            </div>
        </Show>
    }
}

/// What was found, in the place of the tree.
#[component]
pub fn TextResults() -> impl IntoView {
    let search: TextSearch = expect_context();
    let wanted = Memo::new(move |_| search.wanted());
    Effect::new(move || search.start(wanted.get()));
    on_cleanup(move || {
        search.stop();
        // A search for names starts afresh, as it is over when its file is open.
        if !search.on.get_untracked() {
            search.text.set(String::new());
        }
    });
    let note = move || {
        if let Some(error) = search.error.get() {
            return error;
        }
        search.found.with(|found| match found {
            Some((_, hits)) => summary(hits),
            None if search.busy.get() => "Searching\u{2026}".into(),
            None => String::new(),
        })
    };
    let on_key = move |event: ev::KeyboardEvent| {
        let step: i64 = match event.key().as_str() {
            "ArrowDown" => 1,
            "ArrowUp" => -1,
            _ => return,
        };
        let Ok(rows) = document().query_selector_all(ROWS) else {
            return;
        };
        event.prevent_default();
        let focused = document().active_element();
        let count = i64::from(rows.length());
        let at = (0..count).find(|&i| rows.item(i as u32).as_ref() == focused.as_deref());
        let next = at.map_or(0, |at| at + step);
        let next = match next {
            -1 => find(FIELD),
            next => rows.item(next as u32).and_then(|row| row.dyn_into().ok()),
        };
        if let Some(next) = next.and_then(|next| next.dyn_into::<HtmlElement>().ok()) {
            let _ = next.focus();
        }
    };
    view! {
        <Show when=move || search.is_shown()>
            <div class="text-hits" role="region" aria-label="Found in files" aria-busy=move || search.busy.get().to_string() on:keydown=on_key>
                <p class="text-note" role="status">{note}</p>
                {move || search.found.get().map(|(folder, hits)| {
                    hits.files.into_iter().map(|file| view! { <FileGroup folder=folder.clone() file=file /> }).collect_view()
                })}
            </div>
        </Show>
    }
}

#[component]
fn FileGroup(folder: String, file: FileHits) -> impl IntoView {
    let cockpit = use_cockpit();
    let files: Files = expect_context();
    let open = RwSignal::new(true);
    let whole = RwSignal::new(false);
    let FileHits { path, lines } = file;
    let count = lines.len();
    let (parents, name) = path.rsplit_once('/').unwrap_or(("", &path));
    let (parents, name) = (parents.to_owned(), name.to_owned());
    let full = untrack(|| cockpit.folder_path(&folder)).map(|root| format!("{root}/{path}"));
    let full = StoredValue::new(full);
    let lines = StoredValue::new(lines);
    let go = move |at: usize| {
        let Some(full) = full.get_value() else { return };
        let hit = lines.with_value(|lines| lines[at].clone());
        cockpit.changes.close();
        files.open_at(full, Some(hit.line as usize));
        if let Some((before, found)) = first_match(&hit) {
            spawn_local(mark_in_file(before, found));
        }
    };
    let row = move |(at, hit): (usize, LineHit)| {
        let parts = pieces(&shortened(&hit))
            .into_iter()
            .map(|(is_match, text)| match is_match {
                true => view! { <mark>{text}</mark> }.into_any(),
                false => text.into_any(),
            });
        view! {
            <li>
                <button type="button" class="text-line" on:click=move |_| go(at)>
                    <span class="text-number">{hit.line}</span>
                    <span class="text-part">{parts.collect_view()}</span>
                </button>
            </li>
        }
    };
    view! {
        <section class="text-file">
            <div class="tree-row">
                <button type="button" class="tree-open" title=path.clone() aria-expanded=move || open.get().to_string() on:click=move |_| open.update(|open| *open = !*open)>
                    <span class="tree-turn" class:is-open=open><Icon glyph=Glyph::Chevron /></span>
                    <TypeIcon name=name.clone() is_folder=false />
                    <span class="tree-name">{name}</span>
                    <span class="tree-parents">{parents}</span>
                    <span class="text-count" aria-label=counted(count as u32, "line")>{count}</span>
                </button>
            </div>
            <Show when=move || open.get()>
                <ul>
                    {move || {
                        let shown = if whole.get() { count } else { LINES };
                        lines.get_value().into_iter().enumerate().take(shown).map(row).collect_view()
                    }}
                </ul>
                <Show when=move || { count > LINES && !whole.get() }>
                    <button type="button" class="tree-more text-more" on:click=move |_| whole.set(true)>
                        {format!("Show {} more", count - LINES)}
                    </button>
                </Show>
            </Show>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(text: &str, marks: &[(u32, u32)]) -> LineHit {
        LineHit {
            line: 1,
            text: text.into(),
            marks: marks.to_vec(),
        }
    }

    #[test]
    fn marked_pieces() {
        let line = hit("\u{e4} total, total", &[(2, 7), (9, 14)]);
        let marked: Vec<_> = pieces(&line).into_iter().map(|p| (p.0, p.1)).collect();
        let expected = [
            (false, "\u{e4} "),
            (true, "total"),
            (false, ", "),
            (true, "total"),
        ];
        assert_eq!(marked, expected.map(|(is, text)| (is, text.to_owned())));
        // Whatever a newer daemon may send, it does not break the page.
        for odd in [&[(5, 2)][..], &[(0, 99)], &[(50, 60)], &[(0, 3), (1, 2)]] {
            let whole: String = pieces(&hit("abcd", odd)).into_iter().map(|p| p.1).collect();
            assert_eq!(whole, "abcd");
        }
        let cut = hit("\u{2026}let total", &[(5, 10)]);
        let found = first_match(&cut).unwrap();
        assert_eq!(found, ("let ".to_owned(), "total".to_owned()));
        assert_eq!(first_match(&hit("x", &[])), None);
        let far = shortened(&hit(&format!("{}total", "a".repeat(30)), &[(30, 35)]));
        assert_eq!(far.text, "\u{2026}aaaaaaaaatotal");
        assert!(pieces(&far).contains(&(true, "total".to_owned())));
        let near = hit("let total", &[(4, 9)]);
        assert_eq!(shortened(&near), near);
    }

    #[test]
    fn words_for_a_result() {
        let file = FileHits {
            path: "a".into(),
            lines: Vec::new(),
        };
        let mut hits = TextHits::default();
        assert_eq!(summary(&hits), "Nothing found.");
        hits.files = vec![file.clone()];
        hits.lines = 1;
        assert_eq!(summary(&hits), "1 line in 1 file");
        hits.private = 2;
        assert_eq!(
            summary(&hits),
            "1 line in 1 file. 2 files that may hold keys were left out."
        );
        hits = TextHits {
            files: vec![file.clone(), file],
            lines: 1000,
            cut: true,
            ..TextHits::default()
        };
        assert_eq!(
            summary(&hits),
            "First 1,000 lines shown, in 2 files. Type more to find less."
        );
        assert_eq!(grouped(1_234_567), "1,234,567");
    }
}
