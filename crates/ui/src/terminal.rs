//! The terminal drawer. No shell is started until it is opened.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{TerminalControl, TerminalEvent, TerminalInfo};
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;

use crate::api::{Link, LinkEvent};
use crate::dom::{
    idle, listen, load_script, media, on_resize, on_wake, page_origin, sleep, storage,
};
use crate::icons::{Glyph, Icon};
use crate::keyrow::{KeyRow, KeyRowButton};
use crate::route::encode;
use crate::settings::Settings;
use crate::state::{Drawer, use_cockpit};
use crate::terminals::TerminalList;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = Terminal)]
    type XTerm;
    #[wasm_bindgen(constructor, js_class = "Terminal")]
    fn new(options: &JsValue) -> XTerm;
    #[wasm_bindgen(method)]
    fn open(this: &XTerm, parent: &HtmlElement);
    #[wasm_bindgen(method, catch)]
    fn write(this: &XTerm, data: &js_sys::Uint8Array) -> Result<(), JsValue>;
    /// Calls `parsed` once `data` has taken effect.
    #[wasm_bindgen(method, catch, js_name = write)]
    fn write_then(this: &XTerm, data: &js_sys::Uint8Array, parsed: &JsValue)
    -> Result<(), JsValue>;
    #[wasm_bindgen(method)]
    fn focus(this: &XTerm);
    #[wasm_bindgen(method)]
    fn dispose(this: &XTerm);
    #[wasm_bindgen(method, js_name = loadAddon)]
    fn load_addon(this: &XTerm, addon: &Fitter);
    #[wasm_bindgen(method, js_name = onData)]
    fn on_data(this: &XTerm, handler: &Closure<dyn FnMut(String)>);
    #[wasm_bindgen(method, js_name = onBinary)]
    fn on_binary(this: &XTerm, handler: &Closure<dyn FnMut(String)>);
    #[wasm_bindgen(method, js_name = onResize)]
    fn on_resize(this: &XTerm, handler: &Closure<dyn FnMut(Size)>);
    #[wasm_bindgen(method, js_name = attachCustomKeyEventHandler)]
    fn attach_key_handler(
        this: &XTerm,
        handler: &Closure<dyn FnMut(web_sys::KeyboardEvent) -> bool>,
    );
    #[wasm_bindgen(method, getter)]
    fn cols(this: &XTerm) -> u16;
    #[wasm_bindgen(method, getter)]
    fn rows(this: &XTerm) -> u16;
    #[wasm_bindgen(method, getter)]
    fn options(this: &XTerm) -> JsValue;
    #[wasm_bindgen(method, getter)]
    fn modes(this: &XTerm) -> Modes;

    type Modes;
    #[wasm_bindgen(method, getter, js_name = applicationCursorKeysMode)]
    fn application_cursor(this: &Modes) -> bool;

    type Size;
    #[wasm_bindgen(method, getter, js_name = cols)]
    fn size_cols(this: &Size) -> u16;
    #[wasm_bindgen(method, getter, js_name = rows)]
    fn size_rows(this: &Size) -> u16;

    #[wasm_bindgen(js_namespace = FitAddon, js_name = FitAddon)]
    type Fitter;
    #[wasm_bindgen(constructor, js_namespace = FitAddon, js_class = "FitAddon")]
    fn new() -> Fitter;
    #[wasm_bindgen(method, js_class = "FitAddon")]
    fn fit(this: &Fitter);
}

const HEIGHT_KEY: &str = "cockpit.terminal-height";
const DARK: &str = "(prefers-color-scheme: dark)";
const MIN_HEIGHT: i32 = 140;
const PRELOAD_AFTER_MS: u32 = 3_000;
/// Resets a terminal. Unlike `reset()` it takes its turn behind output still being parsed.
const RESET: &[u8] = b"\x1bc";

async fn load_xterm() -> Result<(), ()> {
    load_script("vendor/xterm.js", "Terminal").await?;
    load_script("vendor/addon-fit.js", "FitAddon").await
}

/// Fetches xterm.js ahead of its first use: the sign-in that guards the page's files may
/// have expired by then. A failure is left for the drawer to report.
pub async fn preload() {
    sleep(PRELOAD_AFTER_MS).await;
    idle().await;
    let _ = load_xterm().await;
}

fn theme(dark: bool) -> JsValue {
    // Background, foreground, cursor, selection, then the 16 ANSI colours.
    const NAMES: [&str; 20] = [
        "background",
        "foreground",
        "cursor",
        "selectionBackground",
        "black",
        "red",
        "green",
        "yellow",
        "blue",
        "magenta",
        "cyan",
        "white",
        "brightBlack",
        "brightRed",
        "brightGreen",
        "brightYellow",
        "brightBlue",
        "brightMagenta",
        "brightCyan",
        "brightWhite",
    ];
    const LIGHT_COLORS: [&str; 20] = [
        "#ffffff", "#1c1c1c", "#1c1c1c", "#d9d9d9", "#1c1c1c", "#b3261e", "#1a7037", "#8a5a00",
        "#0a56b5", "#94407c", "#0b6a74", "#636363", "#6f6f6f", "#c9372c", "#22803f", "#96660a",
        "#1f6bc9", "#a6518e", "#147c86", "#3d3d3d",
    ];
    const DARK_COLORS: [&str; 20] = [
        "#1a1a1a", "#e4e4e4", "#e4e4e4", "#474747", "#313131", "#f58d84", "#7fd19a", "#e3b15f",
        "#80b8ff", "#d99ac4", "#7cc9d2", "#cccccc", "#8c8c8c", "#f9aaa3", "#a0dfb4", "#eec684",
        "#a5ccff", "#e6b3d5", "#9cd8df", "#ffffff",
    ];
    let colors = if dark { DARK_COLORS } else { LIGHT_COLORS };
    object(
        &NAMES
            .iter()
            .zip(colors)
            .map(|(name, color)| (*name, color.into()))
            .collect::<Vec<_>>(),
    )
}

fn object(fields: &[(&str, JsValue)]) -> JsValue {
    let object = js_sys::Object::new();
    for (name, value) in fields {
        let _ = js_sys::Reflect::set(&object, &(*name).into(), value);
    }
    object.into()
}

/// The control character for `typed`, as Ctrl plus that key would send it.
fn with_ctrl(typed: &str) -> Option<u8> {
    let mut chars = typed.chars();
    match (chars.next()?, chars.next()) {
        (c @ ('a'..='z' | 'A'..='Z' | '@' | '['..='_'), None) => Some(c as u8 & 0x1f),
        (' ', None) => Some(0),
        ('?', None) => Some(0x7f),
        _ => None,
    }
}

fn arrow(key: char, application: bool) -> [u8; 3] {
    [0x1b, if application { b'O' } else { b'[' }, key as u8]
}

/// Whether xterm produced this by itself, in answer to a query in the output. Only asked
/// while a replay is parsed, so catching a rare key such as Shift+F3 does no harm.
fn is_reply(text: &str) -> bool {
    if let Some(rest) = text.strip_prefix("\x1b[") {
        // Positions, attributes and modes, then window reports and focus changes.
        rest.starts_with(['?', '>', '='])
            || rest.ends_with(['c', 'n', 'R', 'y', 't'])
            || rest == "I"
            || rest == "O"
    } else {
        // Settings and colours. Alt+P and Alt+] are these prefixes alone.
        text.len() > 2 && (text.starts_with("\x1bP") || text.starts_with("\x1b]"))
    }
}

/// The terminal to return to after a reload. iPadOS discards apps in the background along
/// with their session storage, hence local storage.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Saved {
    id: String,
    folder: Option<String>,
    /// Whether the drawer was open.
    open: bool,
}

impl Saved {
    fn key(settings: &Settings) -> String {
        format!("cockpit.terminal:{}", settings.origin(&page_origin()))
    }

    fn load(settings: &Settings) -> Option<Self> {
        serde_json::from_str(&storage::get(&Self::key(settings))?).ok()
    }

    fn store(&self, settings: &Settings) {
        if let Ok(json) = serde_json::to_string(self) {
            storage::set(&Self::key(settings), &json);
        }
    }

    /// Forgets terminal `id`, but not one that another tab has opened since.
    fn forget(settings: &Settings, id: &str) {
        if Self::load(settings).is_some_and(|saved| saved.id == id) {
            storage::set(&Self::key(settings), "");
        }
    }
}

pub fn drawer_at_start(settings: &Settings) -> Drawer {
    match Saved::load(settings) {
        Some(Saved { open: true, .. }) => Drawer::Open,
        Some(_) => Drawer::Minimised,
        None => Drawer::Closed,
    }
}

/// What a link's events need to know, also after the drawer has gone.
#[derive(Default)]
struct Session {
    /// The daemon's id of the terminal, once there is one.
    id: RefCell<Option<String>>,
    /// The shell is to be ended. The link lives on until the daemon has heard that.
    ending: Cell<bool>,
    /// Counts replays announced by the daemon, and the last one that xterm has parsed.
    replays: Cell<u32>,
    parsed: Cell<u32>,
    /// The next output is a replay.
    replay_next: Cell<bool>,
}

impl Session {
    fn path(&self, cols: u16, rows: u16) -> Option<String> {
        let id = self.id.borrow();
        let id = encode(id.as_deref()?);
        Some(format!("/ws/terminal?id={id}&cols={cols}&rows={rows}"))
    }

    /// Handles the events of a link whose shell is to be ended.
    fn finish(&self, link: &Link, settings: &Settings, event: LinkEvent) {
        match event {
            LinkEvent::Open | LinkEvent::Binary(_) => {}
            LinkEvent::Text(text) => match serde_json::from_str(&text) {
                Ok(TerminalEvent::Attached { id }) => {
                    self.id.replace(Some(id));
                    send_control(link, &TerminalControl::Close);
                }
                Ok(_) => link.close(),
                Err(_) => {}
            },
            LinkEvent::Down { .. } => match self.path(80, 24) {
                Some(path) => link.retarget(settings, &path),
                None => link.close(),
            },
        }
    }
}

struct Shell {
    session: Rc<Session>,
    term: XTerm,
    fit: Fitter,
    link: RefCell<Option<Link>>,
    ctrl: RwSignal<bool>,
    handlers: RefCell<Vec<Box<dyn std::any::Any>>>,
}

impl Shell {
    fn send(&self, bytes: &[u8]) {
        if let Some(link) = &*self.link.borrow() {
            link.send_bytes(bytes);
        }
    }

    /// Shows output. The first after an `Attached` event replaces what is on screen.
    fn print(&self, bytes: &js_sys::Uint8Array) {
        // xterm refuses data only when flooded far beyond what it can show.
        if !self.session.replay_next.take() {
            let _ = self.term.write(bytes);
            return;
        }
        let session = self.session.clone();
        let replay = session.replays.get();
        let parsed = Closure::once_into_js(move || session.parsed.set(replay));
        let _ = self.term.write(&RESET.into());
        let _ = self.term.write_then(bytes, &parsed);
    }

    /// Ends the shell for good, now or as soon as the daemon can be reached again.
    fn end(&self) {
        self.session.ending.set(true);
        if let Some(link) = self.link.take() {
            send_control(&link, &TerminalControl::Close);
        }
    }

    fn type_text(&self, text: &str) {
        // The programs that asked are long past waiting for an answer.
        if self.session.parsed.get() != self.session.replays.get() && is_reply(text) {
            return;
        }
        if self.ctrl.get_untracked() {
            self.ctrl.set(false);
            if let Some(byte) = with_ctrl(text) {
                return self.send(&[byte]);
            }
        }
        self.send(text.as_bytes());
    }

    fn set_theme(&self, dark: bool) {
        let _ = js_sys::Reflect::set(&self.term.options(), &"theme".into(), &theme(dark));
    }

    fn close(&self) {
        if let Some(link) = self.link.take() {
            link.close();
        }
        self.term.dispose();
        self.handlers.borrow_mut().clear();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Starting,
    Running,
    Reconnecting,
    /// Another device or tab has the terminal now.
    Replaced,
    Ended(String),
    /// xterm.js could not be fetched.
    NotLoaded,
}

/// Where the current shell was started; changing it starts another one, or returns to the
/// one in `resume`.
#[derive(Clone, PartialEq)]
struct Place {
    folder: Option<String>,
    resume: Option<String>,
    generation: u32,
}

#[component]
pub fn TerminalDrawer() -> impl IntoView {
    let cockpit = use_cockpit();
    let current = move || cockpit.route.with(|route| route.folder.clone());
    let saved = cockpit.settings.with_value(Saved::load);
    let place = RwSignal::new(Place {
        folder: match &saved {
            Some(saved) => saved.folder.clone(),
            None => untrack(current),
        },
        resume: saved.map(|saved| saved.id),
        generation: 0,
    });
    let state = RwSignal::new(State::Starting);
    let ctrl = RwSignal::new(false);
    let shell = StoredValue::new_local(None::<Rc<Shell>>);
    let switch = move |folder: Option<String>, resume: Option<String>| {
        place.update(|place| {
            *place = Place {
                folder,
                resume,
                generation: place.generation + 1,
            }
        });
    };
    let terminal_id = move || {
        shell.with_value(|shell| match shell {
            Some(shell) => shell.session.id.borrow().clone(),
            None => place.with_untracked(|place| place.resume.clone()),
        })
    };
    let on_screen = Signal::derive(move || match state.get() {
        State::Starting | State::Running | State::Reconnecting => terminal_id(),
        _ => None,
    });
    // Only what the user asks for ends a shell. Anything else that takes this component
    // away, such as a reload, leaves it running.
    let end_shell = move || {
        if state.get_untracked() == State::Replaced {
            return;
        }
        shell.with_value(|shell| {
            if let Some(shell) = shell {
                if let Some(id) = &*shell.session.id.borrow() {
                    cockpit
                        .settings
                        .with_value(|settings| Saved::forget(settings, id));
                }
                shell.end();
            }
        });
    };
    let restart = move |folder: Option<String>| {
        // Without a shell on screen, xterm.js failed to load and the old one still waits.
        let waiting = shell.with_value(Option::is_none);
        let resume = terminal_id().filter(|_| waiting);
        end_shell();
        switch(folder, resume);
    };
    Effect::new(move || {
        let open = cockpit.drawer.get() == Drawer::Open;
        cockpit.settings.with_value(|settings| {
            if let Some(saved) = Saved::load(settings).filter(|saved| saved.open != open) {
                Saved { open, ..saved }.store(settings);
            }
        });
    });

    let height = RwSignal::new(
        storage::get(HEIGHT_KEY)
            .and_then(|h| h.parse().ok())
            .unwrap_or(300),
    );
    let drawer = NodeRef::<html::Section>::new();
    let set_height = move |wanted: i32| {
        let stage = drawer
            .get_untracked()
            .and_then(|d| d.parent_element())
            .map_or(600, |p| p.client_height());
        height.set(wanted.clamp(MIN_HEIGHT, (stage - 180).max(MIN_HEIGHT)));
    };
    let save_height = move || storage::set(HEIGHT_KEY, &height.get_untracked().to_string());
    let drag = StoredValue::new(None::<(i32, i32)>);
    let on_grab = move |event: ev::PointerEvent| {
        event.prevent_default();
        let _ = event_target::<HtmlElement>(&event).set_pointer_capture(event.pointer_id());
        let shown = drawer
            .get_untracked()
            .map_or(300, |drawer| drawer.offset_height());
        drag.set_value(Some((event.client_y(), shown)));
    };
    let on_drag = move |event: ev::PointerEvent| {
        if let Some((from, start)) = drag.get_value() {
            set_height(start + from - event.client_y());
        }
    };
    let on_drop = move |_| {
        if drag.get_value().is_some() {
            drag.set_value(None);
            save_height();
        }
    };
    let on_resize_key = move |event: ev::KeyboardEvent| {
        let step = match event.key().as_str() {
            "ArrowUp" => 24,
            "ArrowDown" => -24,
            _ => return,
        };
        event.prevent_default();
        set_height(height.get_untracked() + step);
        save_height();
    };

    let with_shell = move |f: &dyn Fn(&Shell)| {
        shell.with_value(|shell| {
            if let Some(shell) = shell {
                f(shell);
                shell.term.focus();
            }
        });
    };
    let key = move |label: &'static str, name: &'static str, bytes: &'static [u8]| {
        // Keeping the focus where it is keeps the on-screen keyboard open.
        view! {
            <button type="button" aria-label=name on:pointerdown=|e| e.prevent_default() on:click=move |_| with_shell(&|s| s.send(bytes))>
                {label}
            </button>
        }
    };
    let arrow_key = move |label: &'static str, name: &'static str, code: char| {
        view! {
            <button type="button" aria-label=name on:pointerdown=|e| e.prevent_default()
                on:click=move |_| with_shell(&|s| s.send(&arrow(code, s.term.modes().application_cursor())))
            >
                {label}
            </button>
        }
    };
    let key_row = expect_context::<KeyRow>();
    let elsewhere =
        move || current().is_some_and(|folder| place.with(|p| p.folder.as_ref() != Some(&folder)));

    view! {
        <section
            class="drawer"
            aria-label="Terminal"
            node_ref=drawer
            hidden=move || cockpit.drawer.get() != Drawer::Open
            style:height=move || format!("{}px", height.get())
        >
            <div
                class="grip"
                role="separator"
                aria-orientation="horizontal"
                aria-label="Resize terminal"
                aria-valuenow=move || height.get()
                aria-valuemin=MIN_HEIGHT
                tabindex="0"
                on:pointerdown=on_grab
                on:pointermove=on_drag
                on:pointerup=on_drop
                on:pointercancel=on_drop
                on:keydown=on_resize_key
            ></div>
            <div class="drawer-bar">
                <h2>"Terminal"</h2>
                <span class="drawer-place">{move || place.with(|p| p.folder.clone()).unwrap_or_else(|| "All projects".into())}</span>
                <Show when=elsewhere>
                    <button type="button" class="button is-small" on:click=move |_| restart(current())
                        title="Ends this shell and starts one in the selected folder"
                    >
                        "Open in " {current}
                    </button>
                </Show>
                <span class="spacer"></span>
                <TerminalList current=on_screen on_open=move |t: TerminalInfo| switch(t.folder, Some(t.id)) />
                <KeyRowButton ctrl=ctrl />
                <button type="button" class="icon-button" aria-label="Minimise terminal" title="Minimise, keeps the shell running"
                    on:click=move |_| cockpit.drawer.set(Drawer::Minimised)
                >
                    <Icon glyph=Glyph::Minus />
                </button>
                <button type="button" class="icon-button" aria-label="Close terminal" title="Close and end the shell"
                    on:click=move |_| {
                        end_shell();
                        cockpit.drawer.set(Drawer::Closed);
                    }
                >
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <div class="screen-wrap">
                {move || view! { <Screen place=place.get() state=state ctrl=ctrl shell=shell /> }}
                {move || match state.get() {
                    State::Ended(reason) => view! {
                        <div class="ended" role="status">
                            <span>{reason}</span>
                            <button type="button" class="button is-primary" on:click=move |_| restart(place.get_untracked().folder)>
                                <Icon glyph=Glyph::Restart /> "Restart"
                            </button>
                        </div>
                    }.into_any(),
                    State::Reconnecting => view! {
                        <div class="ended" role="status">
                            <span>"The connection was lost. The shell keeps running while this page reconnects."</span>
                        </div>
                    }.into_any(),
                    State::Replaced => view! {
                        <div class="ended" role="status">
                            <span>"This terminal was opened on another device or in another tab."</span>
                            <button type="button" class="button is-primary" on:click=move |_| switch(place.get_untracked().folder, terminal_id())>
                                "Use it here"
                            </button>
                        </div>
                    }.into_any(),
                    State::NotLoaded => view! {
                        <div class="ended" role="status">
                            <span>"The terminal could not be loaded. Your sign-in may have expired: reload the page to sign in again."</span>
                            <button type="button" class="button" on:click=move |_| restart(place.get_untracked().folder)>
                                "Try again"
                            </button>
                            <button type="button" class="button is-primary" on:click=|_| { let _ = window().location().reload(); }>
                                <Icon glyph=Glyph::Restart /> "Reload page"
                            </button>
                        </div>
                    }.into_any(),
                    State::Starting | State::Running => ().into_any(),
                }}
            </div>
            <div class="keys" role="toolbar" aria-label="Terminal keys" hidden=move || !key_row.is_shown()>
                {key("Esc", "Escape", b"\x1b")}
                {key("Tab", "Tab", b"\t")}
                <button type="button" aria-label="Control" aria-pressed=move || ctrl.get().to_string()
                    on:pointerdown=|e| e.prevent_default()
                    on:click=move |_| { ctrl.update(|on| *on = !*on); with_shell(&|_| ()); }
                >
                    "Ctrl"
                </button>
                {arrow_key("\u{2190}", "Left", 'D')}
                {arrow_key("\u{2193}", "Down", 'B')}
                {arrow_key("\u{2191}", "Up", 'A')}
                {arrow_key("\u{2192}", "Right", 'C')}
            </div>
        </section>
    }
}

#[component]
fn Screen(
    place: Place,
    state: RwSignal<State>,
    ctrl: RwSignal<bool>,
    shell: StoredValue<Option<Rc<Shell>>, LocalStorage>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let host = NodeRef::<html::Div>::new();
    let alive = StoredValue::new(());
    let loaded = RwSignal::new(false);
    let started = StoredValue::new(false);
    state.set(State::Starting);
    ctrl.set(false);

    spawn_local(async move {
        let result = load_xterm().await;
        if alive.try_get_value().is_none() {
            return;
        }
        match result {
            Ok(()) => loaded.set(true),
            Err(()) => state.set(State::NotLoaded),
        }
    });

    on_cleanup(move || {
        let _ = cockpit.terminal.try_set_value(None);
    });

    let settings = cockpit.settings.get_value();
    Effect::new(move || {
        let Some(host) = host.get() else { return };
        if !loaded.get() || started.get_value() {
            return;
        }
        // Hidden after a reload: there is no size to give the shell yet.
        if cockpit.drawer.get() != Drawer::Open {
            return;
        }
        started.set_value(true);
        let new = Rc::new(start(&host, ctrl));
        wire(&new);
        shell.set_value(Some(new.clone()));

        let session = new.session.clone();
        session.id.replace(place.resume.clone());
        let (cols, rows) = (new.term.cols(), new.term.rows());
        let mut path = format!("/ws/terminal?cols={cols}&rows={rows}");
        if let Some(folder) = &place.folder {
            path += &format!("&folder={}", encode(folder));
        }
        let path = session.path(cols, rows).unwrap_or(path);
        let folder = place.folder.clone();
        let output = Rc::downgrade(&new);
        let daemon = settings.clone();
        let link = Link::open(&settings, &path, true, move |link, event| {
            if session.ending.get() {
                return session.finish(link, &daemon, event);
            }
            let Some(shell) = output.upgrade() else {
                return;
            };
            let end = |reason: String| {
                link.close();
                cockpit.terminal.set_value(None);
                if let Some(id) = &*session.id.borrow() {
                    Saved::forget(&daemon, id);
                }
                state.set(State::Ended(reason));
            };
            match event {
                LinkEvent::Open => send_size(link, shell.term.cols(), shell.term.rows()),
                LinkEvent::Binary(bytes) => shell.print(&bytes),
                LinkEvent::Text(text) => match serde_json::from_str(&text) {
                    Ok(TerminalEvent::Attached { id }) => {
                        session.replays.set(session.replays.get() + 1);
                        session.replay_next.set(true);
                        let folder = folder.clone();
                        let open = cockpit.drawer.get_untracked() == Drawer::Open;
                        session.id.replace(Some(id.clone()));
                        Saved { id, folder, open }.store(&daemon);
                        cockpit.terminal.set_value(Some(link.clone()));
                        state.set(State::Running);
                    }
                    Ok(TerminalEvent::Exit { code: Some(code) }) if code != 0 => {
                        end(format!("The shell exited with code {code}."));
                    }
                    Ok(TerminalEvent::Exit { .. }) => end("The shell exited.".into()),
                    Ok(TerminalEvent::Unknown) => {
                        end("That shell is no longer running. Restart opens a new one.".into());
                    }
                    Ok(TerminalEvent::Replaced) => {
                        link.close();
                        cockpit.terminal.set_value(None);
                        state.set(State::Replaced);
                    }
                    Ok(TerminalEvent::Error { message }) => end(message),
                    Err(_) => {}
                },
                // Tries again by itself, but only to return to a shell known to exist.
                LinkEvent::Down { .. } => {
                    match session.path(shell.term.cols(), shell.term.rows()) {
                        Some(path) => {
                            link.retarget(&daemon, &path);
                            state.set(State::Reconnecting);
                        }
                        None => end("The Mac did not open a shell.".into()),
                    }
                }
            }
        });
        new.link.replace(Some(link));
        new.term.focus();
    });

    Effect::new(move || {
        if let Some(host) = host.get() {
            let element = host.clone();
            on_resize(&[&element], move || {
                shell.with_value(|shell| {
                    // A minimised drawer has no size; the shell keeps its last one.
                    if let Some(shell) = shell.as_ref().filter(|_| host.client_height() > 0) {
                        shell.fit.fit();
                    }
                });
            });
        }
    });
    Effect::new(move |was: Option<Drawer>| {
        let now = cockpit.drawer.get();
        if now == Drawer::Open && was == Some(Drawer::Minimised) {
            shell.with_value(|shell| {
                if let Some(shell) = shell {
                    shell.term.focus();
                }
            });
        }
        now
    });
    on_wake(move |force| {
        let link = shell.with_value(|shell| {
            let shell = shell.as_ref()?;
            shell.session.id.borrow().as_ref()?;
            shell.link.borrow().clone()
        });
        if let Some(link) = link {
            link.kick(force);
        }
    });
    if let Ok(Some(scheme)) = window().match_media(DARK) {
        listen(&scheme, "change", move |_| {
            shell.with_value(|shell| {
                if let Some(shell) = shell {
                    shell.set_theme(media(DARK));
                }
            });
        });
    }
    on_cleanup(move || {
        let old = shell.try_update_value(Option::take).flatten();
        if let Some(old) = old {
            old.close();
        }
    });

    view! { <div class="screen" node_ref=host></div> }
}

fn start(host: &HtmlElement, ctrl: RwSignal<bool>) -> Shell {
    let term = XTerm::new(&object(&[
        ("theme", theme(media(DARK))),
        (
            "fontFamily",
            "ui-monospace, SFMono-Regular, Menlo, Consolas, monospace".into(),
        ),
        ("fontSize", 12.5.into()),
        ("lineHeight", 1.25.into()),
        (
            "cursorBlink",
            (!media("(prefers-reduced-motion: reduce)")).into(),
        ),
        ("scrollback", 5_000.into()),
        ("macOptionIsMeta", true.into()),
    ]));
    let fit = Fitter::new();
    term.load_addon(&fit);
    term.open(host);
    fit.fit();
    Shell {
        session: Rc::default(),
        term,
        fit,
        link: RefCell::new(None),
        ctrl,
        handlers: RefCell::default(),
    }
}

/// Connects xterm's callbacks. They hold weak references, as the shell owns them.
fn wire(shell: &Rc<Shell>) {
    let held = Rc::downgrade(shell);
    let on_data = Closure::<dyn FnMut(String)>::new(move |text: String| {
        if let Some(shell) = held.upgrade() {
            shell.type_text(&text);
        }
    });
    shell.term.on_data(&on_data);

    // Mouse reports in legacy encodings: one byte per UTF-16 unit.
    let held = Rc::downgrade(shell);
    let on_binary = Closure::<dyn FnMut(String)>::new(move |text: String| {
        if let Some(shell) = held.upgrade() {
            shell.send(&text.chars().map(|c| c as u8).collect::<Vec<_>>());
        }
    });
    shell.term.on_binary(&on_binary);

    let held = Rc::downgrade(shell);
    let on_size = Closure::<dyn FnMut(Size)>::new(move |size: Size| {
        if let Some(shell) = held.upgrade()
            && let Some(link) = &*shell.link.borrow()
        {
            send_size(link, size.size_cols(), size.size_rows());
        }
    });
    shell.term.on_resize(&on_size);

    // Ctrl+` belongs to the page: it is the way out of the terminal by keyboard.
    let on_key = Closure::<dyn FnMut(web_sys::KeyboardEvent) -> bool>::new(
        |event: web_sys::KeyboardEvent| !is_toggle(&event),
    );
    shell.term.attach_key_handler(&on_key);
    shell.handlers.replace(vec![
        Box::new(on_data),
        Box::new(on_binary),
        Box::new(on_size),
        Box::new(on_key),
    ]);
}

pub fn is_toggle(event: &web_sys::KeyboardEvent) -> bool {
    event.ctrl_key() && event.code() == "Backquote"
}

fn send_size(link: &Link, cols: u16, rows: u16) {
    send_control(link, &TerminalControl::Resize { cols, rows });
}

fn send_control(link: &Link, control: &TerminalControl) {
    if let Ok(json) = serde_json::to_string(control) {
        link.send_text(&json);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters() {
        assert_eq!(with_ctrl("c"), Some(3));
        assert_eq!(with_ctrl("C"), Some(3));
        assert_eq!(with_ctrl("["), Some(0x1b));
        assert_eq!(with_ctrl(" "), Some(0));
        assert_eq!(with_ctrl("1"), None);
        assert_eq!(with_ctrl("ab"), None);
        assert_eq!(with_ctrl(""), None);
    }

    #[test]
    fn replies_are_told_from_typing() {
        for reply in [
            "\x1b[?1;2c",
            "\x1b[>0;276;0c",
            "\x1b[0n",
            "\x1b[12;40R",
            "\x1b[?2026;2$y",
            "\x1b[8;24;80t",
            "\x1b[I",
            "\x1bP1$r0m\x1b\\",
            "\x1b]11;rgb:1010/1313/1212\x1b\\",
        ] {
            assert!(is_reply(reply), "{reply:?}");
        }
        for typed in [
            "c",
            "\x03",
            "\r",
            "\x1b",
            "\x1b[A",
            "\x1bOP",
            "\x1b[15~",
            "\x1b[1;5C",
            "\x1b]",
            "\x1bP",
            "\x1b[<0;3;4M",
            "\x1b[200~cat\x1b[201~",
        ] {
            assert!(!is_reply(typed), "{typed:?}");
        }
    }

    #[test]
    fn arrows() {
        assert_eq!(&arrow('A', false), b"\x1b[A");
        assert_eq!(&arrow('A', true), b"\x1bOA");
    }
}
