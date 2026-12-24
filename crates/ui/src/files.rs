//! The files of the Mac: a section over the chat, which stays behind it as it is.
//!
//! What a page shows of a file is text, or a picture, video or sound that the daemon knows
//! to be one. These, and downloads, come from an address with a ticket instead of the token.

mod upload;
mod view;

use leptos::html;
use leptos::prelude::*;
use protocol::{FileEntry, FileKind, FileName, FolderListing, TicketRequest};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;

use crate::api::{self, Failure};
use crate::attachments::{has_files, list};
use crate::copy::{Copier, CopyIcon};
use crate::dom::{local_time, page_origin, storage};
use crate::format;
use crate::icons::{Glyph, Icon};
use crate::opener;
use crate::panel::use_side;
use crate::state::{Cockpit, use_cockpit};
use upload::{UploadTray, Uploads};
use view::FileView;

/// Rows shown at once; a button adds more.
const ROWS: usize = 300;
const PLACE_KEY: &str = "cockpit.files.place";
const DATE_KEY: &str = "cockpit.files.by-date";
const HIDDEN_KEY: &str = "cockpit.files.hidden";
const USUAL: [&str; 3] = ["Desktop", "Documents", "Downloads"];

/// What a row has open below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Act {
    Choose,
    Rename,
    Trash,
}

#[derive(Clone, Copy)]
pub struct Files {
    cockpit: Cockpit,
    listing: RwSignal<Option<FolderListing>>,
    busy: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    filter: RwSignal<String>,
    by_date: RwSignal<bool>,
    hidden: RwSignal<bool>,
    /// The row in use, by name.
    row: RwSignal<Option<(String, Act)>>,
    naming_folder: RwSignal<bool>,
    /// The file on screen, with its folder.
    shown: RwSignal<Option<(String, FileEntry)>>,
    uploads: Uploads,
    /// Only the answer to the latest request counts.
    latest: StoredValue<u32>,
    /// What gets the focus back when a file is closed.
    before: StoredValue<Option<HtmlElement>, LocalStorage>,
}

fn join(folder: &str, name: &str) -> String {
    format!("{}/{name}", folder.trim_end_matches('/'))
}

/// The folders from home down to `path`, with their paths.
fn crumbs(home: &str, path: &str) -> Vec<(String, String)> {
    let mut all = vec![("Home".to_owned(), home.to_owned())];
    let mut at = home.to_owned();
    let inside = path.strip_prefix(home).unwrap_or_default();
    for name in inside.split('/').filter(|name| !name.is_empty()) {
        at = join(&at, name);
        all.push((name.to_owned(), at.clone()));
    }
    all
}

/// Those with `needle` in their name, in the order chosen; folders always come first.
fn arrange(entries: &[FileEntry], needle: &str, by_date: bool) -> Vec<FileEntry> {
    let needle = needle.trim().to_lowercase();
    let mut found: Vec<_> = entries
        .iter()
        .filter(|entry| entry.name.to_lowercase().contains(&needle))
        .cloned()
        .collect();
    if by_date {
        found.sort_by_key(|e| (e.kind != FileKind::Folder, std::cmp::Reverse(e.modified_ms)));
    }
    found
}

/// Where the section opens: where it was, if that was with the same project on screen.
fn start(remembered: Option<&str>, project: Option<String>) -> Option<String> {
    let (known, place) = remembered.and_then(|r| r.split_once('\n')).unzip();
    match (project, known) {
        (Some(project), Some(known)) if project != known => Some(project),
        (project, _) => place.map(str::to_owned).or(project),
    }
}

fn focus(selector: &str) {
    let found = document().query_selector(selector).ok().flatten();
    if let Some(element) = found.and_then(|e| e.dyn_into::<HtmlElement>().ok()) {
        let _ = element.focus();
    }
}

impl Files {
    pub fn new(cockpit: Cockpit) -> Self {
        let is_on = |key| storage::get(key).is_some();
        Self {
            cockpit,
            listing: RwSignal::new(None),
            busy: RwSignal::new(false),
            error: RwSignal::new(None),
            filter: RwSignal::new(String::new()),
            by_date: RwSignal::new(is_on(DATE_KEY)),
            hidden: RwSignal::new(is_on(HIDDEN_KEY)),
            row: RwSignal::new(None),
            naming_folder: RwSignal::new(false),
            shown: RwSignal::new(None),
            uploads: Uploads::new(),
            latest: StoredValue::new(0),
            before: StoredValue::new_local(None),
        }
    }

    fn project(self) -> Option<String> {
        let folder = self.cockpit.route.with_untracked(|r| r.folder.clone())?;
        untrack(|| self.cockpit.folder_path(&folder))
    }

    fn show(self) {
        self.cockpit.sidebar_open.set(false);
        self.cockpit.files_open.set(true);
        let place = start(storage::get(PLACE_KEY).as_deref(), self.project());
        let here = self.here();
        if place.is_none() || here != place {
            self.listing.set(None);
            self.shown.set(None);
        }
        self.go(place);
    }

    pub fn close(self) {
        self.cockpit.files_open.set(false);
        request_animation_frame(|| focus(".files-button"));
    }

    /// Closes what was opened last, and in the end the section.
    pub fn escape(self) {
        if !self.cockpit.files_open.get_untracked() {
            return;
        }
        if self.shown.with_untracked(Option::is_some) {
            self.close_file();
        } else if self.naming_folder.get_untracked() {
            self.naming_folder.set(false);
        } else if let Some((name, _)) = self.row.get_untracked() {
            self.close_row(&name);
        } else if !self.filter.with_untracked(String::is_empty) {
            self.filter.set(String::new());
        } else {
            self.close();
        }
    }

    fn here(self) -> Option<String> {
        self.listing
            .with_untracked(|l| Some(l.as_ref()?.path.clone()))
    }

    /// Says what went wrong. True if the page is still there.
    fn failed(self, failure: &Failure) {
        let text = match failure {
            Failure::NotFound => {
                "The daemon on the Mac is too old for this. Update it there.".into()
            }
            other => other.message(),
        };
        self.error.try_set(Some(text));
        self.cockpit.check(failure);
    }

    /// Lists a folder, or home. What is on screen stays until the answer is there.
    fn go(self, path: Option<String>) {
        self.error.set(None);
        self.load(path);
    }

    fn reload(self) {
        self.load(self.here());
    }

    fn load(self, path: Option<String>) {
        self.latest.update_value(|n| *n += 1);
        let request = self.latest.get_value();
        self.busy.set(true);
        spawn_local(async move {
            let Some(settings) = self.cockpit.settings.try_get_value() else {
                return;
            };
            let hidden = self.hidden.get_untracked();
            let mut result = api::files(&settings, path.as_deref(), hidden).await;
            // The place from last time may be gone.
            if let Err(failure @ Failure::Refused(_)) = &result
                && path.is_some()
                && self.listing.try_with_untracked(Option::is_none) == Some(true)
            {
                self.failed(failure);
                result = api::files(&settings, None, hidden).await;
            }
            if self.latest.try_get_value() != Some(request) {
                return;
            }
            self.busy.set(false);
            match result {
                Ok(listing) => self.arrived(listing),
                Err(failure) => self.failed(&failure),
            }
        });
    }

    fn arrived(self, listing: FolderListing) {
        let is_new = self.here().as_ref() != Some(&listing.path);
        let project = self.project().unwrap_or_default();
        storage::set(PLACE_KEY, &format!("{project}\n{}", listing.path));
        if is_new {
            self.filter.set(String::new());
            self.row.set(None);
            self.naming_folder.set(false);
        }
        self.listing.set(Some(listing));
        if is_new {
            request_animation_frame(|| {
                if let Ok(Some(list)) = document().query_selector(".files-list") {
                    list.set_scroll_top(0);
                }
                if let Ok(Some(crumbs)) = document().query_selector(".files .crumbs") {
                    crumbs.set_scroll_left(crumbs.scroll_width());
                }
            });
        }
    }

    fn open(self, entry: FileEntry) {
        let Some(here) = self.here() else { return };
        match entry.kind {
            FileKind::Folder => {
                self.go(Some(join(&here, &entry.name)));
                // The row goes away, and the focus with it.
                focus(".files-list");
            }
            _ => {
                let focused = document().active_element();
                self.before
                    .set_value(focused.and_then(|e| e.dyn_into().ok()));
                self.shown.set(Some((here, entry)));
            }
        }
    }

    fn close_file(self) {
        self.shown.set(None);
        let before = self.before.get_value();
        request_animation_frame(move || match before {
            Some(row) if row.is_connected() => {
                let _ = row.focus();
            }
            _ => focus(".files-list"),
        });
    }

    fn close_row(self, name: &str) {
        self.row.set(None);
        let name = name.to_owned();
        request_animation_frame(move || {
            let rows = document().query_selector_all(".file-more[data-name]");
            let Ok(rows) = rows else { return };
            let buttons = (0..rows.length()).filter_map(|i| rows.item(i)?.dyn_into().ok());
            let mut buttons = buttons.filter(|button: &HtmlElement| {
                button.get_attribute("data-name").as_ref() == Some(&name)
            });
            if let Some(button) = buttons.next() {
                let _ = button.focus();
            }
        });
    }

    /// Has the browser save a file. It takes it from the daemon piece by piece.
    fn download(self, path: String) {
        self.error.set(None);
        spawn_local(async move {
            let Some(settings) = self.cockpit.settings.try_get_value() else {
                return;
            };
            let wanted = TicketRequest {
                path,
                download: true,
                renew: None,
            };
            let ticket = match api::file_ticket(&settings, &wanted).await {
                Ok(ticket) => ticket,
                Err(failure) => return self.failed(&failure),
            };
            let link = document().create_element("a").ok();
            let link = link.and_then(|a| a.dyn_into::<web_sys::HtmlAnchorElement>().ok());
            if let (Some(link), Some(body)) = (link, document().body()) {
                link.set_href(&format!(
                    "{}{}",
                    settings.origin(&page_origin()),
                    ticket.url
                ));
                link.set_download("");
                let _ = body.append_child(&link);
                link.click();
                link.remove();
            }
        });
    }

    /// Makes or renames something in this folder, `from` being its name so far.
    fn give_name(self, from: Option<String>, name: String) {
        let name = name.trim().to_owned();
        let Some(here) = self.here().filter(|_| !name.is_empty()) else {
            return;
        };
        if from.as_ref() == Some(&name) {
            return self.close_row(&name);
        }
        self.error.set(None);
        spawn_local(async move {
            let Some(settings) = self.cockpit.settings.try_get_value() else {
                return;
            };
            let result = match &from {
                Some(from) => {
                    let path = join(&here, from);
                    api::rename_file(&settings, &FileName { path, name }).await
                }
                None => api::new_folder(&settings, &FileName { path: here, name }).await,
            };
            match result {
                Ok(_) => {
                    self.row.try_set(None);
                    self.naming_folder.try_set(false);
                    focus(".files-list");
                    self.reload();
                }
                Err(failure) => self.failed(&failure),
            }
        });
    }

    fn trash(self, name: String) {
        let Some(here) = self.here() else { return };
        self.error.set(None);
        spawn_local(async move {
            let Some(settings) = self.cockpit.settings.try_get_value() else {
                return;
            };
            match api::trash_file(&settings, join(&here, &name)).await {
                Ok(()) => {
                    self.row.try_set(None);
                    focus(".files-list");
                    self.reload();
                }
                Err(failure) => self.failed(&failure),
            }
        });
    }

    fn upload(self, files: Vec<(String, web_sys::Blob)>) {
        if let Some(here) = self.here() {
            self.uploads.add(self, &here, files);
        }
    }
}

fn use_files() -> Files {
    expect_context()
}

#[component]
pub fn FilesButton() -> impl IntoView {
    let cockpit = use_cockpit();
    let files = use_files();
    let side = use_side();
    let is_open = move || cockpit.files_open.get();
    view! {
        <button
            type="button"
            class="icon-button files-button"
            aria-label=move || if files.uploads.is_busy() { "Files, uploading" } else { "Files" }
            title="Files on the Mac"
            aria-pressed=move || is_open().to_string()
            class:has-shell=move || files.uploads.is_busy() && !is_open()
            on:click=move |_| {
                if cockpit.files_open.get_untracked() {
                    files.close();
                    return;
                }
                if untrack(|| side.is_covering()) {
                    side.close();
                }
                files.show();
            }
        >
            <Icon glyph=Glyph::Folder />
        </button>
    }
}

#[component]
pub fn FilesSection(covered: Signal<bool>) -> impl IntoView {
    let cockpit = use_cockpit();
    let files = use_files();
    let picker = NodeRef::<html::Input>::new();
    let dropping = RwSignal::new(false);
    let shows_file = Memo::new(move |_| files.shown.with(Option::is_some));
    let list_ref = NodeRef::<html::Div>::new();
    let limit = RwSignal::new(ROWS);
    Effect::new(move |once: Option<()>| {
        if let Some(list) = list_ref.get().filter(|_| once.is_none()) {
            let _ = list.focus();
        }
    });

    let here = Memo::new(move |_| files.listing.with(|l| Some(l.as_ref()?.path.clone())));
    let home = Memo::new(move |_| files.listing.with(|l| Some(l.as_ref()?.home.clone())));
    let trail = Memo::new(move |_| match (home.get(), here.get()) {
        (Some(home), Some(here)) => crumbs(&home, &here),
        _ => Vec::new(),
    });
    Effect::new(move || {
        here.track();
        files.filter.track();
        limit.set(ROWS);
    });
    let above = move || trail.with(|t| Some(t.get(t.len().checked_sub(2)?)?.1.clone()));
    let places = Memo::new(move |_| {
        let Some(home) = home.get() else {
            return Vec::new();
        };
        let usual = USUAL.map(|name| (name.to_owned(), join(&home, name)));
        let mut all = vec![("Home".to_owned(), home)];
        all.extend(usual);
        cockpit.folders.with(|folders| {
            let open = folders.value.as_deref().unwrap_or_default();
            let there = open.iter().filter(|folder| !folder.missing);
            all.extend(there.map(|folder| (opener::label(open, folder), folder.path.clone())));
        });
        all
    });
    let found = Memo::new(move |_| {
        files.listing.with(|listing| {
            listing.as_ref().map_or(Vec::new(), |listing| {
                arrange(&listing.entries, &files.filter.get(), files.by_date.get())
            })
        })
    });
    let note = move || {
        let (count, total) = files.listing.with(|l| {
            l.as_ref()
                .map_or((None, 0), |l| (Some(l.entries.len()), l.total as usize))
        });
        match count {
            None if files.error.with(Option::is_some) => None,
            None => Some("Loading\u{2026}".to_owned()),
            Some(0) => Some("This folder is empty.".into()),
            Some(_) if found.with(Vec::is_empty) => Some("Nothing matches.".into()),
            Some(count) if count < total => Some(format!(
                "Only the first {count} of {total} by name are listed."
            )),
            Some(_) => None,
        }
    };
    let toggle = |signal: RwSignal<bool>, key: &str| {
        let on = !signal.get_untracked();
        signal.set(on);
        storage::set(key, if on { "on" } else { "" });
    };

    let on_drag = move |event: web_sys::DragEvent| {
        if let Some(transfer) = event.data_transfer().filter(has_files) {
            event.prevent_default();
            event.stop_propagation();
            transfer.set_drop_effect("copy");
            dropping.set(true);
        }
    };
    let on_leave = move |event: web_sys::DragEvent| {
        let section = event.current_target();
        let section = section.and_then(|t| t.dyn_into::<web_sys::Node>().ok());
        let to = event.related_target();
        let to = to.and_then(|t| t.dyn_into::<web_sys::Node>().ok());
        if !section.is_some_and(|section| to.is_some() && section.contains(to.as_ref())) {
            dropping.set(false);
        }
    };
    let on_drop = move |event: web_sys::DragEvent| {
        dropping.set(false);
        if let Some(transfer) = event.data_transfer().filter(has_files) {
            event.prevent_default();
            event.stop_propagation();
            files.upload(list(transfer.files()));
        }
    };
    let on_pick = move |_| {
        if let Some(picker) = picker.get_untracked() {
            files.upload(list(picker.files()));
            // The same file can be chosen again.
            picker.set_value("");
        }
    };
    let on_keydown = move |event: web_sys::KeyboardEvent| {
        let step: i64 = match event.key().as_str() {
            "ArrowDown" => 1,
            "ArrowUp" => -1,
            _ => return,
        };
        let Some(rows) = list_ref
            .get_untracked()
            .and_then(|list| list.query_selector_all(".file-open").ok())
        else {
            return;
        };
        event.prevent_default();
        let focused = document().active_element();
        let count = i64::from(rows.length());
        let at = (0..count).find(|&i| rows.item(i as u32).as_ref() == focused.as_deref());
        let next = at.map_or(0, |at| (at + step).clamp(0, count - 1));
        let next = rows.item(next.max(0) as u32);
        if let Some(row) = next.and_then(|row| row.dyn_into::<HtmlElement>().ok()) {
            let _ = row.focus();
        }
    };

    view! {
        <section
            class="files"
            aria-labelledby="files-title"
            inert=covered
            class:is-dropping=dropping
            on:dragover=on_drag
            on:dragleave=on_leave
            on:drop=on_drop
        >
            <div class="files-page" inert=shows_file>
                <div class="files-head">
                    <h2 id="files-title">"Files"</h2>
                    <button type="button" class="button is-quiet" disabled=move || here.with(Option::is_none) on:click=move |_| files.naming_folder.set(true)>
                        <Icon glyph=Glyph::Plus />
                        "New folder"
                    </button>
                    <button type="button" class="button" disabled=move || here.with(Option::is_none) on:click=move |_| {
                        if let Some(picker) = picker.get_untracked() {
                            picker.click();
                        }
                    }>
                        <Icon glyph=Glyph::Upload />
                        "Upload"
                    </button>
                    <input type="file" multiple hidden node_ref=picker aria-hidden="true" tabindex="-1" on:change=on_pick />
                    <button type="button" class="icon-button" aria-label="Close the files" title="Close (Esc)" on:click=move |_| files.close()>
                        <Icon glyph=Glyph::Close />
                    </button>
                </div>
                <nav class="files-places" aria-label="Places">
                    <For each=move || places.get() key=Clone::clone let:place>
                        {
                            let path = place.1.clone();
                            let is_here = move || here.with(|here| here.as_ref() == Some(&path));
                            view! {
                                <button type="button" class="files-place" aria-current=move || is_here().then_some("location") on:click=move |_| files.go(Some(place.1.clone()))>
                                    {place.0}
                                </button>
                            }
                        }
                    </For>
                </nav>
                <div class="crumb-bar">
                    <button type="button" class="icon-button crumb-up" aria-label="Up one folder" title="Up one folder" disabled=move || above().is_none() on:click=move |_| {
                        if let Some(above) = untrack(above) {
                            files.go(Some(above));
                        }
                    }>
                        <Icon glyph=Glyph::ArrowDown />
                    </button>
                    <nav class="crumbs" aria-label="Where you are">
                        {move || {
                            let trail = trail.get();
                            let last = trail.len().saturating_sub(1);
                            trail.into_iter().enumerate().map(|(nth, (name, path))| view! {
                                {(nth > 0).then(|| view! { <span class="crumb-slash" aria-hidden="true">"/"</span> })}
                                <button type="button" class="crumb" aria-current=(nth == last).then_some("location") on:click=move |_| files.go(Some(path.clone()))>
                                    {name}
                                </button>
                            }).collect_view()
                        }}
                    </nav>
                    <button type="button" class="icon-button" aria-label="Reload this folder" title="Reload" on:click=move |_| { files.error.set(None); files.reload() }>
                        <Icon glyph=Glyph::Restart />
                    </button>
                </div>
                <div class="files-tools">
                    <div class="filter">
                        <Icon glyph=Glyph::Search />
                        <input
                            type="search"
                            placeholder="Filter by name"
                            aria-label="Filter this folder by name"
                            autocomplete="off"
                            autocapitalize="off"
                            spellcheck="false"
                            prop:value=files.filter
                            on:input=move |event| files.filter.set(event_target_value(&event))
                            on:keydown=on_keydown
                        />
                    </div>
                    <button type="button" class="files-toggle" title="Change the order" on:click=move |_| toggle(files.by_date, DATE_KEY)>
                        <span class="visually-hidden">"Sorted "</span>
                        {move || if files.by_date.get() { "By date" } else { "By name" }}
                    </button>
                    <button type="button" class="files-toggle" aria-pressed=move || files.hidden.get().to_string() title="Show hidden files" on:click=move |_| { toggle(files.hidden, HIDDEN_KEY); files.reload() }>
                        "Hidden"
                    </button>
                </div>
                {move || files.error.get().filter(|_| !shows_file.get()).map(|error| view! { <ErrorLine error=error /> })}
                <div class="files-list" node_ref=list_ref tabindex="-1" role="region" aria-label="Contents of the folder" aria-busy=move || files.busy.get().to_string() on:keydown=on_keydown>
                    <Show when=move || files.naming_folder.get()>
                        <NameForm name=String::new() label="Name of the new folder" button="Create" on_done=move |name| files.give_name(None, name) on_cancel=move || files.naming_folder.set(false) />
                    </Show>
                    <ul>
                        <For
                            each=move || found.with(|found| found.iter().take(limit.get()).cloned().collect::<Vec<_>>())
                            key=|entry| (entry.name.clone(), entry.kind, entry.size, entry.modified_ms)
                            let:entry
                        >
                            <Row entry=entry />
                        </For>
                    </ul>
                    {move || found.with(Vec::len).checked_sub(limit.get()).filter(|left| *left > 0).map(|left| view! {
                        <button type="button" class="button files-more" on:click=move |_| limit.update(|limit| *limit += ROWS)>
                            {format!("Show more ({left} left)")}
                        </button>
                    })}
                    {move || note().map(|text| view! { <p class="files-note" role="status">{text}</p> })}
                </div>
                <UploadTray uploads=files.uploads />
            </div>
            {move || files.shown.get().map(|(folder, entry)| view! { <FileView folder=folder entry=entry /> })}
            <div class="files-drop" aria-hidden="true">"Drop to upload into this folder"</div>
        </section>
    }
}

#[component]
fn ErrorLine(error: String) -> impl IntoView {
    let files = use_files();
    view! {
        <div class="error-box" role="alert">
            <Icon glyph=Glyph::Alert />
            <span>{error}</span>
            <button type="button" class="icon-button" aria-label="Dismiss" on:click=move |_| files.error.set(None)>
                <Icon glyph=Glyph::Close />
            </button>
        </div>
    }
}

/// How long the name is without its extension, which is what one wants to change.
fn stem(name: &str) -> u32 {
    let end = name.rfind('.').filter(|at| *at > 0).unwrap_or(name.len());
    name[..end].encode_utf16().count() as u32
}

#[component]
fn NameForm(
    name: String,
    label: &'static str,
    button: &'static str,
    on_done: impl Fn(String) + 'static,
    on_cancel: impl Fn() + 'static,
) -> impl IntoView {
    let field = NodeRef::<html::Input>::new();
    let end = stem(&name);
    Effect::new(move || {
        if let Some(field) = field.get() {
            let _ = field.focus();
            let _ = field.set_selection_range(0, end);
        }
    });
    let submit = move |event: web_sys::SubmitEvent| {
        event.prevent_default();
        if let Some(field) = field.get_untracked() {
            on_done(field.value());
        }
    };
    view! {
        <form class="file-name-form" on:submit=submit>
            <input node_ref=field aria-label=label value=name autocomplete="off" autocapitalize="off" spellcheck="false" enterkeyhint="done" maxlength="255" />
            <button type="button" class="button is-quiet" on:click=move |_| on_cancel()>"Cancel"</button>
            <button type="submit" class="button is-primary">{button}</button>
        </form>
    }
}

fn facts(entry: &FileEntry, now: u64) -> String {
    let age = match entry.modified_ms {
        0 => String::new(),
        at => format::age(now, at),
    };
    match entry.kind {
        FileKind::File => format!("{} \u{b7} {age}", format::size(entry.size)),
        FileKind::Folder => age,
        FileKind::Other => "cannot be opened here".into(),
    }
}

#[component]
fn Row(entry: FileEntry) -> impl IntoView {
    let files = use_files();
    let name = StoredValue::new(entry.name.clone());
    let act = Memo::new(move |_| {
        files.row.with(|row| {
            let (open, act) = row.as_ref()?;
            name.with_value(|name| open == name).then_some(*act)
        })
    });
    let set = move |act: Act| files.row.set(Some((name.get_value(), act)));
    let path = move || files.here().map(|here| join(&here, &name.get_value()));
    let copier = Copier::new();
    let kind = entry.kind;
    // The clock of the page would redraw every row each second.
    let facts = facts(&entry, files.cockpit.now.get_untracked());
    let date = local_time(entry.modified_ms);
    let is_hidden = entry.hidden;
    let label = format!("Actions for {}", entry.name);
    let shown_name = entry.name.clone();

    let below = move |act: Act| {
        match act {
        Act::Choose => view! {
            <div class="file-acts">
                {(kind == FileKind::File).then(|| view! {
                    <button type="button" class="button" on:click=move |_| if let Some(path) = path() { files.download(path) }>
                        <Icon glyph=Glyph::Download />
                        "Download"
                    </button>
                })}
                <button type="button" class="button" on:click=move |_| if let Some(path) = path() { copier.copy(path) }>
                    <CopyIcon copier=copier />
                    "Copy path"
                    <span class="visually-hidden" role="status">
                        {move || copier.result().map(|done| if done { "Copied" } else { "Copy failed" })}
                    </span>
                </button>
                <button type="button" class="button" on:click=move |_| set(Act::Rename)>
                    <Icon glyph=Glyph::Pencil />
                    "Rename"
                </button>
                <button type="button" class="button" on:click=move |_| set(Act::Trash)>
                    <Icon glyph=Glyph::Trash />
                    "Move to Trash"
                </button>
            </div>
        }
        .into_any(),
        Act::Rename => view! {
            <NameForm
                name=name.get_value()
                label="New name"
                button="Rename"
                on_done=move |new| files.give_name(Some(name.get_value()), new)
                on_cancel=move || files.close_row(&name.get_value())
            />
        }
        .into_any(),
        Act::Trash => {
            let confirm = NodeRef::<html::Button>::new();
            Effect::new(move || {
                if let Some(button) = confirm.get() {
                    let _ = button.focus();
                }
            });
            view! {
                <div class="file-acts" role="group" aria-label="Move to Trash">
                    <span class="file-ask">"Move to the Trash of the Mac?"</span>
                    <button type="button" class="button is-quiet" on:click=move |_| files.close_row(&name.get_value())>"Cancel"</button>
                    <button type="button" class="button is-primary" node_ref=confirm on:click=move |_| files.trash(name.get_value())>"Move to Trash"</button>
                </div>
            }
            .into_any()
        }
    }
    };
    view! {
        <li class="file" class:is-hidden=is_hidden class:is-used=move || act.get().is_some()>
            <div class="file-row">
                <button type="button" class="file-open" disabled=kind == FileKind::Other on:click=move |_| files.open(entry.clone())>
                    <Icon glyph=if kind == FileKind::Folder { Glyph::Folder } else { Glyph::File } />
                    <span class="file-name">{shown_name}</span>
                    <span class="file-facts" title=date>{facts}</span>
                </button>
                <button
                    type="button"
                    class="icon-button file-more"
                    data-name=name.get_value()
                    aria-label=label
                    title="Actions"
                    aria-expanded=move || act.get().is_some().to_string()
                    on:click=move |_| if act.get_untracked().is_some() { files.row.set(None) } else { set(Act::Choose) }
                >
                    <Icon glyph=Glyph::More />
                </button>
            </div>
            {move || act.get().map(below)}
        </li>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places() {
        let names = |path| -> Vec<_> { crumbs("/h/me", path).into_iter().map(|c| c.1).collect() };
        assert_eq!(names("/h/me"), ["/h/me"]);
        assert_eq!(names("/h/me/a/b"), ["/h/me", "/h/me/a", "/h/me/a/b"]);

        let project = || Some("/h/me/app".to_owned());
        assert_eq!(start(None, None), None);
        assert_eq!(start(None, project()), project());
        let known = Some("/h/me/app\n/h/me/app/src");
        assert_eq!(start(known, project()).as_deref(), Some("/h/me/app/src"));
        assert_eq!(start(known, Some("/x".into())).as_deref(), Some("/x"));
        assert_eq!(start(known, None).as_deref(), Some("/h/me/app/src"));
    }

    #[test]
    fn order() {
        let entry = |name: &str, kind, modified_ms| FileEntry {
            name: name.into(),
            kind,
            size: 0,
            modified_ms,
            hidden: false,
        };
        let all = [
            entry("dir", FileKind::Folder, 1),
            entry("Alpha.txt", FileKind::File, 2),
            entry("beta.txt", FileKind::File, 3),
        ];
        let names = |needle: &str, by_date| -> Vec<String> {
            let found = arrange(&all, needle, by_date);
            found.into_iter().map(|entry| entry.name).collect()
        };
        assert_eq!(names("", false), ["dir", "Alpha.txt", "beta.txt"]);
        assert_eq!(names("", true), ["dir", "beta.txt", "Alpha.txt"]);
        assert_eq!(names(" alp", true), ["Alpha.txt"]);
        assert_eq!(
            (stem("a.tar.gz"), stem(".env"), stem("\u{1f600}.x")),
            (5, 4, 2)
        );
    }
}
