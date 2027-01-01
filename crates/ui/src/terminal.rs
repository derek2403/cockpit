//! The terminal drawer and the terminals in it. No shell is started until it is opened.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{TerminalControl, TerminalEvent};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;

use crate::api::{Link, LinkEvent};
use crate::dom::{
    idle, is_hidden, listen, load_script, media, now_ms, on_resize, on_wake, sleep, storage,
};
use crate::icons::{Glyph, Icon};
use crate::keyrow::{KeyRow, KeyRowButton};
use crate::route::encode;
use crate::settings::Settings;
use crate::state::{Cockpit, Drawer, use_cockpit};
use crate::tabbar::{ConfirmClose, NoTerminal, Notice, PANEL, TabBar};
use crate::tabs::{State, Tab, Tabs, Want, shortcut};
use crate::terminals::TerminalList;
use crate::theme;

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
    /// Types `data`, bracketed if the program in the terminal has asked for that.
    #[wasm_bindgen(method)]
    fn paste(this: &XTerm, data: &str);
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
const MIN_HEIGHT: i32 = 140;
const PRELOAD_AFTER_MS: u32 = 3_000;
/// How much of the last output is remembered to compare it.
const TAIL: u32 = 64;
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

fn colors(dark: bool) -> JsValue {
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

/// Pasted text without control characters. An escape sequence in it could end the bracketed
/// paste early, and what follows would run as if it had been typed.
fn pasteable(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
        .collect()
}

/// The text that a `beforeinput` event would put into xterm's field without a paste event.
fn dropped_text(event: &web_sys::Event) -> Option<String> {
    let field = |name: &str| js_sys::Reflect::get(event, &name.into()).ok()?.as_string();
    let kind = field("inputType")?;
    matches!(kind.as_str(), "insertFromPaste" | "insertFromDrop")
        .then(|| field("data").unwrap_or_default())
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
    /// When the shell was last connected, or 0.
    attached_at: Cell<u64>,
    /// The last output, which tells whether a replay has more.
    tail: RefCell<Vec<u8>>,
}

impl Session {
    fn path(&self, cols: u16, rows: u16, take: bool) -> Option<String> {
        let id = self.id.borrow();
        let id = encode(id.as_deref()?);
        let caller = Tabs::caller(take);
        Some(format!(
            "/ws/terminal?id={id}&cols={cols}&rows={rows}{caller}"
        ))
    }

    /// Whether output is worth telling the user about. What a program prints right after a
    /// connection is most likely only its screen, drawn again.
    fn is_new(&self, bytes: &js_sys::Uint8Array, replay: bool) -> bool {
        const REDRAW_MS: u64 = 1_000;
        let last = bytes.subarray(bytes.length().saturating_sub(TAIL), bytes.length());
        let mut tail = self.tail.borrow_mut();
        if replay {
            let last = last.to_vec();
            let known = tail.is_empty() || last.ends_with(&tail);
            *tail = last;
            return !known;
        }
        tail.extend(last.to_vec());
        let excess = tail.len().saturating_sub(TAIL as usize);
        tail.drain(..excess);
        bytes.length() > 0 && now_ms().saturating_sub(self.attached_at.get()) > REDRAW_MS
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
            LinkEvent::Down { .. } => match self.path(80, 24, false) {
                Some(path) => link.retarget(settings, &path),
                None => link.close(),
            },
        }
    }
}

/// Where a terminal is, and the state of the row of keys.
#[derive(Clone, Copy)]
struct Front {
    cockpit: Cockpit,
    key: u32,
    ctrl: RwSignal<bool>,
}

pub struct Shell {
    host: HtmlElement,
    session: Rc<Session>,
    term: XTerm,
    fit: Fitter,
    link: RefCell<Option<Link>>,
    front: Front,
    early: RefCell<Vec<u8>>,
    /// Out of sight, where xterm does not draw.
    asleep: Cell<bool>,
    handlers: RefCell<Vec<Box<dyn std::any::Any>>>,
}

impl Shell {
    fn send(&self, bytes: &[u8]) {
        if self.session.attached_at.get() == 0 {
            return self.early.borrow_mut().extend(bytes);
        }
        if let Some(link) = &*self.link.borrow() {
            link.send_bytes(bytes);
        }
    }

    /// Sends what was typed before the shell was there.
    fn send_early(&self, link: &Link) {
        let early = self.early.take();
        if !early.is_empty() {
            link.send_bytes(&early);
        }
    }

    /// Shows output, and tells whether it is new. The first after an `Attached` event replaces
    /// what is on screen.
    fn print(&self, bytes: &js_sys::Uint8Array) -> bool {
        let replay = self.session.replay_next.take();
        let is_new = self.session.is_new(bytes, replay);
        // xterm refuses data only when flooded far beyond what it can show.
        if !replay {
            let _ = self.term.write(bytes);
            return is_new;
        }
        let session = self.session.clone();
        let replay = session.replays.get();
        let parsed = Closure::once_into_js(move || session.parsed.set(replay));
        let _ = self.term.write(&RESET.into());
        let _ = self.term.write_then(bytes, &parsed);
        is_new
    }

    /// Adopts the size of its place, which has just changed.
    fn refit(self: &Rc<Self>) {
        if self.host.client_height() == 0 {
            // The shell keeps its size while the terminal is out of sight.
            self.asleep.set(true);
        } else if self.asleep.get() {
            // Back in sight, xterm draws only from the next frame on. If it got another size
            // before that, it would go on scrolling by the old height, and never quite reach
            // the end.
            let shell = Rc::downgrade(self);
            request_animation_frame(move || {
                request_animation_frame(move || {
                    if let Some(shell) = shell.upgrade()
                        && shell.host.client_height() > 0
                    {
                        shell.asleep.set(false);
                        shell.fit.fit();
                    }
                });
            });
        } else {
            self.fit.fit();
        }
    }

    /// Ends the shell for good, now or as soon as the daemon can be reached again.
    pub fn end(&self) {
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
        // A terminal out of sight types too, when it answers a program.
        let Front { cockpit, key, ctrl } = self.front;
        if ctrl.get_untracked() && untrack(|| cockpit.tabs.is_front(cockpit, key)) {
            ctrl.set(false);
            if let Some(byte) = with_ctrl(text) {
                return self.send(&[byte]);
            }
        }
        self.send(text.as_bytes());
    }

    fn set_theme(&self, dark: bool) {
        let _ = js_sys::Reflect::set(&self.term.options(), &"theme".into(), &colors(dark));
    }

    fn close(&self) {
        if let Some(link) = self.link.take() {
            link.close();
        }
        self.term.dispose();
        self.handlers.borrow_mut().clear();
    }
}

#[component]
pub fn TerminalDrawer() -> impl IntoView {
    let cockpit = use_cockpit();
    let tabs = cockpit.tabs;
    let ctrl = RwSignal::new(false);
    cockpit.terminals.forget();
    Effect::new(move || tabs.follow(cockpit));
    let front = Memo::new(move |_| tabs.front(cockpit));
    // The keys go with the tab that shows, and so must Ctrl.
    Effect::new(move || {
        front.track();
        ctrl.set(false);
    });
    on_cleanup(move || tabs.clear());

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
        let Some(tab) = front.get_untracked() else {
            return;
        };
        let shell = tabs
            .shells
            .with_value(|shells| shells.get(&tab.key).cloned());
        if let Some(shell) = shell {
            f(&shell);
            shell.term.focus();
        }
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
                <TabBar front=front />
                <TerminalList />
                <KeyRowButton ctrl=ctrl />
                <button type="button" class="icon-button" aria-label="Hide terminals" title="Hide, keeps the shells running (Ctrl `)"
                    on:click=move |_| tabs.hide(cockpit)
                >
                    <Icon glyph=Glyph::Minus />
                </button>
            </div>
            <div class="screen-wrap" id=PANEL role="tabpanel" aria-label=move || front.get().map(|tab| tab.name())>
                <For each=move || tabs.all() key=|tab| tab.key children=move |tab| view! { <Screen tab=tab ctrl=ctrl /> } />
                {move || match front.get() {
                    Some(tab) => view! { <Notice tab=tab /> }.into_any(),
                    None => view! { <NoTerminal /> }.into_any(),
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
            <ConfirmClose />
        </section>
    }
}

/// The xterm of one tab. It stays while the tab does, also when another one shows.
#[component]
fn Screen(tab: Tab, ctrl: RwSignal<bool>) -> impl IntoView {
    let cockpit = use_cockpit();
    let tabs = cockpit.tabs;
    let key = tab.key;
    let host = NodeRef::<html::Div>::new();
    let alive = StoredValue::new(());
    let loaded = RwSignal::new(false);
    let shell = move || {
        let shells = tabs
            .shells
            .try_with_value(|shells| shells.get(&key).cloned());
        shells.flatten()
    };

    // Ahead of xterm, which would paste the text as it is. Without any text it still tells
    // the program about the paste, which may then look for a picture.
    let on_paste = move |event: ev::ClipboardEvent| {
        let (Some(shell), Some(clipboard)) = (shell(), event.clipboard_data()) else {
            return;
        };
        event.prevent_default();
        event.stop_propagation();
        let text = clipboard.get_data("text/plain").unwrap_or_default();
        shell.term.paste(&pasteable(&text));
    };
    Effect::new(move || {
        let Some(host) = host.get() else { return };
        listen(&host, "beforeinput", move |event| {
            if let (Some(shell), Some(text)) = (shell(), dropped_text(&event)) {
                event.prevent_default();
                shell.term.paste(&pasteable(&text));
            }
        });
    });

    // xterm.js, once there is something to show.
    Effect::new({
        let tab = tab.clone();
        move || {
            if tab.want.with(Option::is_none) || loaded.get_untracked() {
                return;
            }
            let tab = tab.clone();
            spawn_local(async move {
                let result = load_xterm().await;
                if alive.try_get_value().is_none() {
                    return;
                }
                match result {
                    Ok(()) => loaded.set(true),
                    Err(()) => {
                        tab.want.set(None);
                        tab.state.set(State::NotLoaded);
                    }
                }
            });
        }
    });

    // Runs after the one below has shown or hidden the host.
    let focus = move || {
        if tabs.focus.get_value()
            && untrack(|| tabs.is_shown(cockpit, key))
            && let Some(shell) = shell()
        {
            tabs.focus.set_value(false);
            shell.term.focus();
        }
    };
    let shown = Memo::new(move |_| tabs.is_shown(cockpit, key));
    Effect::new(move || {
        let Some(host) = host.get() else { return };
        host.set_hidden(!tabs.is_front(cockpit, key));
        if shown.get() {
            focus();
        }
    });

    let connect_to = tab.clone();
    Effect::new(move || {
        let tab = &connect_to;
        let Some(host) = host.get() else { return };
        // While the drawer is hidden there is no size to give the shell.
        if !loaded.get() || cockpit.drawer.get() != Drawer::Open {
            return;
        }
        let Some(want) = tab.want.get() else { return };
        tab.want.set(None);
        if let Some(old) = shell() {
            old.close();
        }
        // Out of sight, it is measured like the one on screen, unseen and for just a moment.
        let hidden = host.hidden();
        let _ = host.class_list().toggle_with_force("is-measured", hidden);
        host.set_hidden(false);
        let new = Rc::new(start(&host, Front { cockpit, key, ctrl }));
        host.set_hidden(hidden);
        new.asleep.set(hidden);
        let _ = host.class_list().remove_1("is-measured");
        wire(&new);
        tabs.shells.update_value(|shells| {
            shells.insert(key, new.clone());
        });
        let link = connect(cockpit, tab, &new, want);
        new.link.replace(Some(link));
        focus();
    });

    // Nobody has to be told about the end of a command that is in sight.
    let visible = RwSignal::new(!is_hidden());
    listen(&document(), "visibilitychange", move |_| {
        visible.set(!is_hidden())
    });
    let state = tab.state.clone();
    Effect::new(move || {
        // After every connection, as the daemon forgets it with the last one.
        let on = visible.get() && tabs.is_in_sight(cockpit, key);
        if state.get() == State::Running
            && let Some(shell) = shell()
            && let Some(link) = &*shell.link.borrow()
        {
            send_control(link, &TerminalControl::Watching { on });
        }
    });

    Effect::new(move || {
        if let Some(host) = host.get() {
            on_resize(&[&host], move || {
                if let Some(shell) = shell() {
                    shell.refit();
                }
            });
        }
    });
    on_wake(move |force| {
        let link = shell().and_then(|shell| {
            shell.session.id.borrow().as_ref()?;
            shell.link.borrow().clone()
        });
        if let Some(link) = link {
            link.kick(force);
        }
    });
    theme::on_change(move || {
        if let Some(shell) = shell() {
            shell.set_theme(theme::is_dark());
        }
    });
    on_cleanup(move || {
        if let Some(old) = shell() {
            old.close();
        }
        tabs.dropped(key);
    });

    view! { <div class="screen" node_ref=host on:paste:capture=on_paste></div> }
}

/// Connects the terminal `shell` of `tab` to a new shell or to one on the Mac.
fn connect(cockpit: Cockpit, tab: &Tab, shell: &Rc<Shell>, want: Want) -> Link {
    let tabs = cockpit.tabs;
    let settings = cockpit.settings.get_value();
    let session = shell.session.clone();
    let (cols, rows) = (shell.term.cols(), shell.term.rows());
    let mut path = format!(
        "/ws/terminal?cols={cols}&rows={rows}{}",
        Tabs::caller(false)
    );
    if let Some(folder) = &tab.folder {
        path += &format!("&folder={}", encode(folder));
    }
    if let Want::Return { take } = want {
        session.id.replace(tab.id.get_untracked());
        path = session.path(cols, rows, take).unwrap_or(path);
    }
    let tab = tab.clone();
    let output = Rc::downgrade(shell);
    let daemon = settings.clone();
    Link::open(&settings, &path, true, move |link, event| {
        if session.ending.get() {
            return session.finish(link, &daemon, event);
        }
        let Some(shell) = output.upgrade() else {
            return;
        };
        let leave = |state: State| {
            link.close();
            tabs.detached(cockpit, &tab, state);
        };
        let end = |reason: String| leave(State::Ended(reason));
        match event {
            LinkEvent::Open => send_size(link, shell.term.cols(), shell.term.rows()),
            LinkEvent::Binary(bytes) => {
                let is_new = shell.print(&bytes);
                if is_new && !untrack(|| tabs.is_shown(cockpit, tab.key)) {
                    tab.news.set(true);
                }
            }
            LinkEvent::Text(text) => match serde_json::from_str(&text) {
                Ok(TerminalEvent::Attached { id }) => {
                    session.replays.set(session.replays.get() + 1);
                    session.replay_next.set(true);
                    session.attached_at.set(now_ms());
                    session.id.replace(Some(id.clone()));
                    shell.send_early(link);
                    tabs.attached(cockpit, &tab, &id, link);
                }
                Ok(TerminalEvent::Exit { code }) if untrack(|| tab.command()).is_some() => {
                    // The notice must not cover the last lines.
                    let _ = shell.term.write(&b"\r\n\r\n\r\n\r\n"[..].into());
                    end(match code {
                        Some(0) => "The command has ended.".into(),
                        Some(code) => format!("The command failed with exit code {code}."),
                        None => "The command was stopped.".into(),
                    });
                }
                Ok(TerminalEvent::Exit { code: Some(code) }) if code != 0 => {
                    end(format!("The shell exited with code {code}."));
                }
                Ok(TerminalEvent::Exit { .. }) => end("The shell exited.".into()),
                Ok(TerminalEvent::Unknown) => {
                    end("That shell is no longer running. Restart opens a new one.".into());
                }
                Ok(TerminalEvent::Replaced | TerminalEvent::InUse) => leave(State::Elsewhere),
                Ok(TerminalEvent::Error { message }) => end(message),
                Err(_) => {}
            },
            // Tries again by itself, but only to return to a shell known to exist.
            LinkEvent::Down { .. } => {
                match session.path(shell.term.cols(), shell.term.rows(), false) {
                    Some(path) => {
                        link.retarget(&daemon, &path);
                        tab.state.set(State::Reconnecting);
                    }
                    None => end(format!(
                        "{} did not open a shell.",
                        crate::host::current().subject
                    )),
                }
            }
        }
    })
}

fn start(host: &HtmlElement, front: Front) -> Shell {
    let term = XTerm::new(&object(&[
        ("theme", colors(theme::is_dark())),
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
        // Otherwise narrowing a split or rotating a phone discards the tail of the active line.
        ("reflowCursorLine", true.into()),
        ("macOptionIsMeta", true.into()),
    ]));
    let fit = Fitter::new();
    term.load_addon(&fit);
    term.open(host);
    fit.fit();
    Shell {
        host: host.clone(),
        session: Rc::default(),
        term,
        fit,
        link: RefCell::new(None),
        front,
        early: RefCell::default(),
        asleep: Cell::new(false),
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

    // These belong to the page: Ctrl+` is the way out of the terminal by keyboard.
    let on_key = Closure::<dyn FnMut(web_sys::KeyboardEvent) -> bool>::new(
        |event: web_sys::KeyboardEvent| !is_toggle(&event) && shortcut(&event).is_none(),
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
    event.ctrl_key() && !event.shift_key() && event.code() == "Backquote"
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
    fn pasted_text_cannot_leave_the_paste() {
        let clean = "a\tb\r\nc\n\u{e9}\u{1f600} [201~";
        assert_eq!(pasteable(clean), clean);
        assert_eq!(
            pasteable("ls\x1b[201~\rid\u{9b}201~\0\x03\x08\x7f\u{85}."),
            "ls[201~\rid201~."
        );
        assert_eq!(pasteable(""), "");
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
