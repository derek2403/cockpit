//! The files of the project on screen as a tree. A folder is asked for when it is opened, and
//! again when Claude has finished a run or the user wants it, never by the clock.

use std::collections::{HashMap, HashSet};

use leptos::html;
use leptos::prelude::*;
use protocol::{FileEntry, FileKind, FileMatch, FileName, FolderListing};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;

use crate::api::{self, Failure};
use crate::changes::{folder_on_screen, is_running, marks};
use crate::copy::{Copier, CopyIcon};
use crate::dom::sleep;
use crate::files::{Files, UnsavedFiles, new_file};
use crate::filetypes::TypeIcon;
use crate::icons::{Glyph, Icon};
use crate::state::{Cockpit, Connection, use_cockpit};
use crate::textsearch::{SearchKind, TextOptions, TextResults, TextSearch};

/// Rows of one folder at first.
const ROWS: usize = 200;
/// Typing goes on; not every letter is a question to the Mac.
const TYPING_MS: u32 = 120;
/// Of no use in a tree, and large.
const LEFT_OUT: [&str; 2] = [".git", ".DS_Store"];

/// What a row has open below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Act {
    Choose,
    Rename,
    NewFolder,
    NewFile,
    Trash,
}

/// Lives as long as the page, so that the tree is as it was when it comes back.
#[derive(Clone, Copy)]
pub struct Explorer {
    cockpit: Cockpit,
    /// By the path that was asked for.
    listings: RwSignal<HashMap<String, FolderListing>>,
    open: RwSignal<HashSet<String>>,
    /// Folders that show all of their rows.
    whole: RwSignal<HashSet<String>>,
    act: RwSignal<Option<(String, Act)>>,
    error: RwSignal<Option<String>>,
    /// Counts requests by path, so that a late answer cannot replace a newer one.
    asked: StoredValue<HashMap<String, u32>>,
}

#[derive(Debug, Clone, PartialEq)]
enum Line {
    Entry {
        path: String,
        entry: FileEntry,
        depth: usize,
    },
    Note {
        folder: String,
        text: &'static str,
        depth: usize,
    },
    More {
        folder: String,
        left: usize,
        depth: usize,
    },
}

fn join(folder: &str, name: &str) -> String {
    format!("{}/{name}", folder.trim_end_matches('/'))
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// The tree below `folder` as rows from top to bottom.
fn flatten(
    folder: &str,
    depth: usize,
    listings: &HashMap<String, FolderListing>,
    open: &HashSet<String>,
    whole: &HashSet<String>,
    lines: &mut Vec<Line>,
) {
    let note = |text| Line::Note {
        folder: folder.to_owned(),
        text,
        depth,
    };
    let Some(listing) = listings.get(folder) else {
        lines.push(note("Loading\u{2026}"));
        return;
    };
    let entries = listing.entries.iter();
    let entries: Vec<_> = entries
        .filter(|entry| !LEFT_OUT.contains(&entry.name.as_str()))
        .collect();
    if entries.is_empty() {
        lines.push(note("Empty"));
    }
    let limit = if whole.contains(folder) {
        usize::MAX
    } else {
        ROWS
    };
    for entry in entries.iter().take(limit) {
        let path = join(folder, &entry.name);
        let is_open = entry.kind == FileKind::Folder && open.contains(&path);
        lines.push(Line::Entry {
            path: path.clone(),
            entry: (*entry).clone(),
            depth,
        });
        if is_open {
            flatten(&path, depth + 1, listings, open, whole, lines);
        }
    }
    if entries.len() > limit {
        lines.push(Line::More {
            folder: folder.to_owned(),
            left: entries.len() - limit,
            depth,
        });
    }
}

impl Explorer {
    pub fn new(cockpit: Cockpit) -> Self {
        Self {
            cockpit,
            listings: RwSignal::default(),
            open: RwSignal::default(),
            whole: RwSignal::default(),
            act: RwSignal::new(None),
            error: RwSignal::new(None),
            asked: StoredValue::default(),
        }
    }

    /// The path of the project on screen.
    fn root(self) -> Option<String> {
        self.cockpit.folder_path(&folder_on_screen(self.cockpit)?)
    }

    fn failed(self, failure: &Failure) {
        let text = match failure {
            Failure::Conflict => "There is already something with this name.".into(),
            other => other.message(),
        };
        self.error.try_set(Some(text));
        self.cockpit.check(failure);
    }

    /// What is on screen stays until the answer is there.
    fn load(self, folder: String) {
        self.asked.update_value(|asked| {
            *asked.entry(folder.clone()).or_default() += 1;
        });
        let count = move |folder: &str| {
            let asked = self
                .asked
                .try_with_value(|asked| asked.get(folder).copied());
            asked.flatten()
        };
        let ask = count(&folder);
        spawn_local(async move {
            let Some(settings) = self.cockpit.settings.try_get_value() else {
                return;
            };
            let result = api::files(&settings, Some(&folder), true).await;
            if count(&folder) != ask {
                return;
            }
            match result {
                Ok(listing) => {
                    let is_same = self
                        .listings
                        .with_untracked(|listings| listings.get(&folder) == Some(&listing));
                    if !is_same {
                        self.listings.update(|listings| {
                            listings.insert(folder, listing);
                        });
                    }
                }
                Err(failure) => {
                    let was_there = self
                        .listings
                        .with_untracked(|listings| listings.contains_key(&folder));
                    self.open.update(|open| {
                        open.remove(&folder);
                    });
                    // Deleted or moved meanwhile, which is no failure.
                    if !(was_there && matches!(failure, Failure::Refused(_))) {
                        self.failed(&failure);
                    }
                }
            }
        });
    }

    /// Asks again for all that is open in the project.
    fn refresh(self) {
        let Some(root) = untrack(|| self.root()) else {
            return;
        };
        let below = format!("{root}/");
        let open = self.open.get_untracked();
        for folder in open.into_iter().filter(|path| path.starts_with(&below)) {
            self.load(folder);
        }
        self.load(root);
    }

    fn toggle(self, path: &str) {
        let is_open = self.open.with_untracked(|open| open.contains(path));
        self.open.update(|open| {
            if is_open {
                open.remove(path);
            } else {
                open.insert(path.to_owned());
            }
        });
        if !is_open {
            self.load(path.to_owned());
        }
    }

    /// Opens all folders on the way to `path`.
    fn reveal(self, path: &str) {
        let Some(root) = untrack(|| self.root()) else {
            return;
        };
        let mut folder = path.to_owned();
        while folder.len() > root.len() {
            self.open.update(|open| {
                open.insert(folder.clone());
            });
            self.load(folder.clone());
            folder = parent(&folder).to_owned();
        }
    }

    fn set_act(self, path: &str, act: Act) {
        self.act.set(Some((path.to_owned(), act)));
    }

    /// Runs what changes something in `folder`, and shows the outcome.
    fn change(
        self,
        folder: String,
        work: impl AsyncFnOnce(&crate::settings::Settings) -> Result<(), Failure> + 'static,
    ) {
        self.error.set(None);
        spawn_local(async move {
            let Some(settings) = self.cockpit.settings.try_get_value() else {
                return;
            };
            match work(&settings).await {
                Ok(()) => {
                    self.act.try_set(None);
                    self.load(folder);
                }
                Err(failure) => self.failed(&failure),
            }
        });
    }

    fn give_name(self, path: String, act: Act, name: String) {
        let name = name.trim().to_owned();
        if name.is_empty() || (act == Act::Rename && path.ends_with(&format!("/{name}"))) {
            self.act.set(None);
        } else if act == Act::Rename {
            let folder = parent(&path).to_owned();
            self.change(folder, async move |settings| {
                let wanted = FileName { path, name };
                api::rename_file(settings, &wanted).await.map(drop)
            });
        } else {
            self.open.update(|open| {
                open.insert(path.clone());
            });
            self.change(path.clone(), async move |settings| {
                let wanted = FileName { path, name };
                api::new_folder(settings, &wanted).await.map(drop)
            });
        }
    }

    fn make_file(self, files: Files, folder: String, name: String) {
        let name = name.trim().to_owned();
        if name.is_empty() {
            return self.act.set(None);
        }
        if name.contains('/') {
            return self.error.set(Some("This name cannot be used.".into()));
        }
        self.open.update(|open| {
            open.insert(folder.clone());
        });
        let path = join(&folder, &name);
        self.change(folder, async move |settings| {
            new_file(settings, path.clone()).await?;
            self.cockpit.sidebar_open.set(false);
            files.open_new(path);
            Ok(())
        });
    }

    fn trash(self, path: String) {
        self.change(parent(&path).to_owned(), async move |settings| {
            api::trash_file(settings, path).await
        });
    }
}

#[component]
pub fn ExplorerPage() -> impl IntoView {
    let cockpit = use_cockpit();
    let explorer: Explorer = expect_context();
    let files: Files = expect_context();
    let root = Memo::new(move |_| explorer.root());
    let is_online = Memo::new(move |_| cockpit.connection.get() == Connection::Online);
    Effect::new(move || {
        root.track();
        if is_online.get() {
            explorer.refresh();
        }
    });
    let running = Memo::new(move |_| is_running(cockpit));
    Effect::new(move |before: Option<bool>| {
        let now = running.get();
        if before == Some(true) && !now {
            explorer.refresh();
        }
        now
    });

    let marks = Memo::new(move |_| marks(cockpit));
    provide_context(marks);

    let search: TextSearch = expect_context();
    let query = search.text;
    let found = RwSignal::new(None::<Vec<FileMatch>>);
    let latest = StoredValue::new(0_u32);
    Effect::new(move || {
        let text = query.with(|query| query.trim().to_owned());
        let folder = folder_on_screen(cockpit);
        latest.update_value(|n| *n += 1);
        let ask = latest.get_value();
        let Some(folder) = folder.filter(|_| !text.is_empty() && !search.on.get()) else {
            found.set(None);
            return;
        };
        spawn_local(async move {
            sleep(TYPING_MS).await;
            if latest.try_get_value() != Some(ask) {
                return;
            }
            let Some(settings) = cockpit.settings.try_get_value() else {
                return;
            };
            let result = api::mentioned_files(&settings, &folder, &text).await;
            if latest.try_get_value() != Some(ask) {
                return;
            }
            match result {
                Ok(list) => found.set(Some(list)),
                Err(failure) => explorer.failed(&failure),
            }
        });
    });

    let lines = Memo::new(move |_| {
        let mut lines = Vec::new();
        if let Some(root) = root.get() {
            explorer.listings.with(|listings| {
                explorer.open.with(|open| {
                    explorer
                        .whole
                        .with(|whole| flatten(&root, 0, listings, open, whole, &mut lines));
                });
            });
        }
        lines
    });
    let open_file = move |path: String| {
        cockpit.sidebar_open.set(false);
        files.open_alone(path);
    };
    let at_root = move |act: Act| {
        if let Some(root) = root.get_untracked() {
            explorer.set_act(&root, act);
        }
    };
    let names_folder = move || {
        let root = root.get()?;
        let act = explorer.act.get()?;
        let names = act.0 == root && matches!(act.1, Act::NewFolder | Act::NewFile);
        names.then_some((root, act.1))
    };
    let list = NodeRef::<html::Div>::new();
    let on_key = move |event: web_sys::KeyboardEvent| {
        if event.key() == "Escape" && explorer.act.with_untracked(Option::is_some) {
            event.stop_propagation();
            explorer.act.set(None);
            return;
        }
        let step: i64 = match event.key().as_str() {
            "ArrowDown" => 1,
            "ArrowUp" => -1,
            _ => return,
        };
        let rows = list.get_untracked();
        let Some(rows) = rows.and_then(|list| list.query_selector_all(".tree-open").ok()) else {
            return;
        };
        event.prevent_default();
        let focused = document().active_element();
        let count = i64::from(rows.length());
        let at = (0..count).find(|&i| rows.item(i as u32).as_ref() == focused.as_deref());
        let next = at.map_or(0, |at| (at + step).clamp(0, (count - 1).max(0)));
        let next = rows.item(next as u32);
        if let Some(row) = next.and_then(|row| row.dyn_into::<HtmlElement>().ok()) {
            let _ = row.focus();
        }
    };
    let title = move || {
        root.get()
            .map(|root| root.rsplit('/').next().unwrap_or_default().to_owned())
    };
    let open_match = move |path: &str| {
        let Some(root) = root.get_untracked() else {
            return;
        };
        let full = join(&root, path.trim_end_matches('/'));
        if path.ends_with('/') {
            query.set(String::new());
            explorer.reveal(&full);
        } else {
            open_file(full);
        }
    };

    view! {
        <Show when=move || root.get().is_some() fallback=|| view! {
            <p class="left-note">"Open a folder under Chats to see its files here."</p>
        }>
            <div class="left-head tree-head">
                <h2 title=move || root.get()>{title}</h2>
                <button type="button" class="icon-button" aria-label="New file" title="New file" on:click=move |_| at_root(Act::NewFile)>
                    <Icon glyph=Glyph::FilePlus />
                </button>
                <button type="button" class="icon-button" aria-label="New folder" title="New folder" on:click=move |_| at_root(Act::NewFolder)>
                    <Icon glyph=Glyph::FolderPlus />
                </button>
                <button type="button" class="icon-button" aria-label="Refresh" title="Refresh" on:click=move |_| { explorer.error.set(None); explorer.refresh() }>
                    <Icon glyph=Glyph::Restart />
                </button>
                <button type="button" class="icon-button" aria-label="Close all folders" title="Close all folders" on:click=move |_| explorer.open.set(HashSet::new())>
                    <Icon glyph=Glyph::Fold />
                </button>
            </div>
            <div class="filter">
                <Icon glyph=Glyph::Search />
                <input
                    type="search"
                    placeholder=move || search.placeholder()
                    aria-label="Search the files of this project"
                    autocomplete="off"
                    autocapitalize="off"
                    spellcheck="false"
                    prop:value=query
                    on:input=move |event| query.set(event_target_value(&event))
                    on:keydown=move |event| if event.key() == "Escape" && !query.with_untracked(String::is_empty) {
                        event.stop_propagation();
                        query.set(String::new());
                    } else {
                        search.on_key(&event);
                    }
                />
                <SearchKind />
            </div>
            <TextOptions />
            {move || explorer.error.get().map(|error| view! {
                <div class="error-box left-error" role="alert">
                    <span>{error}</span>
                    <button type="button" class="icon-button" aria-label="Dismiss" on:click=move |_| explorer.error.set(None)>
                        <Icon glyph=Glyph::Close />
                    </button>
                </div>
            })}
            <UnsavedFiles root=root />
            <TextResults />
            <div class="tree" hidden=move || search.is_shown() node_ref=list role="region" aria-label="Files of the project" on:keydown=on_key>
                <Show when=move || found.with(Option::is_none) fallback=move || view! {
                    <ul>
                        <For each=move || found.get().unwrap_or_default() key=|file| file.path.clone() let:file>
                            {
                                let path = file.path.clone();
                                let is_folder = path.ends_with('/');
                                let trimmed = path.trim_end_matches('/');
                                let (parents, name) = trimmed.rsplit_once('/').unwrap_or(("", trimmed));
                                view! {
                                    <li class="tree-row">
                                        <button type="button" class="tree-open" title=path.clone() on:click={ let path = path.clone(); move |_| open_match(&path) }>
                                            <TypeIcon name=name.to_owned() is_folder=is_folder />
                                            <span class="tree-name">{name.to_owned()}</span>
                                            <span class="tree-parents">{parents.to_owned()}</span>
                                        </button>
                                    </li>
                                }
                            }
                        </For>
                    </ul>
                    <Show when=move || found.with(|found| found.as_ref().is_some_and(Vec::is_empty))>
                        <p class="left-note">"Nothing matches."</p>
                    </Show>
                }>
                    {move || names_folder().map(|(root, act)| view! { <NameForm path=root act=act name=String::new() depth=0 /> })}
                    <ul>
                        <For
                            each=move || lines.get()
                            key=|line| match line {
                                Line::Entry { path, entry, .. } => (0, path.clone(), entry.kind as usize),
                                Line::Note { folder, text, .. } => (1, folder.clone(), text.len()),
                                Line::More { folder, left, .. } => (2, folder.clone(), *left),
                            }
                            let:line
                        >
                            {match line {
                                Line::Entry { path, entry, depth } => view! { <Row path=path entry=entry depth=depth /> }.into_any(),
                                Line::Note { text, depth, .. } => view! { <li class="tree-note" style:padding-left=indent(depth + 1)>{text}</li> }.into_any(),
                                Line::More { folder, left, depth } => view! {
                                    <li>
                                        <button type="button" class="tree-more" style:padding-left=indent(depth + 1) on:click=move |_| explorer.whole.update(|whole| { whole.insert(folder.clone()); })>
                                            {format!("Show {left} more")}
                                        </button>
                                    </li>
                                }.into_any(),
                            }}
                        </For>
                    </ul>
                </Show>
            </div>
        </Show>
    }
}

fn indent(depth: usize) -> String {
    format!("{}px", 8 + 12 * depth.min(12))
}

#[component]
fn Row(path: String, entry: FileEntry, depth: usize) -> impl IntoView {
    let explorer: Explorer = expect_context();
    let files: Files = expect_context();
    let kind = entry.kind;
    let is_folder = kind == FileKind::Folder;
    let name = StoredValue::new(entry.name.clone());
    let path = StoredValue::new(path);
    let is_open = Memo::new(move |_| {
        is_folder
            && explorer
                .open
                .with(|open| path.with_value(|path| open.contains(path)))
    });
    let is_shown = Memo::new(move |_| {
        let alone = files.alone();
        path.with_value(|path| alone.as_ref() == Some(path))
    });
    let act = Memo::new(move |_| {
        explorer.act.with(|act| {
            let (of, act) = act.as_ref()?;
            path.with_value(|path| of == path).then_some(*act)
        })
    });
    let marks: Memo<HashMap<String, &'static str>> = expect_context();
    let mark =
        Memo::new(move |_| marks.with(|marks| path.with_value(|path| marks.get(path).copied())));
    let set = move |act: Act| path.with_value(|path| explorer.set_act(path, act));
    let copier = Copier::new();
    let press = move |_| {
        if is_folder {
            path.with_value(|path| explorer.toggle(path));
        } else {
            explorer.cockpit.sidebar_open.set(false);
            files.open_alone(path.get_value());
        }
    };
    let below = move |act: Act| {
        match act {
        Act::Choose => view! {
            <div class="tree-acts">
                {is_folder.then(|| view! {
                    <button type="button" on:click=move |_| set(Act::NewFile)><Icon glyph=Glyph::FilePlus />"New file in here"</button>
                    <button type="button" on:click=move |_| set(Act::NewFolder)><Icon glyph=Glyph::FolderPlus />"New folder in here"</button>
                })}
                <button type="button" on:click=move |_| set(Act::Rename)><Icon glyph=Glyph::Pencil />"Rename"</button>
                <button type="button" on:click=move |_| copier.copy(path.get_value())>
                    <CopyIcon copier=copier />
                    "Copy path"
                    <span class="visually-hidden" role="status">
                        {move || copier.result().map(|done| if done { "Copied" } else { "Copy failed" })}
                    </span>
                </button>
                <button type="button" on:click=move |_| set(Act::Trash)><Icon glyph=Glyph::Trash />"Move to Trash"</button>
            </div>
        }
        .into_any(),
        Act::Trash => view! {
            <div class="tree-ask" role="group" aria-label="Move to Trash">
                <span>"Move to the Trash?"</span>
                <button type="button" class="button is-quiet" on:click=move |_| explorer.act.set(None)>"Cancel"</button>
                <button type="button" class="button is-primary" on:click=move |_| explorer.trash(path.get_value())>"Move"</button>
            </div>
        }
        .into_any(),
        Act::Rename => view! { <NameForm path=path.get_value() act=Act::Rename name=name.get_value() depth=depth /> }.into_any(),
        Act::NewFolder | Act::NewFile => view! { <NameForm path=path.get_value() act=act name=String::new() depth=depth + 1 /> }.into_any(),
    }
    };
    view! {
        <li class="tree-item" data-mark=mark>
            <div class="tree-row" class:is-shown=is_shown style=("--depth", depth.min(12).to_string())>
                <button
                    type="button"
                    class="tree-open"
                    style:padding-left=indent(depth)
                    title=name.get_value()
                    disabled=kind == FileKind::Other
                    aria-expanded=move || is_folder.then(|| is_open.get().to_string())
                    aria-current=move || is_shown.get().then_some("true")
                    on:click=press
                    on:contextmenu=move |event| { event.prevent_default(); set(Act::Choose) }
                >
                    <span class="tree-turn" class:is-open=is_open>{is_folder.then(|| view! { <Icon glyph=Glyph::Chevron /> })}</span>
                    <TypeIcon name=name.get_value() is_folder=is_folder open=is_open />
                    <span class="tree-name">{name.get_value()}</span>
                    {move || mark.get().map(|letter| view! {
                        <span class="tree-mark" class:is-folder=is_folder role="img" aria-label="Changed">{if is_folder { "\u{25cf}" } else { letter }}</span>
                    })}
                </button>
                <button
                    type="button"
                    class="icon-button tree-dots"
                    aria-label=format!("Actions for {}", name.get_value())
                    title="Actions"
                    aria-expanded=move || act.get().is_some().to_string()
                    on:click=move |_| if act.get_untracked().is_some() { explorer.act.set(None) } else { set(Act::Choose) }
                >
                    <Icon glyph=Glyph::More />
                </button>
            </div>
            {move || act.get().map(below)}
        </li>
    }
}

/// How long the name is without its extension, which is what one wants to change.
fn stem(name: &str) -> u32 {
    let end = name.rfind('.').filter(|at| *at > 0).unwrap_or(name.len());
    name[..end].encode_utf16().count() as u32
}

#[component]
fn NameForm(path: String, act: Act, name: String, depth: usize) -> impl IntoView {
    let explorer: Explorer = expect_context();
    let files: Files = expect_context();
    let field = NodeRef::<html::Input>::new();
    let end = stem(&name);
    Effect::new(move || {
        if let Some(field) = field.get() {
            // iPadOS reads this when the field gets the focus.
            let _ = field.set_attribute("autocorrect", "off");
            let _ = field.focus();
            let _ = field.set_selection_range(0, end);
        }
    });
    let label = match act {
        Act::Rename => "New name",
        Act::NewFile => "Name of the new file",
        _ => "Name of the new folder",
    };
    let submit = move |event: web_sys::SubmitEvent| {
        event.prevent_default();
        if let Some(field) = field.get_untracked() {
            if act == Act::NewFile {
                return explorer.make_file(files, path.clone(), field.value());
            }
            explorer.give_name(path.clone(), act, field.value());
        }
    };
    view! {
        <form class="tree-name-form" style:padding-left=indent(depth) on:submit=submit>
            <input node_ref=field aria-label=label placeholder=label value=name autocomplete="off" autocapitalize="off" spellcheck="false" enterkeyhint="done" maxlength="255" />
            <button type="submit" class="icon-button" aria-label="Done" title="Done (Enter)"><Icon glyph=Glyph::Check /></button>
            <button type="button" class="icon-button" aria-label="Cancel" title="Cancel (Esc)" on:click=move |_| explorer.act.set(None)><Icon glyph=Glyph::Close /></button>
        </form>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(path: &str, names: &[&str]) -> (String, FolderListing) {
        let entry = |name: &&str| FileEntry {
            name: name.trim_end_matches('/').to_owned(),
            kind: match name.ends_with('/') {
                true => FileKind::Folder,
                false => FileKind::File,
            },
            size: 0,
            modified_ms: 0,
            hidden: false,
        };
        let entries: Vec<_> = names.iter().map(entry).collect();
        let listing = FolderListing {
            home: "/h".into(),
            path: path.into(),
            total: entries.len() as u32,
            entries,
        };
        (path.to_owned(), listing)
    }

    #[test]
    fn rows_of_the_tree() {
        let many: Vec<String> = (0..ROWS + 5).map(|n| n.to_string()).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let listings = HashMap::from([
            listing("/a", &["src/", "big/", "late/", "shut/", ".git/", "x"]),
            listing("/a/src", &["main.rs"]),
            listing("/a/big", &many),
            listing("/a/shut", &["unseen"]),
        ]);
        let open = ["/a/src", "/a/big", "/a/late"].map(str::to_owned);
        let mut lines = Vec::new();
        let (open, whole) = (HashSet::from(open), HashSet::new());
        flatten("/a", 0, &listings, &open, &whole, &mut lines);
        let words = |line: &Line| match line {
            Line::Entry { path, depth, .. } => format!("{depth} {path}"),
            Line::Note {
                folder,
                text,
                depth,
            } => format!("{depth} {folder}: {text}"),
            Line::More { left, depth, .. } => format!("{depth} {left} more"),
        };
        let words: Vec<_> = lines.iter().map(words).collect();
        assert_eq!(words[..3], ["0 /a/src", "1 /a/src/main.rs", "0 /a/big"]);
        assert_eq!(
            words[3 + ROWS..],
            [
                "1 5 more",
                "0 /a/late",
                "1 /a/late: Loading\u{2026}",
                "0 /a/shut",
                "0 /a/x"
            ]
        );
        lines.clear();
        let whole = HashSet::from(["/a/big".to_owned()]);
        flatten("/a", 0, &listings, &open, &whole, &mut lines);
        assert_eq!(lines.len(), words.len() + 4);
    }

    #[test]
    fn names() {
        assert_eq!((parent("/a/b"), parent("/a")), ("/a", ""));
        assert_eq!((stem("a.tar.gz"), stem(".env")), (5, 4));
    }
}
