//! What the Finder looks like, and what the mouse and fingers do in it.

use std::collections::HashSet;

use leptos::html;
use leptos::prelude::*;
use protocol::{FileEntry, FileKind};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{DragEvent, Element, MouseEvent, PointerEvent};

use super::items::{By, Item, Order, arrange, crumbs, date, extension, is_within, join, kind};
use super::items::{name_of, parent, size};
use super::keys::on_key;
use super::menu::{AskTrash, Menu, MenuView};
use super::select::{Selection, Way};
use super::upload::UploadTray;
use super::view::{Content, FileView};
use super::window::Lights;
use super::window::is_phone;
use super::{ErrorLine, Files, ORDER_KEY, ROWS, View, focus, focus_view, use_files};
use crate::attachments::{has_files, list};
use crate::dom::{media, now_ms, sleep, storage};
use crate::icons::{Glyph, Icon};
use crate::opener;
use crate::route::encode;

/// How long a finger rests on something for its menu, and how far it may move meanwhile.
const PRESS_MS: u32 = 500;
const PRESS_ROOM: f64 = 10.0;
/// Where projects are kept, by a custom that macOS knows but does not begin itself.
const DEVELOPER: &str = "Developer";
/// Names of these in the home folder are favourites, if they exist.
const FAVOURITES: [&str; 7] = [
    DEVELOPER,
    "Desktop",
    "Documents",
    "Downloads",
    "Pictures",
    "Movies",
    "Music",
];

pub fn id_of(path: &str) -> String {
    format!("file-{}", encode(path))
}

fn target_of(event: &web_sys::Event) -> Option<Element> {
    let target = event.target()?.dyn_into::<web_sys::Node>().ok()?;
    match target.dyn_into::<Element>() {
        Ok(element) => Some(element),
        Err(node) => node.parent_element(),
    }
}

/// The value of an attribute here or on the closest element around that has it.
fn closest(target: &Element, name: &str) -> Option<String> {
    let found = target.closest(&format!("[{name}]")).ok()??;
    found.get_attribute(name)
}

/// What is dragged, and what it is over.
#[derive(Clone, Copy)]
struct Drag {
    /// Nothing while files of the device are dragged.
    paths: StoredValue<Vec<String>>,
    over: RwSignal<Option<String>>,
}

#[component]
pub fn Finder() -> impl IntoView {
    let files = use_files();
    let drag = Drag {
        paths: StoredValue::new(Vec::new()),
        over: RwSignal::new(None),
    };
    provide_context(drag);
    let picker = NodeRef::<html::Input>::new();
    let typed = StoredValue::new((String::new(), 0));
    // The last pointer was a finger. Those open with a tap, and scroll instead of dragging.
    let by_touch = RwSignal::new(media("(pointer: coarse)"));
    let press = StoredValue::new(None::<(u32, f64, f64)>);
    let presses = StoredValue::new(0_u32);
    let swallow = StoredValue::new(false);
    let is_behind =
        Memo::new(move |_| files.shown.with(Option::is_some) || files.asking.with(Option::is_some));
    Effect::new(move |once: Option<()>| {
        if once.is_none() {
            focus_view();
        }
    });

    let open_menu = move |target: &Element, x: i32, y: i32| {
        let Some(section) = target.closest(".files").ok().flatten() else {
            return;
        };
        let edge = section.get_bounding_client_rect();
        match closest(target, "data-path") {
            Some(path) if files.picked.with_untracked(|picked| picked.has(&path)) => {}
            Some(path) => {
                go_to_column(files, parent(&path));
                files.picked.set(Selection::one(&path));
            }
            None => {
                if let Some(folder) = closest(target, "data-into") {
                    go_to_column(files, &folder);
                }
                files.picked.set(Selection::default());
            }
        }
        files.menu.set(Some(Menu {
            x: f64::from(x) - edge.left(),
            y: f64::from(y) - edge.top(),
        }));
    };
    let in_view = |event: &web_sys::Event| {
        let target = target_of(event)?;
        let is_field = target.closest("input, .files-more, .finder-preview").ok()?;
        let view = target.closest(".finder-view").ok()?;
        view.filter(|_| is_field.is_none()).map(|_| target)
    };

    let on_down = move |event: PointerEvent| {
        let is_touch = event.pointer_type() == "touch";
        by_touch.set(is_touch);
        swallow.set_value(false);
        press.set_value(None);
        let Some(target) = in_view(&event) else {
            return;
        };
        let (x, y) = (event.client_x(), event.client_y());
        if !is_touch {
            // Not every Safari sends `contextmenu` for the trackpad of an iPad.
            if event.button() == 2 {
                open_menu(&target, x, y);
            }
            return;
        }
        if !event.is_primary() {
            return;
        }
        presses.update_value(|n| *n += 1);
        let id = presses.get_value();
        press.set_value(Some((id, x.into(), y.into())));
        spawn_local(async move {
            sleep(PRESS_MS).await;
            let is_same = press.try_with_value(|press| press.is_some_and(|press| press.0 == id));
            if is_same == Some(true) {
                press.set_value(None);
                swallow.set_value(true);
                open_menu(&target, x, y);
            }
        });
    };
    let on_move = move |event: PointerEvent| {
        if let Some((_, x, y)) = press.get_value() {
            let (dx, dy) = (
                f64::from(event.client_x()) - x,
                f64::from(event.client_y()) - y,
            );
            if dx.hypot(dy) > PRESS_ROOM {
                press.set_value(None);
            }
        }
    };
    let on_context = move |event: MouseEvent| {
        if let Some(target) = in_view(&event) {
            event.prevent_default();
            press.set_value(None);
            open_menu(&target, event.client_x(), event.client_y());
        }
    };
    let on_click = move |event: MouseEvent| {
        if swallow.get_value() {
            swallow.set_value(false);
            return;
        }
        let Some(target) = in_view(&event) else {
            return;
        };
        focus(".finder-view");
        if target.closest(".file-more").is_ok_and(|t| t.is_some()) {
            open_menu(&target, event.client_x(), event.client_y());
            return;
        }
        let Some(path) = closest(&target, "data-path") else {
            if let Some(folder) = closest(&target, "data-into") {
                go_to_column(files, &folder);
            }
            files.picked.set(Selection::default());
            return;
        };
        if target.closest(".file-twist").is_ok_and(|t| t.is_some()) {
            let is_open = files.unfolded.with_untracked(|all| all.contains(&path));
            files.fold(&path, !is_open);
            return;
        }
        go_to_column(files, parent(&path));
        if event.meta_key() || event.ctrl_key() {
            files.picked.update(|picked| picked.toggle(&path));
        } else if event.shift_key() {
            let rows = files.rows.get_untracked();
            files.picked.update(|picked| picked.extend(&rows, &path));
        } else {
            files.picked.set(Selection::one(&path));
            if by_touch.get_untracked() {
                files.open_chosen();
            }
        }
    };
    let on_double = move |event: MouseEvent| {
        let is_plain = !by_touch.get_untracked() && !event.meta_key() && !event.shift_key();
        let target = in_view(&event).filter(|_| is_plain);
        let is_item = target.is_some_and(|target| {
            let is_twist = target.closest(".file-twist").is_ok_and(|t| t.is_some());
            !is_twist && closest(&target, "data-path").is_some()
        });
        if is_item {
            files.open_chosen();
        }
    };

    let on_drag_start = move |event: DragEvent| {
        let path = in_view(&event).and_then(|target| closest(&target, "data-path"));
        let (Some(path), Some(transfer)) = (path, event.data_transfer()) else {
            return;
        };
        if !files.picked.with_untracked(|picked| picked.has(&path)) {
            go_to_column(files, parent(&path));
            files.picked.set(Selection::one(&path));
        }
        let paths = files.chosen_paths();
        // Without data, Safari does not begin.
        let _ = transfer.set_data("application/x-cockpit-files", &paths.join("\n"));
        transfer.set_effect_allowed("copyMove");
        drag.paths.set_value(paths);
    };
    // Where a drop would go, if it may go there.
    let landing = move |event: &DragEvent| -> Option<(String, bool)> {
        let target = target_of(event)?;
        let into = closest(&target, "data-into").or_else(|| untrack(|| files.target()))?;
        let is_new = event.data_transfer().as_ref().is_some_and(has_files);
        let fits = drag.paths.with_value(|paths| {
            let moves = |path: &String| !is_within(&into, path);
            !paths.is_empty()
                && paths.iter().all(moves)
                && (event.alt_key() || paths.iter().any(|path| parent(path) != into))
        });
        (is_new || fits).then_some((into, is_new))
    };
    let on_over = move |event: DragEvent| {
        let landing = landing(&event);
        if let (Some((_, is_new)), Some(transfer)) = (&landing, event.data_transfer()) {
            event.prevent_default();
            event.stop_propagation();
            let copies = *is_new || event.alt_key();
            transfer.set_drop_effect(if copies { "copy" } else { "move" });
        }
        let over = landing.map(|(into, _)| into);
        if drag.over.with_untracked(|now| *now != over) {
            drag.over.set(over);
        }
    };
    let on_leave = move |event: DragEvent| {
        let node = |target: Option<web_sys::EventTarget>| target?.dyn_into::<web_sys::Node>().ok();
        let finder = node(event.current_target());
        let to = node(event.related_target());
        if !finder.is_some_and(|finder| to.is_some() && finder.contains(to.as_ref())) {
            drag.over.set(None);
        }
    };
    let on_drop = move |event: DragEvent| {
        drag.over.set(None);
        let paths = drag.paths.try_update_value(std::mem::take);
        // `landing` would no longer find what is dragged.
        drag.paths.set_value(paths.clone().unwrap_or_default());
        let landing = landing(&event);
        drag.paths.set_value(Vec::new());
        let Some((into, is_new)) = landing else {
            return;
        };
        event.prevent_default();
        event.stop_propagation();
        if is_new {
            let dropped = event.data_transfer().and_then(|transfer| transfer.files());
            files.upload(Some(into), list(dropped));
        } else {
            files.place(paths.unwrap_or_default(), into, !event.alt_key());
        }
    };
    let on_pick = move |_| {
        if let Some(picker) = picker.get_untracked() {
            files.upload(
                files.upload_into.try_update_value(Option::take).flatten(),
                list(picker.files()),
            );
            // The same file can be chosen again.
            picker.set_value("");
        }
    };

    view! {
        <div
            class="finder"
            class:has-places=files.places_open
            on:keydown=move |event| on_key(files, typed, &event)
            on:pointerover=move |event: PointerEvent| {
                let is_touch = event.pointer_type() == "touch";
                if by_touch.get_untracked() != is_touch {
                    by_touch.set(is_touch);
                }
            }
            on:pointerdown=on_down
            on:pointermove=on_move
            on:pointerup=move |_| press.set_value(None)
            on:pointercancel=move |_| press.set_value(None)
            on:contextmenu=on_context
            on:dragstart=on_drag_start
            on:dragover=on_over
            on:dragleave=on_leave
            on:drop=on_drop
            on:dragend=move |_| {
                drag.paths.set_value(Vec::new());
                drag.over.set(None);
            }
        >
            <div class="finder-page" inert=is_behind>
                <Places />
                <Lights />
                <div class="finder-shade" on:click=move |_| files.places_open.set(false)></div>
                <Toolbar />
                <div class="finder-main" on:click=on_click on:dblclick=on_double>
                    {move || files.error.get().filter(|_| !is_behind.get()).map(|error| view! { <ErrorLine error=error /> })}
                    {move || match files.view.get() {
                        View::List => view! { <ListView by_touch=by_touch /> }.into_any(),
                        View::Icons => view! { <IconView by_touch=by_touch /> }.into_any(),
                        View::Columns => view! { <ColumnView by_touch=by_touch /> }.into_any(),
                    }}
                </div>
                <div class="finder-foot">
                    <UploadTray uploads=files.uploads />
                    <PathBar />
                    <StatusBar />
                </div>
                <input type="file" class="files-picker" multiple hidden node_ref=picker aria-hidden="true" tabindex="-1" on:change=on_pick />
            </div>
            {move || files.menu.get().map(|menu| view! { <MenuView menu=menu swallow=swallow /> })}
            {move || files.asking.get().map(|paths| view! { <AskTrash paths=paths /> })}
            {move || files.shown.get().map(|path| view! {
                <div class="finder-veil is-dark" on:click=move |_| files.close_file()></div>
                <FileView path=path alone=false />
            })}
        </div>
    }
}

/// In the column view, whatever is clicked makes its folder the one in use.
fn go_to_column(files: Files, folder: &str) {
    if files.view.get_untracked() == View::Columns {
        files.settle(folder, Way::New);
    }
}

// ---------------------------------------------------------------- around the files

#[component]
fn Places() -> impl IntoView {
    let files = use_files();
    let drag = expect_context::<Drag>();
    let favourites = Memo::new(move |_| {
        let Some(home) = files.home.get() else {
            return Vec::new();
        };
        let mut all = vec![("Home".to_owned(), home.clone())];
        files.listings.with(|listings| {
            // Until home has been listed, those that macOS does not let anybody delete.
            let known = listings.get(&home);
            let exists = |name: &&str| {
                let is_it = |e: &FileEntry| e.name == *name && e.kind == FileKind::Folder;
                known.map_or(*name != DEVELOPER, |listing| {
                    listing.entries.iter().any(is_it)
                })
            };
            let there = FAVOURITES.iter().filter(|name| exists(name));
            all.extend(there.map(|name| ((*name).to_owned(), join(&home, name))));
        });
        all
    });
    // Which of them exist.
    Effect::new(move |asked: Option<bool>| {
        let home = files.home.get();
        match (asked, home) {
            (Some(true), _) => true,
            (_, Some(home)) => {
                if !files.listings.with_untracked(|all| all.contains_key(&home)) {
                    files.fetch_soon(home);
                }
                true
            }
            _ => false,
        }
    });
    let projects = Memo::new(move |_| {
        files.cockpit.folders.with(|folders| {
            let open = folders.value.as_deref().unwrap_or_default();
            let there = open.iter().filter(|folder| !folder.missing);
            there
                .map(|folder| (opener::label(open, folder), folder.path.clone()))
                .collect::<Vec<_>>()
        })
    });
    let group = move |title: &'static str, places: Memo<Vec<(String, String)>>| {
        view! {
            <Show when=move || places.with(|places| !places.is_empty())>
                <h3>{title}</h3>
                <For each=move || places.get() key=Clone::clone let:place>
                    {
                        let (name, path) = place;
                        let (is, into, to) = (path.clone(), path.clone(), path.clone());
                        let is_here = Memo::new(move |_| files.here.with(|here| here.as_ref() == Some(&is)));
                        let is_target = Memo::new(move |_| drag.over.with(|over| over.as_ref() == Some(&into)));
                        let glyph = match name.as_str() {
                            _ if title == "Projects" => Glyph::Folder,
                            "Desktop" | "Home" => Glyph::Laptop,
                            "Documents" => Glyph::File,
                            "Downloads" => Glyph::Download,
                            _ => Glyph::Folder,
                        };
                        view! {
                            <button type="button" class="finder-place" class:is-target=is_target data-into=path aria-current=move || is_here.get().then_some("location") on:click=move |_| files.go_place(to.clone())>
                                <Icon glyph=glyph />
                                <span>{name}</span>
                            </button>
                        }
                    }
                </For>
            </Show>
        }
    };
    view! {
        <nav class="finder-places" aria-label="Places">
            {group("Favourites", favourites)}
            {group("Projects", projects)}
        </nav>
    }
}

#[component]
fn Toolbar() -> impl IntoView {
    let files = use_files();
    let title = move || match files.target() {
        Some(path) if files.home.get().as_ref() == Some(&path) => "Home".to_owned(),
        Some(path) => name_of(&path).to_owned(),
        None => "Files".into(),
    };
    let is_out = move |way| files.history.with(|history| history.next(way).is_none());
    // On a phone, back is always the folder around this one.
    let is_top = move || {
        files
            .here
            .with(|here| here.is_none() || *here == files.home.get())
    };
    let nowhere = move || files.here.with(Option::is_none);
    let switch = move |view: View, glyph: Glyph, name: &'static str| {
        view! {
            <button type="button" aria-label=name title=name aria-pressed=move || (files.view.get() == view).to_string() on:click=move |_| { files.set_view(view); focus_view(); }>
                <Icon glyph=glyph />
            </button>
        }
    };
    view! {
        <div class="finder-bar">
            <button type="button" class="icon-button finder-shows-places" aria-label="Places" title="Places" aria-expanded=move || files.places_open.get().to_string() on:click=move |_| files.places_open.update(|open| *open = !*open)>
                <Icon glyph=Glyph::Panel />
            </button>
            <button type="button" class="icon-button finder-back" aria-label="Back" title="Back (\u{2318}[)" disabled=move || if is_phone() { is_top() } else { is_out(Way::Back) } on:click=move |_| if is_phone() { files.up() } else { files.turn(Way::Back) }>
                <Icon glyph=Glyph::Chevron />
            </button>
            <button type="button" class="icon-button finder-forward" aria-label="Forward" title="Forward (\u{2318}])" disabled=move || is_out(Way::Forward) on:click=move |_| files.turn(Way::Forward)>
                <Icon glyph=Glyph::Chevron />
            </button>
            <h2>{title}</h2>
            <div class="finder-tools">
                <div class="finder-views" role="group" aria-label="View">
                    {switch(View::Icons, Glyph::Tiles, "Icons")}
                    {switch(View::List, Glyph::Rows, "List")}
                    {switch(View::Columns, Glyph::Columns, "Columns")}
                </div>
                <button type="button" class="icon-button" aria-label="New folder" title="New folder" disabled=nowhere on:click=move |_| files.new_folder()>
                    <Icon glyph=Glyph::FolderPlus />
                </button>
                <button type="button" class="icon-button" aria-label="Upload" title="Upload to this folder" disabled=nowhere on:click=move |_| files.choose_uploads(None)>
                    <Icon glyph=Glyph::Upload />
                </button>
                <div class="filter">
                    <Icon glyph=Glyph::Search />
                    <input
                        type="search"
                        placeholder="Search"
                        aria-label="Search in this folder"
                        autocomplete="off"
                        autocapitalize="off"
                        spellcheck="false"
                        prop:value=files.filter
                        on:input=move |event| { files.filter.set(event_target_value(&event)); files.limit.set(ROWS); }
                        on:keydown=move |event| {
                            // On to what was found.
                            if event.key() == "ArrowDown" || (event.key() == "Enter" && !event.is_composing()) {
                                event.prevent_default();
                                event.stop_propagation();
                                let first = files.rows.with_untracked(|rows| rows.first().map(|item| item.path.clone()));
                                if let Some(first) = first {
                                    files.pick(&first);
                                }
                                focus(".finder-view");
                            }
                        }
                    />
                </div>
            </div>
            <button type="button" class="icon-button finder-more" aria-label="More" title="More" disabled=nowhere on:click=move |_| {
                files.picked.set(Selection::default());
                files.menu.set(Some(Menu { x: 0.0, y: 0.0 }));
            }>
                <Icon glyph=Glyph::More />
            </button>
            // On a phone, where there are no lights. One comes back to where one was.
            <button type="button" class="icon-button finder-close" aria-label="Close the files" title="Close (Esc)" on:click=move |_| files.put_away()>
                <Icon glyph=Glyph::Close />
            </button>
        </div>
    }
}

#[component]
fn PathBar() -> impl IntoView {
    let files = use_files();
    let trail = Memo::new(move |_| {
        let (Some(home), Some(here)) = (files.home.get(), files.here.get()) else {
            return Vec::new();
        };
        let mut trail: Vec<_> = crumbs(&home, &here)
            .into_iter()
            .map(|(name, path)| (name, path, true))
            .collect();
        if let [item] = &files.chosen()[..] {
            let is_folder = item.entry.kind == FileKind::Folder;
            // One in an unfolded folder has more of them above it.
            let between = crumbs(&here, parent(&item.path)).into_iter().skip(1);
            trail.extend(between.map(|(name, path)| (name, path, true)));
            trail.push((item.entry.name.clone(), item.path.clone(), is_folder));
        }
        trail
    });
    let bar = NodeRef::<html::Div>::new();
    Effect::new(move || {
        trail.track();
        request_animation_frame(move || {
            if let Some(bar) = bar.try_get_untracked().flatten() {
                bar.set_scroll_left(bar.scroll_width());
            }
        });
    });
    view! {
        <div class="finder-path" role="navigation" aria-label="Where you are" node_ref=bar>
            {move || trail.get().into_iter().enumerate().map(|(nth, (name, path, is_folder))| {
                let into = is_folder.then(|| path.clone());
                view! {
                    {(nth > 0).then(|| view! { <Icon glyph=Glyph::Chevron /> })}
                    <button type="button" data-into=into disabled=!is_folder on:click=move |_| { files.go(path.clone()); focus_view(); }>
                        <Picture kind=if is_folder { FileKind::Folder } else { FileKind::File } />
                        {name}
                    </button>
                }
            }).collect_view()}
        </div>
    }
}

#[component]
fn StatusBar() -> impl IntoView {
    let files = use_files();
    let text = move || {
        let total = files.rows.with(Vec::len);
        let listed = files.here.with(|here| {
            let here = here.as_ref()?;
            files.listings.with(|all| {
                let listing = all.get(here)?;
                Some((listing.entries.len(), listing.total as usize))
            })
        });
        let items = |count: usize| match count {
            1 => "1 item".to_owned(),
            count => format!("{count} items"),
        };
        if files.busy.get() || (listed.is_none() && files.error.with(Option::is_none)) {
            return "Loading\u{2026}".into();
        }
        let chosen = files.chosen().len();
        let mut text = if chosen > 0 {
            format!("{chosen} of {total} selected")
        } else {
            items(total)
        };
        if let Some((count, all)) = listed.filter(|(count, all)| count < all) {
            text.push_str(&format!(", only the first {count} of {all} are listed"));
        }
        text
    };
    view! { <p class="finder-status" role="status">{text}</p> }
}

// ---------------------------------------------------------------- the three views

/// A folder in the blue of the Finder, or a sheet of paper, with the ending of its name if
/// there is room for that.
#[component]
fn Picture(kind: FileKind, #[prop(optional)] ending: String) -> impl IntoView {
    if kind == FileKind::Folder {
        return view! {
            <svg class="file-picture is-folder" viewBox="0 0 32 32" aria-hidden="true" focusable="false">
                <path class="back" d="M2 8.5A2.5 2.5 0 0 1 4.5 6h7.2c.8 0 1.5.3 2 .9L15.3 9h12.2a2.5 2.5 0 0 1 2.5 2.5V24H2Z" />
                <path class="front" d="M2 13.5A2.5 2.5 0 0 1 4.5 11h23a2.5 2.5 0 0 1 2.5 2.5v11a2.5 2.5 0 0 1-2.5 2.5h-23A2.5 2.5 0 0 1 2 24.5Z" />
            </svg>
        }
        .into_any();
    }
    let ending = Some(ending.to_uppercase()).filter(|e| (1..=5).contains(&e.chars().count()));
    view! {
        <svg class="file-picture" viewBox="0 0 32 32" aria-hidden="true" focusable="false">
            <path class="sheet" d="M7.5 2.5h11l7 7v18a2 2 0 0 1-2 2h-16a2 2 0 0 1-2-2v-23a2 2 0 0 1 2-2Z" />
            <path class="corner" d="M18.5 2.5v5a2 2 0 0 0 2 2h5" />
            {ending.map(|ending| view! { <text x="15.5" y="23.5" text-anchor="middle">{ending}</text> })}
        </svg>
    }
    .into_any()
}

/// Its name, or the field to change it.
#[component]
fn Name(path: String, name: String) -> impl IntoView {
    let files = use_files();
    let is = path.clone();
    let renames = Memo::new(move |_| files.renaming.with(|now| now.as_ref() == Some(&is)));
    move || {
        if !renames.get() {
            let title = name.clone();
            return view! { <span class="file-name" title=title>{name.clone()}</span> }.into_any();
        }
        let field = NodeRef::<html::Input>::new();
        let end = stem(&name);
        Effect::new(move || {
            if let Some(field) = field.get() {
                let _ = field.focus();
                let _ = field.set_selection_range(0, end);
            }
        });
        let path = StoredValue::new(path.clone());
        let done = move |refocus: bool| {
            // Going away with the focus, the field says once more that it lost it.
            let field = field.try_get_untracked().flatten();
            if let (Some(field), Some(path)) = (field, path.try_get_value()) {
                files.rename(path, field.value());
                if refocus {
                    focus_view();
                }
            }
        };
        view! {
            <input
                class="file-field"
                node_ref=field
                aria-label="New name"
                value=name.clone()
                autocomplete="off"
                autocapitalize="off"
                spellcheck="false"
                enterkeyhint="done"
                maxlength="255"
                on:keydown=move |event| if event.key() == "Enter" && !event.is_composing() {
                    event.prevent_default();
                    done(true);
                }
                on:blur=move |_| done(false)
            />
        }
        .into_any()
    }
}

/// How long the name is without its extension, which is what one wants to change.
fn stem(name: &str) -> u32 {
    let end = name.rfind('.').filter(|at| *at > 0).unwrap_or(name.len());
    name[..end].encode_utf16().count() as u32
}

/// One file of a view: selected or not, dragged onto, and with what the mouse needs to know.
#[component]
fn Entry(
    item: Item,
    by_touch: RwSignal<bool>,
    /// In a column: the folder whose contents the next one shows.
    #[prop(optional)]
    is_open: Option<Signal<bool>>,
    children: Children,
) -> impl IntoView {
    let files = use_files();
    let drag = expect_context::<Drag>();
    let path = item.path;
    let (is, target, field) = (path.clone(), path.clone(), path.clone());
    let is_folder = item.entry.kind == FileKind::Folder;
    let is_picked = Memo::new(move |_| files.picked.with(|picked| picked.has(&is)));
    let is_target =
        Memo::new(move |_| is_folder && drag.over.with(|over| over.as_ref() == Some(&target)));
    let renames = Memo::new(move |_| files.renaming.with(|now| now.as_ref() == Some(&field)));
    let is_open = move || is_open.is_some_and(|is_open| is_open.get());
    view! {
        <div
            class="file"
            role="option"
            id=id_of(&path)
            aria-selected=move || is_picked.get().to_string()
            class:is-hidden=item.entry.hidden
            class:is-target=is_target
            class:is-open=is_open
            // A finger that rests here wants the menu.
            draggable=move || (!by_touch.get() && !renames.get()).to_string()
            data-into=is_folder.then(|| path.clone())
            data-path=path
        >
            {children()}
        </div>
    }
}

type Key = (String, usize, FileKind, u64, u64);

fn key_of(item: &Item) -> Key {
    let entry = &item.entry;
    let path = item.path.clone();
    (path, item.depth, entry.kind, entry.size, entry.modified_ms)
}

fn lead_id(files: Files) -> Option<String> {
    files
        .picked
        .with(|picked| picked.lead.as_deref().map(id_of))
}

#[component]
fn ShowMore(total: Signal<usize>, limit: Signal<usize>, more: Callback<()>) -> impl IntoView {
    move || {
        let left = total
            .get()
            .checked_sub(limit.get())
            .filter(|left| *left > 0)?;
        Some(view! {
            <button type="button" class="button files-more" on:click=move |_| more.run(())>
                {format!("Show more ({left} left)")}
            </button>
        })
    }
}

/// Said in the middle of a folder that has nothing to show.
#[component]
fn Nothing() -> impl IntoView {
    let files = use_files();
    move || {
        let is_listed = files.here.with(|here| {
            let here = here.as_ref()?;
            Some(files.listings.with(|all| all.contains_key(here)))
        });
        (is_listed == Some(true) && files.rows.with(Vec::is_empty)).then(|| {
            let is_searching = files.filter.with(|filter| !filter.trim().is_empty());
            let text = if is_searching {
                "Nothing found"
            } else {
                "This folder is empty"
            };
            view! { <p class="files-note">{text}</p> }
        })
    }
}

#[component]
fn FolderMore() -> impl IntoView {
    let files = use_files();
    let total = Signal::derive(move || files.rows.with(Vec::len));
    let more = Callback::new(move |()| files.limit.update(|limit| *limit += ROWS));
    view! { <ShowMore total=total limit=files.limit.into() more=more /> }
}

fn shown_rows(files: Files) -> Vec<Item> {
    let limit = files.limit.get();
    files
        .rows
        .with(|rows| rows.iter().take(limit).cloned().collect())
}

#[component]
fn ListView(by_touch: RwSignal<bool>) -> impl IntoView {
    let files = use_files();
    let now = now_ms();
    let header = move |by: By, name: &'static str| {
        let is_by = move || {
            files
                .order
                .with(|order| (order.by == by).then_some(order.is_reversed))
        };
        let sort = move || match is_by() {
            None => "none",
            Some(false) => "ascending",
            Some(true) => "descending",
        };
        view! {
            <div role="columnheader" aria-sort=sort>
                <button type="button" on:click=move |_| {
                    files.order.update(|order| *order = order.press(by));
                    storage::set(ORDER_KEY, &files.order.with_untracked(|order: &Order| order.save()));
                }>
                    <span>{name}</span>
                    {move || is_by().map(|_| view! { <Icon glyph=Glyph::Chevron /> })}
                </button>
            </div>
        }
    };
    view! {
        <div class="finder-scroll finder-list" data-into=move || files.here.get()>
            <div class="finder-head" role="row">
                {header(By::Name, "Name")}
                {header(By::Date, "Date Modified")}
                {header(By::Size, "Size")}
                {header(By::Kind, "Kind")}
            </div>
            <div class="finder-view" role="listbox" aria-multiselectable="true" aria-label="Contents of the folder" tabindex="0" aria-activedescendant=move || lead_id(files) aria-busy=move || files.busy.get().to_string()>
                <For each=move || shown_rows(files) key=key_of let:item>
                    {
                        let path = item.path.clone();
                        let is_open = Memo::new(move |_| files.unfolded.with(|all| all.contains(&path)));
                        let is_folder = item.entry.kind == FileKind::Folder;
                        let entry = item.entry.clone();
                        let (path, depth) = (item.path.clone(), item.depth);
                        view! {
                            <Entry item=item by_touch=by_touch>
                                <div class="file-main" style=format!("--depth: {depth}")>
                                    {if is_folder {
                                        view! {
                                            <span class="file-twist" class:is-open=is_open aria-hidden="true"><Icon glyph=Glyph::Chevron /></span>
                                        }.into_any()
                                    } else {
                                        view! { <span class="file-no-twist"></span> }.into_any()
                                    }}
                                    <Picture kind=entry.kind />
                                    <Name path=path name=entry.name.clone() />
                                </div>
                                <span class="file-date">{date(entry.modified_ms, now)}</span>
                                <span class="file-size">{size(&entry)}</span>
                                <span class="file-kind">{kind(&entry)}</span>
                                <button type="button" class="file-more" tabindex="-1" aria-label=format!("More about {}", entry.name)>
                                    <Icon glyph=Glyph::More />
                                </button>
                            </Entry>
                        }
                    }
                </For>
                <FolderMore />
                <Nothing />
            </div>
        </div>
    }
}

#[component]
fn IconView(by_touch: RwSignal<bool>) -> impl IntoView {
    let files = use_files();
    view! {
        <div class="finder-scroll" data-into=move || files.here.get()>
            <div class="finder-view finder-icons" role="listbox" aria-multiselectable="true" aria-label="Contents of the folder" tabindex="0" aria-activedescendant=move || lead_id(files) aria-busy=move || files.busy.get().to_string()>
                <For each=move || shown_rows(files) key=key_of let:item>
                    {
                        let entry = item.entry.clone();
                        let path = item.path.clone();
                        let ending = extension(&entry.name).to_owned();
                        view! {
                            <Entry item=item by_touch=by_touch>
                                <span class="file-frame"><Picture kind=entry.kind ending=ending /></span>
                                <Name path=path name=entry.name />
                            </Entry>
                        }
                    }
                </For>
                <FolderMore />
                <Nothing />
            </div>
        </div>
    }
}

#[component]
fn ColumnView(by_touch: RwSignal<bool>) -> impl IntoView {
    let files = use_files();
    let place = NodeRef::<html::Div>::new();
    let chain = Memo::new(move |_| {
        let (Some(here), Some(root)) = (files.here.get(), files.root.get()) else {
            return Vec::new();
        };
        let start = if is_within(&here, &root) {
            root
        } else {
            here.clone()
        };
        let mut chain: Vec<_> = crumbs(&start, &here)
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        chain.extend(files.picked_folder());
        chain
    });
    let file = Memo::new(move |_| match &files.chosen()[..] {
        [item] if item.entry.kind != FileKind::Folder => Some(item.clone()),
        _ => None,
    });
    Effect::new(move || {
        chain.track();
        file.track();
        request_animation_frame(move || {
            if let Some(place) = place.try_get_untracked().flatten() {
                place.set_scroll_left(place.scroll_width());
            }
        });
    });
    view! {
        <div class="finder-view finder-columns" role="listbox" aria-multiselectable="true" aria-label="Folders side by side" tabindex="0" node_ref=place aria-activedescendant=move || lead_id(files)>
            <For each=move || chain.get() key=Clone::clone let:folder>
                <Column folder=folder chain=chain by_touch=by_touch />
            </For>
            {move || file.get().map(|item| view! { <Preview item=item /> })}
        </div>
    }
}

#[component]
fn Column(folder: String, chain: Memo<Vec<String>>, by_touch: RwSignal<bool>) -> impl IntoView {
    let files = use_files();
    if !untrack(|| files.listings.with(|all| all.contains_key(&folder))) {
        files.fetch_soon(folder.clone());
    }
    let own_limit = RwSignal::new(ROWS);
    let (is, path) = (folder.clone(), folder.clone());
    let is_here = Memo::new(move |_| files.here.with(|here| here.as_ref() == Some(&is)));
    // The keys can lead further down than what was shown.
    let limit = Signal::derive(move || {
        let reached = if is_here.get() { files.limit.get() } else { 0 };
        own_limit.get().max(reached)
    });
    let rows = Memo::new(move |_| {
        if is_here.get() {
            return files.rows.get();
        }
        files.listings.with(|all| {
            let entries = all.get(&path).map_or(&[][..], |listing| &listing.entries);
            let sorted = arrange(entries, "", files.hidden.get(), files.order.get());
            let items = sorted.into_iter().map(|entry| Item {
                path: join(&path, &entry.name),
                depth: 0,
                entry,
            });
            items.collect()
        })
    });
    let shown =
        move || rows.with(|rows| rows.iter().take(limit.get()).cloned().collect::<Vec<_>>());
    let opened = Memo::new(move |_| chain.with(|all| all.iter().cloned().collect::<HashSet<_>>()));
    let total = Signal::derive(move || rows.with(Vec::len));
    let more = Callback::new(move |()| own_limit.set(limit.get_untracked() + ROWS));
    view! {
        <div class="finder-column" role="group" aria-label=name_of(&folder).to_owned() data-into=folder.clone()>
            <For each=shown key=key_of let:item>
                {
                    let entry = item.entry.clone();
                    let (path, own) = (item.path.clone(), item.path.clone());
                    let is_open = Signal::derive(move || opened.with(|all| all.contains(&own)));
                    let is_folder = entry.kind == FileKind::Folder;
                    view! {
                        <Entry item=item by_touch=by_touch is_open=is_open>
                            <Picture kind=entry.kind />
                            <Name path=path name=entry.name />
                            {is_folder.then(|| view! { <Icon glyph=Glyph::Chevron /> })}
                        </Entry>
                    }
                }
            </For>
            <ShowMore total=total limit=limit more=more />
        </div>
    }
}

/// The last column: what is in the file that is selected.
#[component]
fn Preview(item: Item) -> impl IntoView {
    let files = use_files();
    let entry = item.entry;
    let facts = RwSignal::new(None);
    let path = item.path.clone();
    let kinds = format!("{} \u{b7} {}", kind(&entry), size(&entry));
    view! {
        <div class="finder-preview">
            <div class="finder-preview-body">
                {if entry.kind == FileKind::File {
                    // The arrow keys pass over many files.
                    view! { <Content path=item.path facts=facts wait=200 /> }.into_any()
                } else {
                    view! { <Picture kind=entry.kind /> }.into_any()
                }}
            </div>
            <h3>{entry.name}</h3>
            <p>{kinds}</p>
            <p>"Modified " {date(entry.modified_ms, now_ms())}</p>
            {(entry.kind == FileKind::File).then(|| view! {
                <button type="button" class="button" on:click=move |_| files.look(path.clone())>"Open"</button>
            })}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_without_their_ending() {
        let all = [stem("a.tar.gz"), stem(".env"), stem("\u{1f600}.x")];
        assert_eq!(all, [5, 4, 2]);
    }
}
