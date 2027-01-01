//! Page layout and everything that spans components.

use leptos::prelude::*;
use wasm_bindgen::JsCast;

use crate::btw::SideQuestions;
use crate::changes::DiffSection;
use crate::chat::ChatView;
use crate::connect::{ConnectScreen, SettingsDialog};
use crate::dom::{fragment, is_hidden, listen, media, now_ms, sleep, storage};
use crate::explorer::Explorer;
use crate::files::{FileSection, Files, FinderWindow};
use crate::fold::Folds;
use crate::header::Header;
use crate::keyrow::KeyRow;
use crate::left::LeftPanel;
use crate::mac::MacDialog;
use crate::opener::{self, CloneDialog, FolderNotice, OpenFolderDialog, Standing, standing};
use crate::panel::{Side, SidePanel};
use crate::picker::SessionsError;
use crate::previews::{Previews, PreviewsDialog};
use crate::route::{Route, token_from};
use crate::schedule::ScheduleDialog;
use crate::screen::ScreenLayer;
use crate::settings::Settings;
use crate::signin::{self, Link, ReplaceToken};
use crate::state::{Cockpit, Connection, Drawer, Gate};
use crate::tabs::shortcut;
use crate::terminal::{TerminalDrawer, is_toggle};
use crate::update::UpdateDialog;

const NARROW: &str = "(max-width: 800px)";

#[component]
pub fn App() -> impl IntoView {
    // Resolve the host alongside sign-in. Until then neither the form nor
    // the dashboard should show Mac controls or guess the daemon's name.
    let identified = RwSignal::new(false);
    wasm_bindgen_futures::spawn_local(async move {
        crate::host::select(crate::host::detect(&Settings::load()).await);
        identified.set(true);
    });
    let offered = RwSignal::new(None);
    let gate = RwSignal::new(Gate::SignIn);
    let sign_in = move |token| {
        let settings = Settings::load();
        signin::enter(Settings { token, ..settings }, gate);
    };
    match signin::follow("#/", offered) {
        Link::New(token) => sign_in(token),
        link => {
            signin::enter(Settings::load(), gate);
            if let Link::Spare(token) = link {
                signin::fall_back(token, gate);
            }
        }
    }
    listen(&window(), "hashchange", move |event| {
        let back_to = signin::place_before(event.unchecked_ref());
        match signin::follow(&back_to, offered) {
            Link::New(token) => sign_in(token),
            Link::Spare(token) => signin::fall_back(token, gate),
            Link::None | Link::Same | Link::Ask => {}
        }
    });
    let on_change = Callback::new(move |settings: Settings| {
        gate.set(if settings.token.is_empty() {
            Gate::SignIn
        } else {
            Gate::Ready
        });
    });
    let key_row = KeyRow::new();
    provide_context(key_row);
    fit_to_keyboard(key_row);
    key_row.quiet_fields();

    view! {
        {move || match if identified.get() { gate.get() } else { Gate::Entering } {
            Gate::Ready => view! { <crate::host::HostPage gate=gate on_change=on_change /> }.into_any(),
            Gate::Entering => view! {
                <main class="connect"><p class="muted" role="status">"Connecting\u{2026}"</p></main>
            }.into_any(),
            gate => view! { <ConnectScreen gate=gate on_change=on_change /> }.into_any(),
        }}
        <ReplaceToken offered=offered on_replaced=sign_in />
    }
}

/// What covers the bottom of the page.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Cover {
    Nothing,
    /// The slim shortcut panel iPadOS shows with a hardware keyboard, and its height.
    Panel(f64),
    /// An on-screen keyboard, and the height left above it.
    Keyboard(f64),
}

/// Zooming in shrinks the visual viewport as well, which `scale` undoes.
fn cover(layout: f64, visible: f64, scale: f64) -> Cover {
    let visible = visible * scale;
    match layout - visible {
        covered if covered > 120.0 => Cover::Keyboard(visible),
        covered if covered >= 8.0 => Cover::Panel(covered.ceil()),
        _ => Cover::Nothing,
    }
}

const PANEL_KEY: &str = "cockpit.keyboard-panel";

/// iOS lays the page out behind the keyboard and behind the shortcut panel of a hardware
/// keyboard. The page shrinks to the part above the former. The latter floats in the middle,
/// so only the composer and the terminal stay above it, and the columns beside them go on to
/// the bottom of the screen. The panel comes and goes with the focus, so its room, once needed, stays
/// reserved until an on-screen keyboard shows that the hardware one is gone, or until the
/// prompt box has the focus without a panel.
fn fit_to_keyboard(key_row: KeyRow) {
    let Some(viewport) = window().visual_viewport() else {
        return;
    };
    let Some(root) = document().document_element() else {
        return;
    };
    let root: web_sys::HtmlElement = root.unchecked_into();
    let touch = media("(any-pointer: coarse)");
    let stored = storage::get(PANEL_KEY).and_then(|v| v.parse().ok());
    let panel = StoredValue::new(stored.filter(|h| touch && (8.0..=120.0).contains(h)));
    let latest = StoredValue::new(0_u32);

    let measure = {
        let (root, viewport) = (root.clone(), viewport.clone());
        move || {
            cover(
                root.client_height().into(),
                viewport.height(),
                viewport.scale(),
            )
        }
    };
    let apply = {
        let viewport = viewport.clone();
        move |cover: Cover| {
            let (height, room) = match (cover, panel.get_value()) {
                (Cover::Keyboard(height), _) => (Some(format!("{height}px")), None),
                (_, Some(panel)) => (None, Some(format!("{panel}px"))),
                _ => (None, None),
            };
            let classes = root.class_list();
            let keyboard = matches!(cover, Cover::Keyboard(_));
            key_row.covered(keyboard);
            let _ = classes.toggle_with_force("has-keyboard", keyboard);
            let _ = classes.toggle_with_force("has-panel", room.is_some());
            let style = web_sys::HtmlElement::style(&root);
            for (name, value) in [("--page-height", &height), ("--panel-room", &room)] {
                let _ = match value {
                    Some(value) => style.set_property(name, value),
                    None => style.remove_property(name).map(drop),
                };
            }
            // The page itself never scrolls, but iOS moves it to what has the focus, though that
            // already is in view, and does not always bring it back.
            // Somebody who zoomed in is panning around; leave that alone.
            if viewport.scale() < 1.01 {
                window().scroll_to_with_x_and_y(0.0, 0.0);
            }
        }
    };
    apply(measure());

    let update = move |_| {
        let now = measure();
        apply(now);
        latest.update_value(|n| *n = n.wrapping_add(1));
        if !touch {
            return;
        }
        // A keyboard sliding in or out passes through every height, so only a size that
        // lasts counts as a panel, or as proof that there is none.
        let (id, measure, apply) = (latest.get_value(), measure.clone(), apply.clone());
        wasm_bindgen_futures::spawn_local(async move {
            sleep(400).await;
            if latest.get_value() != id {
                return;
            }
            let settled = measure();
            let room = match settled {
                Cover::Panel(height) => {
                    key_row.has_panel();
                    Some(height)
                }
                Cover::Keyboard(_) => None,
                // Without the focus the panel is only away. With it, there is none any more.
                Cover::Nothing if types_prompt() => None,
                Cover::Nothing => return,
            };
            if room != panel.get_value() {
                panel.set_value(room);
                storage::set(PANEL_KEY, &room.unwrap_or_default().to_string());
                apply(settled);
            }
        });
    };
    listen(&viewport, "resize", update.clone());
    listen(&viewport, "scroll", update.clone());
    listen(&window(), "scroll", update.clone());
    // No panel means no event of the viewport either.
    listen(&window(), "focusin", move |event| {
        if types_prompt() {
            update(event);
        }
    });
}

/// The space bar leads to the prompt box from anywhere on the page, except where it types or
/// has a job already: it presses a button that was reached with the Tab key, but not one that
/// was clicked and only still has the focus. Tells whether it did.
fn jump_to_prompt(event: &web_sys::KeyboardEvent, tabbed: bool) -> bool {
    let has_modifier = event.meta_key() || event.ctrl_key() || event.alt_key() || event.shift_key();
    if event.key() != " " || has_modifier || event.is_composing() || event.default_prevented() {
        return false;
    }
    let is_busy = document().active_element().is_some_and(|element| {
        let types = "input, textarea, select, audio, video, [contenteditable]";
        element.matches(types).unwrap_or_default()
            || tabbed && element.matches("button, a, summary").unwrap_or_default()
            || element
                .closest(".files, dialog, .mac-screen")
                .is_ok_and(|around| around.is_some())
    });
    let is_there = |selector| {
        document()
            .query_selector(selector)
            .is_ok_and(|e| e.is_some())
    };
    if is_busy || is_there("dialog[open], .mac-screen") {
        return false;
    }
    let field =
        document().query_selector(".stage:not([inert]) :is(.composer-box, .plan-input) textarea");
    let field = field.ok().flatten();
    let Some(field) = field.and_then(|f| f.dyn_into::<web_sys::HtmlTextAreaElement>().ok()) else {
        return false;
    };
    let end = field.value().encode_utf16().count() as u32;
    let _ = field.focus();
    let _ = field.set_selection_range(end, end);
    field.set_scroll_top(field.scroll_height());
    true
}

/// Command with a digit leads to the folder at that place of the list, and with W closes what
/// is in front: a dialog, the Finder, a file or a diff, else the folder on screen. Tells
/// whether the key is ours, even if there is nothing to do: the browser would close the page.
/// Control or Option with a digit does the same, as a browser or an iPad may keep Command for
/// itself. In a terminal, Option belongs to the program that runs there.
fn command_key(cockpit: Cockpit, files: Files, event: &web_sys::KeyboardEvent) -> bool {
    let held = [event.meta_key(), event.ctrl_key(), event.alt_key()];
    let is_plain = held.iter().filter(|held| **held).count() == 1 && !event.shift_key();
    let find = |selector| document().query_selector(selector).ok().flatten();
    if event.alt_key() && find(".xterm :focus").is_some() {
        return false;
    }
    if !is_plain || event.default_prevented() || find(".mac-screen").is_some() {
        return false;
    }
    let code = event.code();
    let key = event.key();
    // Some keyboards of tablets send no code.
    let digit = code
        .strip_prefix("Digit")
        .or(code.is_empty().then_some(&*key));
    let place = digit.and_then(|n| n.parse().ok());
    let is_close = event.meta_key() && key.eq_ignore_ascii_case("w");
    if !is_close && !matches!(place, Some(1..=9)) {
        return false;
    }
    if event.repeat() {
        return true;
    }
    let dialog = find("dialog[open]");
    if let Some(place) = place {
        let name = cockpit.folders.with_untracked(|folders| {
            let list = folders.value.as_deref().unwrap_or_default();
            list.get(place - 1_usize).map(|folder| folder.name.clone())
        });
        if let Some(name) = name.filter(|_| dialog.is_none()) {
            cockpit.open_folder(name);
        }
    } else if let Some(dialog) = dialog {
        dialog
            .unchecked_into::<web_sys::HtmlDialogElement>()
            .close();
    } else if files.has_focus() {
        files.close();
    } else if untrack(|| cockpit.changes.is_open()) {
        cockpit.changes.close();
    } else if cockpit.file_open.get_untracked() {
        files.close_alone();
    } else if let Some(name) = cockpit.route.with_untracked(|route| route.folder.clone()) {
        opener::close(cockpit, name);
    }
    true
}

fn types_prompt() -> bool {
    document().active_element().is_some_and(|field| {
        field
            .matches(".composer textarea, .btw textarea")
            .unwrap_or_default()
    })
}

#[component]
pub(crate) fn Dashboard(gate: RwSignal<Gate>, on_change: Callback<Settings>) -> impl IntoView {
    let cockpit = Cockpit::new(gate, Settings::load());
    provide_context(cockpit);
    cockpit.start();
    provide_context(Folds::load());
    provide_context(crate::library::Library::new());
    provide_context(crate::rewind::History::default());
    let side = Side::new(cockpit);
    provide_context(side);
    let files = Files::new(cockpit);
    provide_context(files);
    provide_context(Explorer::new(cockpit));
    provide_context(Previews::new());
    provide_context(crate::textsearch::TextSearch::new(cockpit));
    provide_context(crate::palette::Door::new());

    listen(&window(), "popstate", move |_| {
        let route = Route::parse(&fragment());
        if token_from(&fragment()).is_none()
            && cockpit.route.with_untracked(|current| *current != route)
        {
            cockpit.sidebar_open.set(false);
            cockpit.file_open.set(false);
            cockpit.brain.planning.set(false);
            cockpit.route.set(route);
        }
    });
    let tabbed = StoredValue::new(false);
    listen(&window(), "pointerdown", move |_| tabbed.set_value(false));
    listen(&window(), "keydown", move |event| {
        let event: web_sys::KeyboardEvent = event.unchecked_into();
        if event.key() == "Tab" {
            tabbed.set_value(true);
        }
        if is_toggle(&event) {
            event.prevent_default();
            cockpit.toggle_drawer();
        } else if let Some(shortcut) = shortcut(&event) {
            if cockpit.tabs.run(cockpit, shortcut) {
                event.prevent_default();
            }
        } else if command_key(cockpit, files, &event) || jump_to_prompt(&event, tabbed.get_value())
        {
            event.prevent_default();
        } else if event.key() == "Escape" && files.has_focus() {
            // Before anything behind that window. Nor does it close from elsewhere.
            if !event.is_composing() {
                files.escape();
            }
        } else if event.key() == "Escape" && cockpit.sidebar_open.get_untracked() {
            cockpit.sidebar_open.set(false);
        } else if event.key() == "Escape" && untrack(|| side.is_covering()) {
            side.close();
        } else if event.key() == "Escape" && untrack(|| cockpit.changes.is_open()) {
            cockpit.changes.close();
        } else if event.key() == "Escape" && cockpit.file_open.get_untracked() {
            files.close_alone();
        }
    });
    wasm_bindgen_futures::spawn_local(async move {
        loop {
            sleep(1_000).await;
            if cockpit.now.try_get_untracked().is_none() {
                break;
            }
            if !is_hidden() {
                cockpit.now.set(now_ms());
            }
        }
    });

    let narrow = RwSignal::new(media(NARROW));
    if let Ok(Some(query)) = window().match_media(NARROW) {
        listen(&query, "change", move |_| narrow.set(media(NARROW)));
    }
    if narrow.get_untracked() && cockpit.route.with_untracked(|route| route.folder.is_none()) {
        cockpit.sidebar_open.set(true);
    }
    let behind_sidebar = move || narrow.get() && cockpit.sidebar_open.get();
    let covered = move || behind_sidebar() || side.is_covering();

    let settings_open = RwSignal::new(false);
    let session = Memo::new(move |_| {
        cockpit
            .route
            .with(|r| Some((r.folder.clone()?, r.session.clone()?)))
    });
    let is_open = Memo::new(move |_| standing(cockpit) == Standing::Open);
    let planning = Memo::new(move |_| cockpit.planning() && is_open.get());
    Effect::new(move || {
        if planning.get() {
            side.btw.close(None);
        }
    });
    let no_folders = move || {
        cockpit
            .folders
            .with(|folders| folders.value.as_ref().is_some_and(Vec::is_empty))
    };
    let has_folder = Memo::new(move |_| cockpit.route.with(|route| route.folder.is_some()));
    let unreachable = move || {
        cockpit.connection.get() == Connection::Offline
            && cockpit.folders.with(|folders| folders.value.is_none())
    };
    let sessions_error = move || {
        cockpit
            .sessions
            .with(|sessions| sessions.error.clone().filter(|_| sessions.value.is_none()))
    };

    view! {
        <div class="app" class:wrap-code=cockpit.wrap_code inert=move || cockpit.mac.screen_open.get() class:has-sidebar=move || cockpit.sidebar_open.get() class:has-side=move || side.is_open()>
            <Header />
            <crate::interrupted::InterruptedChats />
            <div class="body">
                <LeftPanel on_settings=move |()| settings_open.set(true) />
                <div class="scrim" on:click=move |_| cockpit.sidebar_open.set(false)></div>
                <main
                    class="stage"
                    inert=move || {
                        covered() || cockpit.file_open.get() || cockpit.changes.is_open()
                    }
                >
                    <Show
                        when=move || has_folder.get()
                        fallback=move || view! {
                            <div class="empty is-page">
                                {move || if unreachable() {
                                    view! {
                                        <h2>{format!("{} is not answering", crate::host::current().subject)}</h2>
                                        <p>{if crate::host::is_mac() {
                                            "Check that it is awake, that cockpit is running and that Tailscale is connected. This page keeps trying."
                                        } else {
                                            "Check that cockpit is running and Tailscale is connected. This page keeps trying."
                                        }}</p>
                                        <crate::host::PeerLink />
                                        <button type="button" class="button" on:click=move |_| settings_open.set(true)>"Connection settings"</button>
                                    }.into_any()
                                } else if no_folders() {
                                    view! {
                                        <h2>"Open a folder to start"</h2>
                                        <p>{format!("Choose a project folder on {}. Its chats with Claude and Codex appear here, also those from the terminal and your editor.", crate::host::current().yours)}</p>
                                        <button type="button" class="button is-primary" on:click=move |_| cockpit.opener.show()>"Open folder\u{2026}"</button>
                                    }.into_any()
                                } else {
                                    view! {
                                        <h2>"Choose a folder"</h2>
                                        <p>"Its most recent chat opens, ready to continue."</p>
                                        <button type="button" class="button only-narrow" on:click=move |_| cockpit.sidebar_open.set(true)>"Show folders"</button>
                                    }.into_any()
                                }}
                            </div>
                        }
                    >
                        <Show when=move || is_open.get()><SessionsError /></Show>
                        {move || if planning.get() {
                            view!{ <crate::planning::PlanningPage /> }.into_any()
                        } else {
                            match session.get() {
                                _ if !is_open.get() => view! { <FolderNotice /> }.into_any(),
                                Some((folder, session)) => view! { <ChatView folder=folder session=session /> }.into_any(),
                                None => view! {
                                    <div class="empty is-page">
                                        {move || sessions_error().map(|error| view! {
                                            <h2>"The chats could not be loaded"</h2>
                                            <p>{error}</p>
                                            <button type="button" class="button" on:click=move |_| cockpit.load_sessions()>"Try again"</button>
                                        })}
                                    </div>
                                }.into_any(),
                            }
                        }}
                    </Show>
                    <Show when=move || cockpit.drawer.get() != Drawer::Closed>
                        <TerminalDrawer />
                    </Show>
                </main>
                <Show when=move || cockpit.file_open.get()>
                    <FileSection covered=Signal::derive(covered) />
                </Show>
                <Show when=move || cockpit.changes.is_open()>
                    <DiffSection covered=Signal::derive(covered) />
                </Show>
                <div class="scrim side-scrim" on:click=move |_| side.dismiss()></div>
                <SidePanel />
                <SideQuestions />
                <Show when=move || files.is_open()>
                    <FinderWindow covered=Signal::derive(covered) />
                </Show>
            </div>
            <SettingsDialog open=settings_open on_change=on_change />
            <OpenFolderDialog />
            <CloneDialog />
            <MacDialog />
            <crate::library::Dialog />
            <crate::brain::CopiesLeft />
            <crate::rewind::Dialog />
            <crate::palette::Palette />
            <crate::away::AwaySummary />
            <PreviewsDialog />
            {crate::host::is_mac().then(|| view! { <UpdateDialog /> })}
            <ScheduleDialog />
        </div>
        <Show when=move || crate::host::is_mac() && cockpit.mac.screen_open.get()>
            <ScreenLayer />
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_height() {
        assert_eq!(cover(746.0, 746.0, 1.0), Cover::Nothing);
        // The bar above a hardware keyboard is no keyboard.
        assert_eq!(cover(746.0, 691.0, 1.0), Cover::Panel(55.0));
        assert_eq!(cover(746.0, 326.0, 1.0), Cover::Keyboard(326.0));
        // Zoomed in, without and with a keyboard.
        assert_eq!(cover(746.0, 373.0, 2.0), Cover::Nothing);
        assert_eq!(cover(746.0, 163.0, 2.0), Cover::Keyboard(326.0));
    }
}
