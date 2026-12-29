//! The connection screen and the settings dialog, which share one form.

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::{Failure, REQUEST_TIMEOUT_MS};
use crate::chime::{self, Sound};
use crate::devices::Devices;
use crate::dom::page_origin;
use crate::icons::{Glyph, Icon, Logo};
use crate::push::PushChoice;
use crate::settings::{Settings, check_token, is_mixed_content, parse_base, published_base};
use crate::signin;
use crate::state::{Gate, use_cockpit};
use crate::theme::ThemeChoice;
use crate::update::VersionRow;

#[component]
pub fn ConnectScreen(gate: Gate, #[prop(into)] on_change: Callback<Settings>) -> impl IntoView {
    let trouble = match gate {
        Gate::Rejected => Some(format!(
            "{} did not accept the saved access token. It may have been changed there.",
            crate::host::current().subject
        )),
        Gate::SignedOut => {
            Some("This device was signed out. Enter the access token to sign in again.".into())
        }
        _ => None,
    };
    view! {
        <main class="connect">
            <div class="connect-card">
                <Logo />
                <h1>"cockpit"</h1>
                {if let Some(trouble) = trouble {
                    view! {
                        <div class="error-box" role="alert">
                            <Icon glyph=Glyph::Alert />
                            <span>{trouble}</span>
                        </div>
                    }.into_any()
                } else {
                    view! {
                        <p>{format!("Connect to cockpit on {}. The access token is the ", crate::host::current().yours)} <code>"AGENT_AUTH_TOKEN"</code> " in its configuration."</p>
                    }.into_any()
                }}
                <ConnectForm on_change=on_change />
            </div>
        </main>
    }
}

#[component]
fn ConnectForm(on_change: Callback<Settings>) -> impl IntoView {
    let stored = Settings::load();
    let published = published_base();
    // With a known address only the token is asked for.
    let known = stored.base.clone();
    let editing = RwSignal::new(known.is_empty());
    let address = NodeRef::<html::Input>::new();
    Effect::new(move |was: Option<bool>| {
        let editing = editing.get();
        if let Some(address) = address.get().filter(|_| editing && was == Some(false)) {
            let _ = address.focus();
        }
        editing
    });
    let placeholder = if published.is_empty() {
        format!("{} (this page)", page_origin())
    } else {
        published.clone()
    };
    let base = RwSignal::new(stored.base);
    let token = RwSignal::new(stored.token);
    let error = RwSignal::new(None::<String>);
    let peer = RwSignal::new(None::<crate::host::Peer>);
    let busy = RwSignal::new(false);

    let mixed = move || {
        base.with(|base| parse_base(base).is_ok_and(|base| is_mixed_content(&page_origin(), &base)))
    };
    let submit = move || {
        if busy.get_untracked() {
            return;
        }
        peer.set(None);
        let parsed = parse_base(&base.get_untracked()).and_then(|base| {
            let base = if base.is_empty() {
                published.clone()
            } else {
                base
            };
            let token = token.get_untracked().trim().to_owned();
            check_token(&token).map(|()| Settings { base, token })
        });
        let settings = match parsed {
            Ok(settings) => settings,
            Err(message) => return error.set(Some(message.into())),
        };
        if is_mixed_content(&page_origin(), &settings.base) {
            return error.set(Some(
                "This address cannot work from an https page. See below.".into(),
            ));
        }
        error.set(None);
        busy.set(true);
        spawn_local(async move {
            let before = Settings::load();
            let kind = crate::host::detect(&settings).await;
            let result = signin::submit(&settings, REQUEST_TIMEOUT_MS).await;
            if let Ok(new) = &result {
                signin::keep(&before, new).await;
            }
            if busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(_) => {
                    crate::host::select(kind);
                    on_change.run(Settings::load());
                }
                Err(Failure::Unauthorized) => error.set(Some(format!(
                    "{} did not accept this access token.",
                    crate::host::labels(kind).subject
                ))),
                Err(Failure::Unreachable) => {
                    peer.set(crate::host::cached(&settings, kind));
                    error.set(Some(format!(
                        "No answer from {}. Check that {}, that Tailscale is connected, and that cockpit allows this page as ALLOWED_ORIGIN.",
                        settings.origin(&page_origin()),
                        crate::host::labels(kind).connection_check,
                    )));
                }
                Err(failure) => error.set(Some(failure.message())),
            }
        });
    };

    view! {
        <form class="connect-form" on:submit=move |event| { event.prevent_default(); submit() }>
            <Show
                when=move || editing.get()
                fallback=move || view! {
                    <div class="connect-mac">
                        <p>
                            <span class="muted">{crate::host::current().possessive}</span>
                            <strong>{known.strip_prefix("https://").unwrap_or(&known).to_owned()}</strong>
                        </p>
                        <button type="button" class="button is-small" aria-label=format!("Change the address of {}", crate::host::current().name)
                            on:click=move |_| editing.set(true)
                        >
                            "Change"
                        </button>
                    </div>
                }
            >
                <label>
                    <span>{format!("Address of {}", crate::host::current().name)}</span>
                    <input
                        type="text"
                        inputmode="url"
                        autocomplete="off"
                        autocapitalize="off"
                        spellcheck="false"
                        placeholder=placeholder.clone()
                        node_ref=address
                        prop:value=base
                        on:input=move |event| base.set(event_target_value(&event))
                    />
                </label>
            </Show>
            <Show when=mixed>
                <div class="note">
                    <p>"This page is served over https, so the browser blocks requests to a plain http address."</p>
                    <p>
                        {format!("On {}, run ", crate::host::current().name)} <code>"tailscale serve --bg 4123"</code>
                        " and use the https address it prints, such as " <code>{crate::host::current().example}</code> "."
                    </p>
                </div>
            </Show>
            <label>
                <span>"Access token"</span>
                <input
                    type="password"
                    autocomplete="off"
                    autocapitalize="off"
                    spellcheck="false"
                    prop:value=token
                    on:input=move |event| token.set(event_target_value(&event))
                />
            </label>
            <Show when=move || error.with(Option::is_some)>
                <div class="error-box" role="alert">
                    <Icon glyph=Glyph::Alert />
                    <span>{move || error.get()}
                        {move || peer.get().map(|other| other.link("peer-link"))}
                    </span>
                </div>
            </Show>
            <button type="submit" class="button is-primary" disabled=busy>
                {move || if busy.get() { "Connecting\u{2026}" } else { "Connect" }}
            </button>
        </form>
    }
}

#[component]
pub fn SettingsDialog(
    open: RwSignal<bool>,
    #[prop(into)] on_change: Callback<Settings>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if open.get() && !dialog.open() {
            crate::dom::show_modal(&dialog);
        } else if !open.get() && dialog.open() {
            dialog.close();
        }
    });
    let disconnect = move || {
        let mut settings = cockpit.settings.get_value();
        signin::leave(settings.clone());
        settings.forget_token();
        on_change.run(settings);
    };
    view! {
        <dialog class="dialog" node_ref=dialog aria-labelledby="settings-title" on:close=move |_| open.set(false)>
            <div class="dialog-head">
                <h2 id="settings-title">"Settings"</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| open.set(false)>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <Show when=move || open.get()>
                <ThemeChoice />
                <crate::theme::WrapCode words=true />
                <SoundChoice />
                <PushChoice />
                {crate::host::is_mac().then(|| view! { <VersionRow leave=open /> })}
                <Devices on_leave=move |()| disconnect() />
                <details class="settings-group"><summary>"Diagnostics"</summary><KeyTest /></details>
                <details class="settings-group"><summary>"Manage connection"</summary>
                    <ConnectForm on_change=on_change />
                    <button type="button" class="button is-quiet" on:click=move |_| disconnect()>
                        "Disconnect and forget the token"
                    </button>
                </details>
            </Show>
        </dialog>
    }
}

/// Shows which keys reach the page: browsers and tablets keep some for themselves.
#[component]
fn KeyTest() -> impl IntoView {
    let seen = RwSignal::new(Vec::<String>::new());
    let note = move |event: &web_sys::KeyboardEvent, way: &str| {
        // Nothing that is typed into a field, such as the token.
        let field = document().active_element();
        if event.repeat() || field.is_some_and(|f| f.matches("input").unwrap_or(true)) {
            return;
        }
        let held = [
            (event.meta_key(), "Cmd"),
            (event.ctrl_key(), "Ctrl"),
            (event.alt_key(), "Option"),
            (event.shift_key(), "Shift"),
        ];
        let mut parts: Vec<_> = held
            .iter()
            .filter(|h| h.0)
            .map(|h| h.1.to_owned())
            .collect();
        parts.push(format!("{} [{}] {way}", event.key(), event.code()));
        seen.update(|seen| {
            seen.push(parts.join(" + "));
            let extra = seen.len().saturating_sub(4);
            seen.drain(..extra);
        });
    };
    let down = window_event_listener(leptos::ev::keydown, move |event| note(&event, "down"));
    let up = window_event_listener(leptos::ev::keyup, move |event| note(&event, "up"));
    on_cleanup(move || {
        down.remove();
        up.remove();
    });
    view! {
        <div class="connect-form key-test">
            <span>"Key test: press a shortcut, such as Cmd and 1"</span>
            <output>{move || seen.with(|seen| if seen.is_empty() { "No key has arrived yet".to_owned() } else { seen.join("\n") })}</output>
        </div>
    }
}

#[component]
fn SoundChoice() -> impl IntoView {
    let chosen = Sound::chosen();
    view! {
        <div class="connect-form sound-choice">
            <label>
                <span>"Sound when a chat finishes or asks, on this device"</span>
                <select on:change=move |event| chime::choose(&event_target_value(&event))>
                    {Sound::ALL.map(|sound| view! {
                        <option value=sound.name() selected=sound == chosen>{sound.name()}</option>
                    })}
                </select>
            </label>
            <button type="button" class="button is-small" on:click=move |_| chime::preview()>"Play"</button>
        </div>
    }
}
