//! The screen of the Mac over the whole page, through macOS's own Screen Sharing. The page
//! signs in there by itself, see `assets/screen.js`; the daemon only passes the bytes on.

use leptos::html;
use leptos::prelude::*;
use protocol::{SCREEN_BUSY, SCREEN_OFF, ScreenStatus};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;

use crate::api::{self, Failure, REQUEST_TIMEOUT_MS};
use crate::dom::{load_script, page_origin, storage, string_array};
use crate::icons::{Glyph, Icon};
use crate::state::use_cockpit;

/// The user name on the Mac. The password is never kept.
const USER_KEY: &str = "cockpit.screen-user";
const ZOOM_STEP: f64 = 1.5;

#[wasm_bindgen]
extern "C" {
    /// What `cockpitScreen` returns.
    type Remote;
    #[wasm_bindgen(catch, js_name = cockpitScreen)]
    fn connect(
        stage: &HtmlElement,
        field: &HtmlElement,
        url: &str,
        protocols: &js_sys::Array,
        username: &str,
        password: &str,
        say: &JsValue,
    ) -> Result<Remote, JsValue>;
    #[wasm_bindgen(method)]
    fn close(this: &Remote);
    #[wasm_bindgen(method)]
    fn press(this: &Remote, key: &str);
    #[wasm_bindgen(method)]
    fn hold(this: &Remote, key: &str);
    #[wasm_bindgen(method)]
    fn right(this: &Remote);
    #[wasm_bindgen(method)]
    fn zoom(this: &Remote, by: f64);
    /// Opens or closes the on-screen keyboard.
    #[wasm_bindgen(method, js_name = type)]
    fn type_text(this: &Remote);
}

/// Why there is no picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trouble {
    Refused,
    Off,
    Busy,
    /// Closed by the Mac before the sign-in was through.
    HungUp,
    NotLoaded,
    Unreachable,
    Lost,
    /// The browser encrypts only on https and on the Mac itself.
    Insecure,
    TooOld,
}

impl Trouble {
    /// `reason` is what `screen.js` says about the end.
    fn of(reason: &str, was_connected: bool) -> Self {
        match reason {
            "refused" => return Self::Refused,
            "load" => return Self::NotLoaded,
            _ => {}
        }
        match reason.parse() {
            Ok(SCREEN_OFF) => Self::Off,
            Ok(SCREEN_BUSY) => Self::Busy,
            _ if was_connected => Self::Lost,
            Ok(1000) => Self::HungUp,
            _ => Self::Unreachable,
        }
    }

    fn words(self) -> &'static str {
        match self {
            Self::Refused => {
                "Wrong name or password, or this user may not use Screen Sharing on the Mac."
            }
            Self::Off => {
                "Screen Sharing is off. Turn it on at the Mac: System Settings > General > Sharing > Screen Sharing."
            }
            Self::Busy => "Two devices already show the screen. Close it on one of them.",
            Self::HungUp => {
                "The Mac ended the connection during the sign-in. Check the name and the password."
            }
            Self::NotLoaded => "The viewer could not be loaded. Reload the page and try again.",
            Self::Unreachable => "The Mac did not answer.",
            Self::Lost => "The connection was lost.",
            Self::Insecure => {
                "The browser protects the password only on an https address. Open cockpit under its https address."
            }
            Self::TooOld => "cockpit on the Mac is too old for this. Update it there.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    SignedOut(Option<Trouble>),
    Connecting,
    Connected,
}

impl Phase {
    fn words(self) -> &'static str {
        match self {
            Self::SignedOut(None) => "Not connected",
            Self::SignedOut(Some(Trouble::Off)) => "Screen Sharing is off",
            Self::SignedOut(Some(Trouble::Refused)) => "Wrong name or password",
            Self::SignedOut(Some(Trouble::Lost)) => "Connection lost",
            Self::SignedOut(Some(_)) => "Not connected",
            Self::Connecting => "Connecting\u{2026}",
            Self::Connected => "Connected",
        }
    }
}

/// What the buttons in the bar show.
#[derive(Clone, Copy)]
struct Bar {
    held: RwSignal<String>,
    right: RwSignal<bool>,
    typing: RwSignal<bool>,
    zoomed: RwSignal<bool>,
}

#[component]
pub fn ScreenLayer() -> impl IntoView {
    let cockpit = use_cockpit();
    let layer = NodeRef::<html::Div>::new();
    let stage = NodeRef::<html::Div>::new();
    let field = NodeRef::<html::Textarea>::new();
    let remote = StoredValue::new_local(None::<Remote>);
    let phase = RwSignal::new(Phase::SignedOut(None));
    let bar = Bar {
        held: RwSignal::default(),
        right: RwSignal::new(false),
        typing: RwSignal::new(false),
        zoomed: RwSignal::new(false),
    };
    let ask = move |act: &dyn Fn(&Remote)| {
        remote.with_value(|remote| {
            if let Some(remote) = remote {
                act(remote);
            }
        });
    };
    let hang_up = move || {
        if let Some(remote) = remote.try_update_value(Option::take).flatten() {
            remote.close();
        }
    };
    let close = move || {
        hang_up();
        cockpit.mac.screen_open.set(false);
    };
    on_cleanup(hang_up);

    if !window().is_secure_context() {
        phase.set(Phase::SignedOut(Some(Trouble::Insecure)));
    } else {
        spawn_local(async move {
            let Some(settings) = cockpit.settings.try_get_value() else {
                return;
            };
            let answer: Result<ScreenStatus, _> =
                api::exchange(&settings, "GET", "/api/screen", None, REQUEST_TIMEOUT_MS).await;
            let trouble = match answer {
                Ok(ScreenStatus { is_on: true }) => return,
                Ok(ScreenStatus { is_on: false }) => Trouble::Off,
                Err(Failure::NotFound) => Trouble::TooOld,
                Err(failure) => {
                    cockpit.check(&failure);
                    Trouble::Unreachable
                }
            };
            if phase.try_get_untracked() == Some(Phase::SignedOut(None)) {
                phase.set(Phase::SignedOut(Some(trouble)));
            }
        });
    }

    let said = move |word: String, detail: String| {
        let is_set = !detail.is_empty();
        match word.as_str() {
            "connected" => drop(phase.try_set(Phase::Connected)),
            "ended" => {
                let before = phase.try_get_untracked();
                let trouble = Trouble::of(&detail, before == Some(Phase::Connected));
                remote.try_set_value(None);
                phase.try_set(Phase::SignedOut(Some(trouble)));
            }
            "held" => drop(bar.held.try_set(detail)),
            "right" => drop(bar.right.try_set(is_set)),
            "typing" => drop(bar.typing.try_set(is_set)),
            "zoomed" => drop(bar.zoomed.try_set(is_set)),
            _ => {}
        }
    };
    let sign_in = Callback::new(move |(username, password): (String, String)| {
        if phase.get_untracked() == Phase::Connecting {
            return;
        }
        bar.held.set(String::new());
        for signal in [bar.right, bar.typing, bar.zoomed] {
            signal.set(false);
        }
        phase.set(Phase::Connecting);
        spawn_local(async move {
            let is_loaded = load_script("screen.js", "cockpitScreen").await.is_ok();
            // Closed meanwhile.
            let (Some(Some(stage)), Some(Some(field)), Some(settings)) = (
                stage.try_get_untracked(),
                field.try_get_untracked(),
                cockpit.settings.try_get_value(),
            ) else {
                return;
            };
            if !is_loaded {
                return phase.set(Phase::SignedOut(Some(Trouble::NotLoaded)));
            }
            let say = Closure::<dyn Fn(String, String)>::new(said).into_js_value();
            let made = connect(
                &stage,
                &field,
                &settings.websocket_url(&page_origin(), "/ws/screen"),
                &string_array(&settings.websocket_protocols()),
                &username,
                &password,
                &say,
            );
            match made {
                Ok(made) => remote.set_value(Some(made)),
                Err(_) => phase.set(Phase::SignedOut(Some(Trouble::NotLoaded))),
            }
        });
    });

    let is_connected = move || phase.get() == Phase::Connected;
    // Before the connection. During it the script sends every key to the Mac.
    let on_keydown = move |event: leptos::ev::KeyboardEvent| {
        event.stop_propagation();
        if event.key() == "Escape" && !event.is_composing() {
            close();
        }
    };
    view! {
        <div class="mac-screen" class:is-connected=is_connected role="dialog" aria-modal="true" aria-label="Screen of the Mac"
            tabindex="-1" node_ref=layer on:keydown=on_keydown
        >
            <div class="mac-screen-bar">
                <button type="button" class="icon-button" aria-label="Close the screen" title="Close the screen"
                    on:click=move |_| close()
                >
                    <Icon glyph=Glyph::Close />
                </button>
                <p class="mac-screen-state" role="status">{move || phase.get().words()}</p>
                <Show when=is_connected>
                    // Keeping the focus where it is keeps the on-screen keyboard open.
                    <div class="mac-screen-keys" role="toolbar" aria-label="Keys and zoom" on:pointerdown=|event| event.prevent_default()
                        on:mousedown=|event| event.prevent_default()
                    >
                        <BarButton label="On-screen keyboard" pressed=bar.typing act=move || ask(&Remote::type_text)>
                            <Icon glyph=Glyph::Keyboard />
                        </BarButton>
                        <BarButton label="Right click with the next tap" pressed=bar.right act=move || ask(&Remote::right)>
                            <Icon glyph=Glyph::MouseRight />
                        </BarButton>
                        <BarButton label="Escape" act=move || ask(&|remote| remote.press("Escape"))>"esc"</BarButton>
                        <BarButton label="Tab" act=move || ask(&|remote| remote.press("Tab"))>"tab"</BarButton>
                        {[
                            ("Command, for the next key or click", "MetaLeft", "\u{2318}"),
                            ("Control, for the next key or click", "ControlLeft", "ctrl"),
                            ("Option, for the next key or click", "AltLeft", "\u{2325}"),
                        ].map(|(label, key, sign)| view! {
                            <BarButton
                                label=label
                                pressed=Signal::derive(move || bar.held.with(|held| held.split(' ').any(|down| down == key)))
                                act=move || ask(&|remote| remote.hold(key))
                            >
                                {sign}
                            </BarButton>
                        })}
                        <BarButton label="Zoom out" disabled=Signal::derive(move || !bar.zoomed.get()) act=move || ask(&|remote| remote.zoom(1.0 / ZOOM_STEP))>
                            <Icon glyph=Glyph::Minus />
                        </BarButton>
                        <BarButton label="Zoom in. Drag to move the picture" act=move || ask(&|remote| remote.zoom(ZOOM_STEP))>
                            <Icon glyph=Glyph::Plus />
                        </BarButton>
                    </div>
                </Show>
            </div>
            <div class="mac-screen-stage" node_ref=stage>
                // What an on-screen keyboard types into, out of sight.
                <textarea
                    class="mac-screen-field"
                    node_ref=field
                    tabindex="-1"
                    aria-label="Type on the Mac"
                    autocomplete="off"
                    autocapitalize="off"
                    spellcheck="false"
                ></textarea>
                <Show when=move || !is_connected()>
                    <SignIn phase=phase sign_in=sign_in />
                </Show>
            </div>
        </div>
    }
}

#[component]
fn BarButton(
    label: &'static str,
    /// Of a button that stays down.
    #[prop(into, optional)]
    pressed: Option<Signal<bool>>,
    #[prop(into, optional)] disabled: Signal<bool>,
    act: impl Fn() + 'static,
    children: Children,
) -> impl IntoView {
    view! {
        <button type="button" class="icon-button" aria-label=label title=label disabled=disabled
            aria-pressed=move || pressed.map(|pressed| pressed.get().to_string())
            on:click=move |_| act()
        >
            {children()}
        </button>
    }
}

#[component]
fn SignIn(phase: RwSignal<Phase>, sign_in: Callback<(String, String)>) -> impl IntoView {
    let username = NodeRef::<html::Input>::new();
    let password = NodeRef::<html::Input>::new();
    let known = storage::get(USER_KEY).unwrap_or_default();
    let is_connecting = Memo::new(move |_| phase.get() == Phase::Connecting);
    let trouble = move || match phase.get() {
        Phase::SignedOut(trouble) => trouble,
        _ => None,
    };
    Effect::new(move || {
        let (Some(username), Some(password)) = (username.get(), password.get()) else {
            return;
        };
        // Not among the attributes that `view!` knows.
        for field in [&username, &password] {
            let _ = field.set_attribute("autocorrect", "off");
        }
        if !is_connecting.get() {
            request_animation_frame(move || {
                let is_known = !username.value().is_empty();
                let first = if is_known { password } else { username };
                let _ = first.focus();
            });
        }
    });
    let submit = move || {
        let (Some(username), Some(password)) = (username.get_untracked(), password.get_untracked())
        else {
            return;
        };
        let (name, secret) = (username.value().trim().to_owned(), password.value());
        if name.is_empty() {
            return drop(username.focus());
        }
        if secret.is_empty() {
            return drop(password.focus());
        }
        password.set_value("");
        storage::set(USER_KEY, &name);
        sign_in.run((name, secret));
    };
    view! {
        <form class="connect-form mac-screen-form" on:submit=move |event| { event.prevent_default(); submit() }>
            <h2>"Screen of the Mac"</h2>
            {move || trouble().map(|trouble| view! {
                <div class="error-box" role="alert"><Icon glyph=Glyph::Alert /><span>{trouble.words()}
                    {matches!(trouble, Trouble::Unreachable | Trouble::Lost).then(|| view! { <crate::host::PeerLink /> })}
                </span></div>
            })}
            <label>
                <span>"User name on the Mac"</span>
                <input
                    type="text"
                    name="username"
                    autocomplete="username"
                    autocapitalize="off"
                    spellcheck="false"
                    node_ref=username
                    value=known
                    disabled=is_connecting
                />
            </label>
            <label>
                <span>"Password on the Mac"</span>
                <input
                    type="password"
                    name="password"
                    autocomplete="current-password"
                    autocapitalize="off"
                    spellcheck="false"
                    node_ref=password
                    disabled=is_connecting
                />
            </label>
            <button type="submit" class="button is-primary" disabled=is_connecting>
                {move || match phase.get() {
                    Phase::Connecting => "Connecting\u{2026}",
                    Phase::SignedOut(Some(Trouble::Lost)) => "Connect again",
                    _ => "Connect",
                }}
            </button>
            <p class="group-note">
                "These go to the Mac only, encrypted by this page. cockpit remembers the name on this device, and never the password."
            </p>
        </form>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ends_are_told_apart() {
        for (reason, was_connected, trouble) in [
            ("refused", false, Trouble::Refused),
            ("load", false, Trouble::NotLoaded),
            ("4001", false, Trouble::Off),
            ("4002", false, Trouble::Busy),
            ("1000", false, Trouble::HungUp),
            ("1000", true, Trouble::Lost),
            ("1006", true, Trouble::Lost),
            ("1006", false, Trouble::Unreachable),
            ("0", false, Trouble::Unreachable),
        ] {
            assert_eq!(Trouble::of(reason, was_connected), trouble, "{reason}");
        }
    }
}
