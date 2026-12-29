//! Opening and closing folders: the dialog to choose one, and what stands in for a chat
//! whose folder is not open.

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{FolderInfo, Listing, OpenFolder, Place};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;

use crate::api::{self, Failure};
use crate::dom::media;
use crate::icons::{Glyph, Icon};
use crate::state::{Cockpit, use_cockpit};

/// More rows than anybody looks through; typing narrows them down.
const MAX_ROWS: usize = 300;

#[derive(Clone, Copy)]
pub struct Opener {
    pub dialog: RwSignal<bool>,
    /// The dialog to clone a repository.
    pub cloning: RwSignal<bool>,
    /// Why the last request failed.
    pub error: RwSignal<Option<String>>,
}

impl Opener {
    pub fn new() -> Self {
        Self {
            dialog: RwSignal::new(false),
            cloning: RwSignal::new(false),
            error: RwSignal::new(None),
        }
    }

    pub fn show(self) {
        self.error.set(None);
        self.dialog.set(true);
    }

    fn failed(self, cockpit: Cockpit, failure: &Failure) {
        self.error.try_set(Some(failure.message()));
        cockpit.check(failure);
    }
}

/// Whether the folder in the address can be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// Also when there is no folder, or the daemon has not said yet.
    Open,
    Closed,
    /// Open, but no longer on the disk.
    Missing,
}

pub fn standing(cockpit: Cockpit) -> Standing {
    let Some(name) = cockpit.route.with(|route| route.folder.clone()) else {
        return Standing::Open;
    };
    cockpit.folders.with(|folders| {
        let Some(list) = &folders.value else {
            return Standing::Open;
        };
        match list.iter().find(|folder| folder.name == name) {
            None => Standing::Closed,
            Some(folder) if folder.missing => Standing::Missing,
            Some(_) => Standing::Open,
        }
    })
}

/// The last part of the path, after as many parents as tell it from the other open folders.
pub fn label(folders: &[FolderInfo], folder: &FolderInfo) -> String {
    let path = folder.path.as_str();
    let is_shared = |end: &str| {
        let mut others = folders.iter().filter(|other| other.path != path);
        others.any(|other| other.path.ends_with(end))
    };
    let mut ends = path.rmatch_indices('/').map(|(at, _)| &path[at..]);
    let end = ends.find(|end| !is_shared(end)).unwrap_or(path);
    end.trim_start_matches('/').to_owned()
}

/// Opens a folder on the Mac and goes there.
pub fn open(cockpit: Cockpit, wanted: OpenFolder) {
    cockpit.opener.error.set(None);
    spawn_local(async move {
        let Some(settings) = cockpit.settings.try_get_value() else {
            return;
        };
        let folder = match api::open_folder(&settings, &wanted).await {
            Ok(folder) => folder,
            Err(failure) => return cockpit.opener.failed(cockpit, &failure),
        };
        go_to(cockpit, folder);
    });
}

/// Goes to a folder that has just been opened.
fn go_to(cockpit: Cockpit, folder: FolderInfo) {
    let name = folder.name.clone();
    let shown = cockpit.folders.try_update(|folders| {
        let list = folders.value.get_or_insert_default();
        list.retain(|other| other.name != folder.name);
        list.insert(0, folder);
    });
    if shown.is_none() {
        return;
    }
    cockpit.opener.dialog.set(false);
    cockpit.sidebar_open.set(false);
    cockpit.refresh_folders();
    let is_here = cockpit
        .route
        .with_untracked(|route| route.folder.as_ref() == Some(&name));
    // A link that was waiting for the folder keeps its chat.
    if !is_here {
        cockpit.navigate(name, None, false);
    }
}

/// Keeps a folder at the top of the list, or no longer.
pub fn pin(cockpit: Cockpit, name: String, pinned: bool) {
    cockpit.opener.error.set(None);
    spawn_local(async move {
        let Some(settings) = cockpit.settings.try_get_value() else {
            return;
        };
        match api::pin_folder(&settings, &name, pinned).await {
            Ok(folders) => {
                cockpit
                    .folders
                    .try_update(|known| known.value = Some(folders));
            }
            Err(failure) => cockpit.opener.failed(cockpit, &failure),
        }
    });
}

/// Clones a repository into the projects of the Mac, and goes to a new chat in it.
#[component]
pub fn CloneDialog() -> impl IntoView {
    let cockpit = use_cockpit();
    let open = cockpit.opener.cloning;
    let dialog = NodeRef::<html::Dialog>::new();
    let field = NodeRef::<html::Input>::new();
    let url = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if open.get() && !dialog.open() {
            // iPadOS looks at it as the field gets the focus.
            if let Some(field) = field.get_untracked() {
                let _ = field.set_attribute("autocorrect", "off");
            }
            crate::dom::show_modal(&dialog);
            focus(field.get_untracked());
        } else if !open.get() && dialog.open() {
            dialog.close();
        }
    });
    let clone = move |event: ev::SubmitEvent| {
        event.prevent_default();
        let wanted = url.get_untracked().trim().to_owned();
        if wanted.is_empty() || busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let Some(settings) = cockpit.settings.try_get_value() else {
                return;
            };
            let result = api::clone_repo(&settings, wanted).await;
            if busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(folder) => {
                    url.set(String::new());
                    // Somebody who has closed the dialog is busy with something else.
                    if open.get_untracked() {
                        open.set(false);
                        go_to(cockpit, folder);
                    } else {
                        cockpit.refresh_folders();
                    }
                }
                Err(Failure::Unreachable) => error.set(Some(format!(
                    "The connection was lost. {} goes on by itself: when it is done, the \
                     folder is in the list.",
                    crate::host::current().subject
                ))),
                Err(failure) => {
                    cockpit.check(&failure);
                    error.set(Some(failure.message()));
                }
            }
        });
    };
    view! {
        <dialog class="dialog clone" node_ref=dialog aria-labelledby="clone-title" on:close=move |_| open.set(false)>
            <div class="dialog-head">
                <h2 id="clone-title">"Clone repository"</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| open.set(false)>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <form on:submit=clone>
                <input
                    type="text"
                    node_ref=field
                    placeholder="https://github.com/owner/name"
                    aria-label="Address of the repository"
                    autocomplete="off"
                    autocapitalize="off"
                    spellcheck="false"
                    inputmode="url"
                    enterkeyhint="go"
                    readonly=busy
                    prop:value=url
                    on:input=move |event| url.set(event_target_value(&event))
                />
                <p class="clone-note" role="status">
                    {move || if busy.get() {
                        "Cloning\u{2026} You can close this. The folder is in the list when it is done.".to_owned()
                    } else {
                        format!("Clones it into your projects folder on {} and opens a new chat there.", crate::host::current().name)
                    }}
                </p>
                {move || error.get().map(|error| view! {
                    <div class="error-box" role="alert"><Icon glyph=Glyph::Alert /><span>{error}<crate::host::OfflineLink /></span></div>
                })}
                <button type="submit" class="button is-primary" disabled=move || busy.get() || url.with(|url| url.trim().is_empty())>
                    {move || if busy.get() { "Cloning\u{2026}" } else { "Clone and open" }}
                </button>
            </form>
        </dialog>
    }
}

/// Takes a folder off the list. Nothing in it changes, and what runs there goes on.
pub fn close(cockpit: Cockpit, name: String) {
    cockpit.opener.error.set(None);
    spawn_local(async move {
        let Some(settings) = cockpit.settings.try_get_value() else {
            return;
        };
        // Before the daemon tells everybody, so that nothing asks for its chats any more.
        let is_here = cockpit
            .route
            .try_with_untracked(|route| route.folder.as_ref() == Some(&name));
        if is_here == Some(true) {
            cockpit.leave_folder();
        }
        match api::close_folder(&settings, &name).await {
            Ok(left) => {
                cockpit
                    .folders
                    .try_update(|folders| folders.value = Some(left));
            }
            // Closed on another device meanwhile.
            Err(Failure::NotFound) => cockpit.refresh_folders(),
            Err(failure) => cockpit.opener.failed(cockpit, &failure),
        }
    });
}

/// In place of the chat.
#[component]
pub fn FolderNotice() -> impl IntoView {
    let cockpit = use_cockpit();
    let name = Memo::new(move |_| {
        cockpit
            .route
            .with(|route| route.folder.clone())
            .unwrap_or_default()
    });
    let missing = Memo::new(move |_| standing(cockpit) == Standing::Missing);
    // What was said about one folder does not hold for the next.
    Effect::new(move || {
        name.track();
        cockpit.opener.error.set(None);
    });
    view! {
        <div class="empty is-page">
            <h2>{name} {move || if missing.get() { " was not found" } else { " is not open" }}</h2>
            <p>{move || if missing.get() {
                format!("The folder was moved, renamed or deleted on {}. Its chats are back when it is.", crate::host::current().name)
            } else {
                "Open the folder to see its chats and to work in it.".to_owned()
            }}</p>
            {move || cockpit.opener.error.get().map(|error| view! { <p class="notice-error" role="alert">{error}</p> })}
            <div class="notice-actions">
                {move || if missing.get() {
                    view! {
                        <button type="button" class="button" on:click=move |_| close(cockpit, name.get_untracked())>"Close folder"</button>
                    }.into_any()
                } else {
                    view! {
                        <button type="button" class="button is-primary" on:click=move |_| open(cockpit, OpenFolder::Name(name.get_untracked()))>
                            "Open " {name}
                        </button>
                    }.into_any()
                }}
                <button type="button" class="button" on:click=move |_| cockpit.opener.show()>"Open another folder\u{2026}"</button>
            </div>
        </div>
    }
}

/// Those whose name, or path if it is given as well, has `needle` in it. Names that begin
/// with it come first.
fn matching(places: &[Place], needle: &str, by_path: bool) -> Vec<Place> {
    let needle = needle.trim().to_lowercase();
    let mut found: Vec<Place> = places
        .iter()
        .filter(|place| {
            place.name.to_lowercase().contains(&needle)
                || (by_path && place.path.to_lowercase().contains(&needle))
        })
        .cloned()
        .collect();
    found.sort_by_key(|place| !place.name.to_lowercase().starts_with(&needle));
    found
}

fn focus(element: Option<impl JsCast>) {
    if let Some(element) = element.and_then(|e| e.dyn_into::<HtmlElement>().ok()) {
        let _ = element.focus();
    }
}

#[component]
pub fn OpenFolderDialog() -> impl IntoView {
    let cockpit = use_cockpit();
    let opener = cockpit.opener;
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if opener.dialog.get() && !dialog.open() {
            crate::dom::show_modal(&dialog);
        } else if !opener.dialog.get() && dialog.open() {
            dialog.close();
        }
    });
    view! {
        <dialog class="dialog opener" node_ref=dialog aria-labelledby="opener-title" on:close=move |_| opener.dialog.set(false)>
            <div class="dialog-head">
                <h2 id="opener-title">"Open folder"</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| opener.dialog.set(false)>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <Show when=move || opener.dialog.get()>
                <Browser />
            </Show>
        </dialog>
    }
}

#[component]
fn Browser() -> impl IntoView {
    let cockpit = use_cockpit();
    let opener = cockpit.opener;
    let listing = RwSignal::new(None::<Listing>);
    let filter = RwSignal::new(String::new());
    let latest = StoredValue::new(0_u32);
    let root = NodeRef::<html::Div>::new();
    let field = NodeRef::<html::Input>::new();
    let list = NodeRef::<html::Div>::new();
    let crumbs = NodeRef::<html::Nav>::new();

    // The on-screen keyboard would cover the list, so there it comes only when asked for.
    let settle = move || {
        if media("(pointer: coarse)") {
            focus(list.get_untracked());
        } else {
            focus(field.get_untracked());
        }
    };
    let go = move |path: Option<String>| {
        opener.error.set(None);
        latest.update_value(|n| *n += 1);
        let request = latest.get_value();
        spawn_local(async move {
            let Some(settings) = cockpit.settings.try_get_value() else {
                return;
            };
            let result = api::browse(&settings, path.as_deref()).await;
            if latest.try_get_value() != Some(request) {
                return;
            }
            match result {
                Ok(found) => {
                    listing.set(Some(found));
                    filter.set(String::new());
                    settle();
                    request_animation_frame(move || {
                        if let Some(list) = list.try_get_untracked().flatten() {
                            list.set_scroll_top(0);
                        }
                        if let Some(crumbs) = crumbs.try_get_untracked().flatten() {
                            crumbs.set_scroll_left(crumbs.scroll_width());
                        }
                    });
                }
                Err(Failure::NotFound) => opener.error.set(Some(format!(
                    "cockpit on {} is too old for this. Update it there.",
                    crate::host::current().name
                ))),
                Err(failure) => opener.failed(cockpit, &failure),
            }
        });
    };
    go(None);
    Effect::new(move || {
        if field.get().is_some() {
            settle();
        }
    });

    let here = Memo::new(move |_| listing.with(|l| l.as_ref()?.crumbs.last().cloned()));
    let above = Memo::new(move |_| {
        listing.with(|l| {
            let crumbs = &l.as_ref()?.crumbs;
            Some(crumbs[..crumbs.len().checked_sub(1)?].last()?.path.clone())
        })
    });
    let recent = Memo::new(move |_| {
        listing.with(|l| {
            l.as_ref()
                .map_or(vec![], |l| matching(&l.recent, &filter.get(), true))
        })
    });
    let folders = Memo::new(move |_| {
        listing.with(|l| {
            l.as_ref()
                .map_or(vec![], |l| matching(&l.folders, &filter.get(), false))
        })
    });
    let go_up = move || {
        if let Some(above) = above.get_untracked() {
            go(Some(above));
        }
    };
    let choose = move |path: String| open(cockpit, OpenFolder::Path(path));
    // The home folder itself cannot be opened.
    let can_open = move || above.with(Option::is_some);
    let open_here = move || {
        if let Some(here) = here.get_untracked().filter(|_| untrack(can_open)) {
            choose(here.path);
        }
    };

    let on_keydown = move |event: ev::KeyboardEvent| {
        let focused = document().active_element();
        let in_field = focused.as_ref().is_some_and(|e| e.tag_name() == "INPUT");
        let is_plain = !event.ctrl_key() && !event.meta_key() && !event.alt_key();
        if event.is_composing() {
            return;
        }
        match event.key().as_str() {
            // The browser closes the dialog, and nothing behind it.
            "Escape" => event.stop_propagation(),
            "Enter" if !is_plain => {
                event.prevent_default();
                open_here();
            }
            "Enter" if in_field => {
                event.prevent_default();
                if filter.with_untracked(|text| text.trim().is_empty()) {
                    return;
                }
                if let Some(place) = recent.with_untracked(|places| places.first().cloned()) {
                    choose(place.path);
                } else if let Some(place) = folders.with_untracked(|all| all.first().cloned()) {
                    go(Some(place.path));
                }
            }
            "Backspace" if !event.repeat() && filter.with_untracked(String::is_empty) => {
                event.prevent_default();
                go_up();
            }
            step @ ("ArrowDown" | "ArrowUp") => {
                event.prevent_default();
                let Some(rows) = root
                    .get_untracked()
                    .and_then(|root| root.query_selector_all(".place").ok())
                else {
                    return;
                };
                let count = rows.length();
                let at = (0..count).find(|&i| rows.item(i).as_ref() == focused.as_deref());
                match (step, at) {
                    ("ArrowDown", at) => {
                        focus(rows.item(at.map_or(0, |at| (at + 1).min(count.max(1) - 1))));
                    }
                    (_, Some(0)) => focus(field.get_untracked()),
                    (_, Some(at)) => focus(rows.item(at - 1)),
                    (_, None) => {}
                }
            }
            key if is_plain && !in_field && key != " " && key.chars().count() == 1 => {
                // The letter then goes into the field.
                focus(field.get_untracked());
            }
            _ => {}
        }
    };

    let short = move |path: &str| {
        let home = listing.with(|l| Some(l.as_ref()?.crumbs.first()?.path.clone()));
        let inside = home.and_then(|home| path.strip_prefix(&home).map(str::to_owned));
        inside.map_or(path.to_owned(), |inside| format!("~{inside}"))
    };
    let row = move |place: Place, is_recent: bool| {
        let path = place.path.clone();
        let on_click = move |_| {
            if is_recent {
                choose(path.clone());
            } else {
                go(Some(path.clone()));
            }
        };
        view! {
            <li>
                <button type="button" class="place" on:click=on_click>
                    <Icon glyph=Glyph::Folder />
                    <span class="place-name">{place.name}</span>
                    {is_recent.then(|| view! { <span class="place-path">{short(&place.path)}</span> })}
                    {place.is_open.then(|| view! { <span class="place-path">"open"</span> })}
                    {(!is_recent).then(|| view! { <Icon glyph=Glyph::Chevron /> })}
                </button>
            </li>
        }
    };
    let rows = move |places: Vec<Place>, is_recent: bool| {
        let shown = places.into_iter().take(MAX_ROWS);
        view! { <ul>{shown.map(|place| row(place, is_recent)).collect_view()}</ul> }
    };
    let note = move || {
        listing
            .with(Option::is_none)
            .then_some("Loading folders\u{2026}")
            .or_else(|| {
                let count = folders.with(Vec::len);
                match count {
                    0 if filter.with(|text| text.trim().is_empty()) => Some("No folders in here."),
                    0 if recent.with(Vec::is_empty) => Some("No folder matches."),
                    0 => None,
                    _ if count > MAX_ROWS => Some("There are more. Type to narrow them down."),
                    _ => None,
                }
            })
    };

    view! {
        <div class="browser" node_ref=root on:keydown=on_keydown>
            <div class="crumb-bar">
                <button type="button" class="icon-button crumb-up" aria-label="Up one folder" title="Up one folder" disabled=move || !can_open() on:click=move |_| go_up()>
                    <Icon glyph=Glyph::ArrowDown />
                </button>
                <nav class="crumbs" aria-label="Where you are" node_ref=crumbs>
                    {move || listing.with(|l| l.as_ref().map(|l| l.crumbs.clone())).unwrap_or_default().into_iter().enumerate().map(|(nth, crumb)| {
                        let is_here = here.with_untracked(|here| here.as_ref() == Some(&crumb));
                        view! {
                            {(nth > 0).then(|| view! { <span class="crumb-slash" aria-hidden="true">"/"</span> })}
                            <button type="button" class="crumb" aria-current=is_here.then_some("location") on:click=move |_| go(Some(crumb.path.clone()))>
                                {crumb.name}
                            </button>
                        }
                    }).collect_view()}
                </nav>
            </div>
            <div class="filter">
                <Icon glyph=Glyph::Search />
                <input
                    type="search"
                    node_ref=field
                    placeholder="Type to filter"
                    aria-label="Filter folders"
                    autocomplete="off"
                    autocapitalize="off"
                    spellcheck="false"
                    prop:value=filter
                    on:input=move |event| filter.set(event_target_value(&event))
                />
            </div>
            <Show when=move || opener.error.with(Option::is_some)>
                <div class="error-box" role="alert">
                    <Icon glyph=Glyph::Alert />
                    <span>{move || opener.error.get()}<crate::host::OfflineLink /></span>
                </div>
            </Show>
            <div class="places" node_ref=list tabindex="-1" role="region" aria-label="Folders">
                {move || recent.with(|places| !places.is_empty()).then(|| view! { <h3>"Recently used"</h3> {rows(recent.get(), true)} })}
                {move || recent.with(|places| !places.is_empty()).then(|| here.get().map(|here| view! { <h3>"In " {here.name}</h3> }))}
                {move || rows(folders.get(), false)}
                {move || note().map(|text| view! { <p class="place-note" role="status">{text}</p> })}
            </div>
            <div class="opener-foot">
                <button type="button" class="button is-primary" disabled=move || !can_open() on:click=move |_| open_here()>
                    <span>"Open " {move || here.get().filter(|_| can_open()).map(|here| here.name)}</span>
                </button>
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtering() {
        let place = |name: &str| Place {
            name: name.into(),
            path: format!("/w/Api/{name}"),
            is_open: false,
        };
        let places = ["my-app", "App", "other"].map(place);
        let names = |needle: &str, by_path| -> Vec<String> {
            let found = matching(&places, needle, by_path);
            found.into_iter().map(|place| place.name).collect()
        };
        assert_eq!(names(" ", false), ["my-app", "App", "other"]);
        assert_eq!(names("app", false), ["App", "my-app"]);
        assert!(names("api", false).is_empty());
        assert_eq!(names("api/o", true), ["other"]);
    }

    #[test]
    fn labels() {
        let folder = |path: &str| FolderInfo {
            name: "x".into(),
            path: path.into(),
            session_count: 0,
            last_activity_ms: None,
            running: false,
            working: Vec::new(),
            waiting: false,
            git_branch: None,
            trusted: true,
            missing: false,
            flag: None,
            pinned: false,
        };
        let all = ["/w/a/app", "/w/b/app", "/w/lib"].map(folder);
        let labels = all.each_ref().map(|folder| label(&all, folder));
        assert_eq!(labels, ["a/app", "b/app", "lib"]);
        let all = ["/w/a/x/app", "/w/b/x/app", "/w/my-app"].map(folder);
        let labels = all.each_ref().map(|folder| label(&all, folder));
        assert_eq!(labels, ["a/x/app", "b/x/app", "my-app"]);
    }
}
