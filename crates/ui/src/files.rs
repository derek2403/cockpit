//! The files of the Mac: a Finder in a window over the page, and a single file over the chat.
//!
//! What a page shows of a file is text, or a picture, video or sound that the daemon knows
//! to be one. These, and downloads, come from an address with a ticket instead of the token.

mod drafts;
mod edit;
mod finder;
mod items;
mod keys;
mod menu;
mod pdf;
mod select;
mod table;
mod upload;
mod view;
mod window;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use leptos::context::Provider;
use leptos::prelude::*;
use protocol::{FileEntry, FileKind, FileName, FolderListing, PlaceFile, TicketRequest};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;

use crate::api::{self, Failure};
use crate::dom::{page_origin, sleep, storage};
use crate::icons::{Glyph, Icon};
use crate::panel::use_side;
use crate::state::{Cockpit, Drawer};
pub use drafts::UnsavedFiles;
pub use edit::new_file;
use items::{Item, Order, arrange, crumbs, is_within, join, name_of, parent};
use menu::Menu;
pub use pdf::preload_viewer;
use select::{History, Selection, Way};
use upload::Uploads;
use view::FileView;
pub use window::FinderWindow;
use window::is_phone;

/// Rows shown at once; a button adds more.
const ROWS: usize = 300;
const PLACE_KEY: &str = "cockpit.files.place";
const ORDER_KEY: &str = "cockpit.files.order";
const VIEW_KEY: &str = "cockpit.files.view";
/// `off` hides them. They show for everybody who has not chosen.
const HIDDEN_KEY: &str = "cockpit.files.hidden";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Icons,
    List,
    Columns,
}

/// The window of the Finder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stand {
    Closed,
    /// Comes back with its selection, open folders and search.
    Away,
    Open,
}

#[derive(Clone, Copy)]
pub struct Files {
    cockpit: Cockpit,
    stand: RwSignal<Stand>,
    /// By the path asked for, always with the hidden files.
    listings: RwSignal<HashMap<String, Arc<FolderListing>>>,
    /// Of each folder, only the answer to the latest request counts.
    asked: StoredValue<HashMap<String, u32>>,
    home: RwSignal<Option<String>>,
    /// The folder on screen. In the column view, the one with the selection.
    here: RwSignal<Option<String>>,
    /// The first column.
    root: RwSignal<Option<String>>,
    history: RwSignal<History>,
    picked: RwSignal<Selection>,
    /// The folders opened within the list.
    unfolded: RwSignal<HashSet<String>>,
    view: RwSignal<View>,
    order: RwSignal<Order>,
    hidden: RwSignal<bool>,
    filter: RwSignal<String>,
    limit: RwSignal<usize>,
    /// What is in the folder on screen, in the order shown.
    rows: Memo<Vec<Item>>,
    busy: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    renaming: RwSignal<Option<String>>,
    /// What waits for the user to confirm that it goes to the Trash.
    asking: RwSignal<Option<Vec<String>>>,
    menu: RwSignal<Option<Menu>>,
    /// Copied, to be pasted here in the Finder.
    copied: RwSignal<Vec<String>>,
    /// The file on screen over the Finder.
    shown: RwSignal<Option<String>>,
    /// The file on screen over the chat, without the Finder.
    alone: RwSignal<Option<String>>,
    line: StoredValue<Option<usize>>,
    page_taps: StoredValue<u32>,
    drafts: drafts::Drafts,
    /// The next file to open is edited at once.
    edit_next: StoredValue<Option<String>>,
    /// Whether the sidebar is out, where there is no room for it.
    places_open: RwSignal<bool>,
    uploads: Uploads,
    /// Where the files that the user is choosing go.
    upload_into: StoredValue<Option<String>>,
    /// Only the latest folder chosen comes on screen.
    latest: StoredValue<u32>,
    /// What gets the focus back when a file is closed.
    before: StoredValue<Option<HtmlElement>, LocalStorage>,
    before_alone: StoredValue<Option<HtmlElement>, LocalStorage>,
}

/// Where the section opens: where it was, if that was with the same project on screen.
fn start(remembered: Option<&str>, project: Option<String>) -> Option<String> {
    let (known, place) = remembered.and_then(|r| r.split_once('\n')).unzip();
    match (project, known) {
        (Some(project), Some(known)) if project != known => Some(project),
        (project, _) => place.map(str::to_owned).or(project),
    }
}

/// `untitled folder`, or the same with the first number that is free.
fn untitled(entries: &[FileEntry]) -> String {
    let is_free = |name: &String| !entries.iter().any(|e| e.name.eq_ignore_ascii_case(name));
    let numbered = (2..).map(|n| format!("untitled folder {n}"));
    let mut names = std::iter::once("untitled folder".to_owned()).chain(numbered);
    names.find(is_free).unwrap_or_default()
}

fn focus(selector: &str) {
    let found = document().query_selector(selector).ok().flatten();
    if let Some(element) = found.and_then(|e| e.dyn_into::<HtmlElement>().ok()) {
        // The list is taller than its place, and the page would be moved to show more of it.
        let options = web_sys::FocusOptions::new();
        options.set_prevent_scroll(true);
        let _ = element.focus_with_options(&options);
    }
}

/// The keys work again, unless something was opened that has the focus by now.
fn focus_view() {
    request_animation_frame(|| {
        let has = |inside| {
            let element = document().active_element();
            element.is_some_and(|e| e.closest(inside).is_ok_and(|found| found.is_some()))
        };
        if !has(".finder-view input, .finder-ask, .finder .file-view") {
            focus(".finder-view");
        }
    });
}

fn focused() -> Option<HtmlElement> {
    document().active_element()?.dyn_into().ok()
}

/// Gives the focus back to what had it before.
fn give_back(before: StoredValue<Option<HtmlElement>, LocalStorage>, otherwise: &'static str) {
    let before = before.try_update_value(Option::take).flatten();
    request_animation_frame(move || match before {
        Some(before) if before.is_connected() => {
            let _ = before.focus();
        }
        _ => focus(otherwise),
    });
}

impl Files {
    pub fn new(cockpit: Cockpit) -> Self {
        let listings = RwSignal::new(HashMap::<String, Arc<FolderListing>>::new());
        let here = RwSignal::new(None::<String>);
        let unfolded = RwSignal::new(HashSet::<String>::new());
        let filter = RwSignal::new(String::new());
        let hidden = RwSignal::new(storage::get(HIDDEN_KEY).as_deref() != Some("off"));
        let order = storage::get(ORDER_KEY).and_then(|text| Order::load(&text));
        let order = RwSignal::new(order.unwrap_or(Order::USUAL));
        let view = RwSignal::new(match storage::get(VIEW_KEY).as_deref() {
            Some("icons") => View::Icons,
            // Not offered there, as one column fills the screen.
            Some("columns") if !is_phone() => View::Columns,
            _ => View::List,
        });
        let rows = Memo::new(move |_| {
            let mut rows = Vec::new();
            let Some(here) = here.get() else { return rows };
            let needle = filter.get();
            let unfolds = view.get() == View::List && needle.trim().is_empty();
            // What is still to be shown, the next one last.
            let mut rest = vec![(here, 0)];
            let mut found = Vec::new();
            listings.with(|listings| {
                unfolded.with(|unfolded| {
                    while let Some((path, depth)) = rest.pop() {
                        if depth > 0 {
                            let entry: FileEntry = found.pop().expect("one for each path");
                            let item = Item {
                                path: path.clone(),
                                depth: depth - 1,
                                entry,
                            };
                            let is_open = item.entry.kind == FileKind::Folder
                                && unfolds
                                && unfolded.contains(&path);
                            rows.push(item);
                            if !is_open {
                                continue;
                            }
                        }
                        let Some(listing) = listings.get(&path) else {
                            continue;
                        };
                        let inside = arrange(&listing.entries, &needle, hidden.get(), order.get());
                        for entry in inside.into_iter().rev() {
                            rest.push((join(&path, &entry.name), depth + 1));
                            found.push(entry);
                        }
                    }
                });
            });
            rows
        });
        let files = Self {
            cockpit,
            stand: RwSignal::new(Stand::Closed),
            listings,
            asked: StoredValue::new(HashMap::new()),
            home: RwSignal::new(None),
            here,
            root: RwSignal::new(None),
            history: RwSignal::new(History::default()),
            picked: RwSignal::new(Selection::default()),
            unfolded,
            view,
            order,
            hidden,
            filter,
            limit: RwSignal::new(ROWS),
            rows,
            busy: RwSignal::new(false),
            error: RwSignal::new(None),
            renaming: RwSignal::new(None),
            asking: RwSignal::new(None),
            menu: RwSignal::new(None),
            copied: RwSignal::new(Vec::new()),
            shown: RwSignal::new(None),
            alone: RwSignal::new(None),
            line: StoredValue::new(None),
            page_taps: StoredValue::new(0),
            drafts: drafts::Drafts::new(),
            edit_next: StoredValue::new(None),
            places_open: RwSignal::new(false),
            uploads: Uploads::new(),
            upload_into: StoredValue::new(None),
            latest: StoredValue::new(0),
            before: StoredValue::new_local(None),
            before_alone: StoredValue::new_local(None),
        };
        // On a phone it hides whatever else is wanted on screen.
        Effect::new(move |once: Option<()>| {
            cockpit.route.track();
            let terminal = cockpit.drawer.get() == Drawer::Open;
            if (once.is_some() || terminal) && is_phone() && untrack(|| files.is_open()) {
                files.stand.set(Stand::Away);
            }
        });
        files
    }

    // ------------------------------------------------------------ opening and closing

    fn project(self) -> Option<String> {
        let folder = self.cockpit.route.with_untracked(|r| r.folder.clone())?;
        untrack(|| self.cockpit.folder_path(&folder))
    }

    fn show(self) {
        self.cockpit.sidebar_open.set(false);
        let here = self.here.get_untracked();
        let place = if self.stand.get_untracked() == Stand::Away && here.is_some() {
            here.clone()
        } else {
            start(storage::get(PLACE_KEY).as_deref(), self.project())
        };
        self.stand.set(Stand::Open);
        // Everything else may have changed since.
        self.listings
            .update(|all| all.retain(|path, _| Some(path) == here.as_ref()));
        if place.is_none() || here != place {
            self.here.set(None);
        } else {
            for folder in self.unfolded.get_untracked() {
                self.fetch_soon(folder);
            }
        }
        self.start_at(place);
        if let Some(lead) = self.picked.with_untracked(|picked| picked.lead.clone()) {
            self.reveal(&lead);
        }
    }

    fn close_all(self) {
        self.menu.set(None);
        self.asking.set(None);
        self.renaming.set(None);
        self.shown.set(None);
        self.places_open.set(false);
    }

    /// Shows just this one file in the place of the chat, which closing it leads back to.
    pub fn open_alone(self, path: String) {
        self.open_at(path, None);
    }

    /// Opens a file that has just been made.
    pub fn open_new(self, path: String) {
        self.edit_next.set_value(Some(path.clone()));
        self.open_alone(path);
    }

    pub fn open_reference(self, reference: &str) {
        let Some((file, line)) = crate::markdown::file_reference(reference) else {
            return;
        };
        let Some(root) = self.project() else { return };
        let path = if file.starts_with('/') {
            file.to_owned()
        } else {
            format!("{root}/{}", file.trim_start_matches("./"))
        };
        self.open_at(path, line);
    }

    /// A page that an agent names in a chat, wherever it has put it.
    pub fn open_named_page(self, folder: String, session: String, reference: String) {
        // Only the latest tap counts, and none once another file is on screen.
        let tap = self.page_taps.with_value(|taps| taps + 1);
        self.page_taps.set_value(tap);
        spawn_local(async move {
            let Some(settings) = self.cockpit.settings.try_get_value() else {
                return;
            };
            let found = match crate::markdown::file_reference(&reference) {
                Some((name, None)) => api::named_page(&settings, &folder, &session, name).await,
                _ => Err(Failure::NotFound),
            };
            if self.page_taps.try_get_value() != Some(tap) {
                return;
            }
            match found {
                Ok(path) => self.open_alone(path),
                // Says what is wrong in the place of the file.
                Err(_) => self.open_reference(&reference),
            }
        });
    }

    pub fn open_at(self, path: String, line: Option<usize>) {
        self.page_taps.update_value(|taps| *taps += 1);
        self.line.set_value(line);
        self.cockpit.sidebar_open.set(false);
        self.before_alone.set_value(focused());
        self.alone.set(Some(path));
        self.cockpit.file_open.set(true);
    }

    /// The path of the file so shown. Tracks it.
    pub fn alone(self) -> Option<String> {
        let path = self.alone.get();
        path.filter(|_| self.cockpit.file_open.get())
    }

    pub fn close_alone(self) {
        self.cockpit.file_open.set(false);
        self.alone.set(None);
        give_back(self.before_alone, ".files-button");
    }

    /// Whether the window is on screen. Tracks it.
    pub fn is_open(self) -> bool {
        self.stand.get() == Stand::Open
    }

    /// Closes the window. The next one starts afresh, though in the same place.
    pub fn close(self) {
        self.put_away();
        self.stand.set(Stand::Closed);
        self.picked.set(Selection::default());
        self.unfolded.update(HashSet::clear);
        self.filter.set(String::new());
    }

    /// Takes the window off the screen as it is.
    fn put_away(self) {
        self.close_all();
        self.stand.set(Stand::Away);
        request_animation_frame(|| focus(".files-button"));
    }

    /// Whether the keys go to the window.
    pub fn has_focus(self) -> bool {
        focused().is_some_and(|e| {
            e.closest(".files.is-window")
                .is_ok_and(|found| found.is_some())
        })
    }

    /// Gives the keys to what is in front in the window.
    fn take_focus(self) {
        focus(if self.menu.with_untracked(Option::is_some) {
            ".finder-menu"
        } else if self.asking.with_untracked(Option::is_some) {
            ".finder-ask .is-primary"
        } else if self.shown.with_untracked(Option::is_some) {
            ".finder .file-body"
        } else {
            ".finder-view"
        });
    }

    /// Closes what was opened last, and in the end the window.
    pub fn escape(self) {
        if self.menu.with_untracked(Option::is_some) {
            self.menu.set(None);
            focus_view();
        } else if self.asking.with_untracked(Option::is_some) {
            self.asking.set(None);
            focus_view();
        } else if self.renaming.with_untracked(Option::is_some) {
            self.renaming.set(None);
            focus_view();
        } else if self.shown.with_untracked(Option::is_some) {
            self.close_file();
        } else if self.places_open.get_untracked() {
            self.places_open.set(false);
            focus_view();
        } else if !self.filter.with_untracked(String::is_empty) {
            self.filter.set(String::new());
            focus_view();
        } else {
            self.close();
        }
    }

    /// Quick Look, which is also what opening a file does.
    fn look(self, path: String) {
        self.before.set_value(focused());
        self.shown.set(Some(path));
    }

    fn close_file(self) {
        self.shown.set(None);
        give_back(self.before, ".finder-view");
    }

    /// Says what went wrong.
    fn failed(self, failure: &Failure) {
        self.error.try_set(Some(explain(failure)));
        self.cockpit.check(failure);
    }

    // ------------------------------------------------------------ folders

    /// Lists a folder, or home. Gives the path under which it is known.
    async fn fetch(self, path: Option<String>) -> Result<String, Failure> {
        let settings = self.cockpit.settings.try_get_value();
        let settings = settings.ok_or(Failure::Unreachable)?;
        let key = path.clone().unwrap_or_default();
        let count = self.asked.try_update_value(|asked| {
            let count = asked.entry(key.clone()).or_default();
            *count += 1;
            *count
        });
        let listing = api::files(&settings, path.as_deref(), true).await?;
        let home = listing.home.clone();
        let path = path.unwrap_or_else(|| home.clone());
        let is_latest = self
            .asked
            .try_with_value(|asked| asked.get(&key).copied() == count);
        if is_latest == Some(true) {
            if self.home.with_untracked(|h| h.as_ref() != Some(&home)) {
                self.home.set(Some(home));
            }
            self.listings.update(|all| {
                all.insert(path.clone(), Arc::new(listing));
            });
        }
        Ok(path)
    }

    fn fetch_soon(self, path: String) {
        spawn_local(async move {
            if let Err(failure) = self.fetch(Some(path)).await {
                self.failed(&failure);
            }
        });
    }

    /// Lists a folder again if it is known here and something has changed in it.
    fn refresh(self, path: &str) {
        if untrack(|| self.is_open()) && self.listings.with_untracked(|all| all.contains_key(path))
        {
            self.fetch_soon(path.to_owned());
        }
    }

    fn start_at(self, place: Option<String>) {
        if let Some(place) = place.clone().filter(|_| {
            let here = self.here.get_untracked();
            here.is_some() && here == place
        }) {
            return self.refresh(&place);
        }
        self.travel(place, Way::New, None, true);
    }

    fn go(self, path: String) {
        self.travel(Some(path), Way::New, None, false);
    }

    /// From the sidebar, which is where the columns then start.
    fn go_place(self, path: String) {
        self.places_open.set(false);
        self.root.set(Some(path.clone()));
        self.go(path);
        focus_view();
    }

    /// Goes to a folder. What is on screen stays until the answer is there.
    fn travel(self, path: Option<String>, way: Way, pick: Option<String>, or_home: bool) {
        self.error.set(None);
        self.latest.update_value(|n| *n += 1);
        let request = self.latest.get_value();
        let known = path
            .clone()
            .filter(|path| self.listings.with_untracked(|all| all.contains_key(path)));
        if let Some(path) = known {
            self.busy.set(false);
            self.arrive(&path, way, pick);
            return self.fetch_soon(path);
        }
        self.busy.set(true);
        spawn_local(async move {
            let mut found = self.fetch(path).await;
            // The place from last time may be gone.
            if let Err(failure @ Failure::Refused(_)) = &found
                && or_home
            {
                self.failed(failure);
                found = self.fetch(None).await;
            }
            if self.latest.try_get_value() != Some(request) {
                return;
            }
            self.busy.set(false);
            match found {
                Ok(path) => self.arrive(&path, way, pick),
                Err(failure) => self.failed(&failure),
            }
        });
    }

    fn arrive(self, path: &str, way: Way, pick: Option<String>) {
        self.settle(path, way);
        self.picked.set(
            pick.as_deref()
                .map_or_else(Selection::default, Selection::one),
        );
        match pick {
            Some(pick) => self.reveal(&pick),
            None => request_animation_frame(|| {
                if let Ok(Some(view)) = document().query_selector(".finder-scroll") {
                    view.set_scroll_top(0);
                }
            }),
        }
    }

    /// Makes a folder whose contents are known the one in use.
    fn settle(self, path: &str, way: Way) {
        if self
            .here
            .with_untracked(|here| here.as_deref() == Some(path))
        {
            return;
        }
        let project = self.project().unwrap_or_default();
        storage::set(PLACE_KEY, &format!("{project}\n{path}"));
        self.history.update(|history| history.arrive(way, path));
        self.filter.set(String::new());
        self.renaming.set(None);
        self.limit.set(ROWS);
        let is_in_root = |root: &Option<String>| root.as_ref().is_some_and(|r| is_within(path, r));
        if !self.root.with_untracked(is_in_root) {
            self.root.set(self.home.get_untracked());
        }
        self.here.set(Some(path.to_owned()));
    }

    fn turn(self, way: Way) {
        let Some(path) = self.history.with_untracked(|h| h.next(way).cloned()) else {
            return;
        };
        let from = self.here.get_untracked().and_then(|here| {
            let mut above = crumbs(&path, &here).into_iter().skip(1);
            above.next().filter(|_| is_within(&here, &path))
        });
        self.travel(Some(path), way, from.map(|(_, path)| path), false);
    }

    /// To the folder around this one, which is then selected there.
    fn up(self) {
        let here = self.here.get_untracked();
        if let Some(here) = here.filter(|here| self.home.get_untracked().as_ref() != Some(here)) {
            self.travel(Some(parent(&here).into()), Way::New, Some(here), false);
        }
    }

    /// Where something new goes: in the columns, into the selected folder. Tracks it.
    fn target(self) -> Option<String> {
        if self.view.get() == View::Columns
            && let Some(folder) = self.picked_folder()
        {
            return Some(folder);
        }
        self.here.get()
    }

    /// The one folder that is selected. Tracks it.
    fn picked_folder(self) -> Option<String> {
        let path = self.picked.with(|p| p.single().map(str::to_owned))?;
        let is_folder = self.rows.with(|rows| {
            let mut rows = rows.iter();
            rows.any(|item| item.path == path && item.entry.kind == FileKind::Folder)
        });
        is_folder.then_some(path)
    }

    fn fold(self, path: &str, open: bool) {
        if open {
            self.fetch_soon(path.to_owned());
            self.unfolded.update(|all| {
                all.insert(path.to_owned());
            });
        } else {
            self.unfolded.update(|all| {
                all.remove(path);
            });
        }
    }

    // ------------------------------------------------------------ selection

    /// What is selected and on screen, in that order.
    fn chosen(self) -> Vec<Item> {
        self.rows.with(|rows| {
            self.picked.with(|picked| {
                let chosen = rows.iter().filter(|item| picked.has(&item.path));
                chosen.cloned().collect()
            })
        })
    }

    fn chosen_paths(self) -> Vec<String> {
        let chosen = untrack(|| self.chosen());
        chosen.into_iter().map(|item| item.path).collect()
    }

    fn pick(self, path: &str) {
        self.picked.set(Selection::one(path));
        self.reveal(path);
    }

    /// Scrolls there, as little as it takes.
    fn reveal(self, path: &str) {
        let at = self
            .rows
            .with_untracked(|rows| rows.iter().position(|item| item.path == path));
        if let Some(at) = at
            && at >= self.limit.get_untracked()
        {
            self.limit.set((at / ROWS + 1) * ROWS);
        }
        let id = finder::id_of(path);
        request_animation_frame(move || {
            if let Some(element) = document().get_element_by_id(&id) {
                let options = web_sys::ScrollIntoViewOptions::new();
                options.set_block(web_sys::ScrollLogicalPosition::Nearest);
                options.set_inline(web_sys::ScrollLogicalPosition::Nearest);
                element.scroll_into_view_with_scroll_into_view_options(&options);
            }
        });
    }

    fn open(self, item: &Item) {
        match item.entry.kind {
            // Its column is there already.
            FileKind::Folder if self.view.get_untracked() == View::Columns => self.pick(&item.path),
            FileKind::Folder => {
                self.go(item.path.clone());
                focus_view();
            }
            FileKind::File => self.look(item.path.clone()),
            FileKind::Other => self.error.set(Some(
                "This leads nowhere, or out of the home folder, so it cannot be opened here."
                    .into(),
            )),
        }
    }

    fn open_chosen(self) {
        let chosen = untrack(|| self.chosen());
        if let [item] = &chosen[..] {
            self.open(item);
        } else if let Some(item) = chosen.iter().find(|i| i.entry.kind == FileKind::File) {
            self.open(item);
        }
    }

    fn show_hidden(self, on: bool) {
        self.hidden.set(on);
        storage::set(HIDDEN_KEY, if on { "" } else { "off" });
    }

    fn set_view(self, view: View) {
        self.view.set(view);
        let name = format!("{view:?}").to_lowercase();
        storage::set(VIEW_KEY, &name);
        // Unfolded items are not on screen in the other views.
        let here = self.here.get_untracked();
        self.picked.update(|picked| {
            let is_here = |lead: &String| Some(parent(lead)) == here.as_deref();
            if !picked.lead.as_ref().is_some_and(is_here) {
                *picked = Selection::default();
            }
        });
        if let Some(lead) = self.picked.with_untracked(|picked| picked.lead.clone()) {
            self.reveal(&lead);
        }
    }

    // ------------------------------------------------------------ changing files

    /// Has the browser save files. It takes them from the daemon piece by piece.
    fn download(self, paths: Vec<String>) {
        self.error.set(None);
        spawn_local(async move {
            for (nth, path) in paths.into_iter().enumerate() {
                if nth > 0 {
                    // Or browsers drop some of them.
                    sleep(400).await;
                }
                if let Err(failure) = self.download_one(path).await {
                    return self.failed(&failure);
                }
            }
        });
    }

    async fn download_one(self, path: String) -> Result<(), Failure> {
        let settings = self.cockpit.settings.try_get_value();
        let settings = settings.ok_or(Failure::Unreachable)?;
        let wanted = TicketRequest {
            path,
            download: true,
            page: false,
            renew: None,
        };
        let ticket = api::file_ticket(&settings, &wanted).await?;
        let link = document().create_element("a").ok();
        let link = link.and_then(|a| a.dyn_into::<web_sys::HtmlAnchorElement>().ok());
        if let (Some(link), Some(body)) = (link, document().body()) {
            let page = page_origin();
            link.set_href(&format!("{}{}", settings.origin(&page), ticket.url));
            link.set_download("");
            let _ = body.append_child(&link);
            link.click();
            link.remove();
        }
        Ok(())
    }

    /// Makes a folder and lets the user name it.
    fn new_folder(self) {
        let Some(into) = untrack(|| self.target()) else {
            return;
        };
        let name = self
            .listings
            .with_untracked(|all| untitled(all.get(&into).map_or(&[], |l| &l.entries)));
        self.error.set(None);
        spawn_local(async move {
            let Some(settings) = self.cockpit.settings.try_get_value() else {
                return;
            };
            let wanted = FileName {
                path: into.clone(),
                name,
            };
            let made = match api::new_folder(&settings, &wanted).await {
                Ok(made) => join(&into, &made.name),
                Err(failure) => return self.failed(&failure),
            };
            if let Err(failure) = self.fetch(Some(into.clone())).await {
                return self.failed(&failure);
            }
            if self.stand.try_get_untracked() != Some(Stand::Open) {
                return;
            }
            self.settle(&into, Way::New);
            self.filter.set(String::new());
            self.pick(&made);
            self.renaming.set(Some(made));
        });
    }

    fn start_rename(self) {
        if let [path] = &self.chosen_paths()[..] {
            self.reveal(path);
            self.renaming.set(Some(path.clone()));
        }
    }

    fn rename(self, path: String, name: String) {
        // Leaving the field comes again when the field goes away.
        if self.renaming.get_untracked().as_ref() != Some(&path) {
            return;
        }
        self.renaming.set(None);
        let name = name.trim().to_owned();
        if name.is_empty() || name == name_of(&path) {
            return;
        }
        self.error.set(None);
        spawn_local(async move {
            let Some(settings) = self.cockpit.settings.try_get_value() else {
                return;
            };
            let folder = parent(&path).to_owned();
            let wanted = FileName {
                path: path.clone(),
                name,
            };
            match api::rename_file(&settings, &wanted).await {
                Ok(done) => {
                    let _ = self.fetch(Some(folder.clone())).await;
                    let is_still_picked = self
                        .picked
                        .try_with_untracked(|picked| picked.single() == Some(path.as_str()));
                    if is_still_picked == Some(true) {
                        self.pick(&join(&folder, &done.name));
                    }
                }
                Err(failure) => self.failed(&failure),
            }
        });
    }

    fn ask_trash(self) {
        let chosen = self.chosen_paths();
        if !chosen.is_empty() {
            self.asking.set(Some(chosen));
        }
    }

    fn trash(self, paths: Vec<String>) {
        self.asking.set(None);
        focus_view();
        self.each(paths, Task::Trash);
    }

    fn duplicate(self) {
        self.each(self.chosen_paths(), Task::Duplicate);
    }

    fn copy(self) {
        let chosen = self.chosen_paths();
        if !chosen.is_empty() {
            self.copied.set(chosen);
        }
    }

    /// With `moves`, they leave the place where they were copied.
    fn paste(self, moves: bool) {
        let copied = self.copied.get_untracked();
        if let Some(into) = untrack(|| self.target()).filter(|_| !copied.is_empty()) {
            self.place(copied, into, moves);
        }
    }

    fn place(self, paths: Vec<String>, into: String, moves: bool) {
        if moves {
            let from = paths.into_iter().filter(|path| parent(path) != into);
            let paths: Vec<_> = from.filter(|path| *path != into).collect();
            if self.copied.with_untracked(|copied| *copied == paths) {
                self.copied.set(Vec::new());
            }
            self.each(paths, Task::Move(into));
        } else {
            self.each(paths, Task::Copy(into));
        }
    }

    /// Does the same to several files, one after the other. One that fails does not stop
    /// the rest.
    fn each(self, paths: Vec<String>, task: Task) {
        if paths.is_empty() {
            return;
        }
        self.error.set(None);
        spawn_local(async move {
            let Some(settings) = self.cockpit.settings.try_get_value() else {
                return;
            };
            let mut changed = HashSet::new();
            let mut made = Vec::new();
            let mut failures = Vec::new();
            for path in paths {
                let folder = parent(&path).to_owned();
                let into = match &task {
                    Task::Move(into) | Task::Copy(into) => into.clone(),
                    Task::Duplicate | Task::Trash => folder.clone(),
                };
                let wanted = PlaceFile {
                    path: path.clone(),
                    into: into.clone(),
                };
                let done = match &task {
                    Task::Trash => api::trash_file(&settings, path.clone())
                        .await
                        .map(|()| None),
                    Task::Move(_) => api::move_file(&settings, &wanted).await.map(Some),
                    Task::Copy(_) | Task::Duplicate => {
                        api::copy_file(&settings, &wanted).await.map(Some)
                    }
                };
                match done {
                    Ok(stored) => {
                        made.extend(stored.map(|stored| join(&into, &stored.name)));
                        changed.extend([folder, into]);
                    }
                    Err(failure) => failures.push((name_of(&path).to_owned(), failure)),
                }
            }
            if let Some((name, failure)) = failures.first() {
                let more = match failures.len() {
                    1 => String::new(),
                    count => format!(" The same goes for {} more.", count - 1),
                };
                let text = format!("\u{201c}{name}\u{201d}: {}{more}", explain(failure));
                self.error.try_set(Some(text));
                self.cockpit.check(failure);
            }
            for folder in changed {
                let is_known = self
                    .listings
                    .try_with_untracked(|all| all.contains_key(&folder));
                if is_known == Some(true) {
                    let _ = self.fetch(Some(folder)).await;
                }
            }
            let is_here = |made: &Vec<String>| {
                let here = self.here.try_get_untracked().flatten();
                made.first()
                    .is_some_and(|m| Some(parent(m)) == here.as_deref())
            };
            if is_here(&made) {
                let first = made[0].clone();
                self.picked.set(Selection::many(made));
                self.reveal(&first);
            }
        });
    }

    fn upload(self, into: Option<String>, files: Vec<(String, web_sys::Blob)>) {
        if let Some(into) = into.or_else(|| untrack(|| self.target())) {
            self.uploads.add(self, &into, files);
        }
    }

    /// Lets the user choose files of this device.
    fn choose_uploads(self, into: Option<String>) {
        self.upload_into.set_value(into);
        let picker = document().query_selector(".files-picker").ok().flatten();
        if let Some(picker) = picker.and_then(|p| p.dyn_into::<HtmlElement>().ok()) {
            picker.click();
        }
    }
}

enum Task {
    Move(String),
    Copy(String),
    Duplicate,
    Trash,
}

fn explain(failure: &Failure) -> String {
    match failure {
        Failure::NotFound => format!(
            "cockpit on {} is too old for this. Update it there.",
            crate::host::current().name
        ),
        other => other.message(),
    }
}

pub fn use_files() -> Files {
    expect_context()
}

#[component]
pub fn FilesButton() -> impl IntoView {
    let files = use_files();
    let side = use_side();
    let is_open = move || files.is_open();
    // Also the mark of a terminal that is put away.
    let has_more = move || files.uploads.is_busy() || files.stand.get() == Stand::Away;
    view! {
        <button
            type="button"
            class="icon-button files-button"
            aria-label=move || if files.uploads.is_busy() { "Files, uploading" } else { "Files" }
            title=crate::host::current().files
            aria-pressed=move || is_open().to_string()
            class:has-shell=move || has_more() && !is_open()
            on:click=move |_| {
                if untrack(is_open) {
                    files.put_away();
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

/// A single file over the chat.
#[component]
pub fn FileSection(covered: Signal<bool>) -> impl IntoView {
    // What goes wrong here is not to be said in the window as well.
    let files = Files {
        error: RwSignal::new(None),
        ..use_files()
    };
    view! {
        <Provider value=files>
            <section class="files" aria-label="File" tabindex="-1" inert=covered>
                {move || files.alone.get().map(|path| view! { <FileView path=path alone=true /> })}
            </section>
        </Provider>
    }
}

#[component]
fn ErrorLine(error: String) -> impl IntoView {
    let files = use_files();
    view! {
        <div class="error-box" role="alert">
            <Icon glyph=Glyph::Alert />
            <span>{error}<crate::host::OfflineLink /></span>
            <button type="button" class="icon-button" aria-label="Dismiss" on:click=move |_| files.error.set(None)>
                <Icon glyph=Glyph::Close />
            </button>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places() {
        let project = || Some("/h/me/app".to_owned());
        assert_eq!(start(None, None), None);
        assert_eq!(start(None, project()), project());
        let known = Some("/h/me/app\n/h/me/app/src");
        assert_eq!(start(known, project()).as_deref(), Some("/h/me/app/src"));
        assert_eq!(start(known, Some("/x".into())).as_deref(), Some("/x"));
        assert_eq!(start(known, None).as_deref(), Some("/h/me/app/src"));
    }

    #[test]
    fn names_for_new_folders() {
        let entry = |name: &str| FileEntry {
            name: name.into(),
            kind: FileKind::Folder,
            size: 0,
            modified_ms: 0,
            hidden: false,
        };
        assert_eq!(untitled(&[]), "untitled folder");
        let all = [entry("Untitled Folder"), entry("untitled folder 2")];
        assert_eq!(untitled(&all), "untitled folder 3");
    }
}
