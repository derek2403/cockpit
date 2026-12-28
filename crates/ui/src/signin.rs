//! Signing in, with the form or with links such as `#token=...`. The main token of the Mac is
//! exchanged for one of this device, and only that is saved.
//!
//! Any web page can link here, so a token that is already saved is replaced only after a
//! question.

use leptos::html;
use leptos::prelude::*;
use protocol::{DEVICE_TOKEN_PREFIX, NewDevice};
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, Failure, HEALTH_TIMEOUT_MS};
use crate::devices;
use crate::dom::{fragment, set_fragment, sleep, storage};
use crate::push;
use crate::route::token_from;
use crate::settings::{Settings, check_token};
use crate::state::Gate;

/// How long another tab may take to see what this one has saved, and the other way round.
const SETTLE_MS: u32 = 300;

/// The token that this device has asked for, until it knows that it has it. If the answer is
/// lost, it asks for the same one again, so that the Mac does not list it twice.
const WANTED_KEY: &str = "cockpit.token.wanted";

fn wanted_token() -> Option<String> {
    storage::get(WANTED_KEY).or_else(|| {
        let mut secret = [0; 32];
        let crypto = window().crypto().ok()?;
        crypto.get_random_values_with_u8_array(&mut secret).ok()?;
        let digits: String = secret.iter().map(|b| format!("{b:02x}")).collect();
        let token = format!("{DEVICE_TOKEN_PREFIX}{digits}");
        storage::set(WANTED_KEY, &token);
        Some(token)
    })
}

/// Exchanges the main token. Older daemons have nothing to exchange it for, so there it stays.
async fn trade(settings: &Settings, timeout_ms: u32) -> Result<Settings, Failure> {
    if settings.is_device() {
        return api::usage(settings).await.map(|_| settings.clone());
    }
    let device = NewDevice {
        name: devices::own_name(),
        token: wanted_token(),
    };
    match api::add_device(settings, &device, timeout_ms).await {
        Ok(made) => Ok(Settings {
            token: made.token,
            ..settings.clone()
        }),
        Err(Failure::NotFound) => Ok(settings.clone()),
        Err(failure) => Err(failure),
    }
}

/// For the form. A Mac that cannot note a new device, as with a full disk, still lets in who
/// has the main token, which is exchanged later.
pub async fn submit(settings: &Settings, timeout_ms: u32) -> Result<Settings, Failure> {
    match trade(settings, timeout_ms).await {
        Err(Failure::Refused(_)) if !Settings::load().is_device() => {
            api::usage(settings).await.map(|_| settings.clone())
        }
        result => result,
    }
}

/// While the app is open, after an exchange that has failed.
pub async fn trade_again(settings: &Settings) {
    let before = Settings::load();
    if let Ok(new) = trade(settings, HEALTH_TIMEOUT_MS).await {
        keep(&before, &new).await;
    }
}

/// Saves what came of it, unless another tab has changed the token since `before`. Whichever
/// token is not needed any more is signed out.
pub async fn keep(before: &Settings, new: &Settings) {
    let stored = Settings::load().token;
    if stored != before.token {
        // Two tabs may have asked for the same one.
        if stored != new.token {
            storage::set(WANTED_KEY, "");
            drop_device(new).await;
        }
        return;
    }
    new.save();
    if new.is_device() {
        storage::set(WANTED_KEY, "");
    }
    if new.token == before.token {
        return;
    }
    if new.base == before.base {
        drop_device(before).await;
    }
    // Both tabs may have found the old token.
    sleep(SETTLE_MS).await;
    if Settings::load().token != new.token {
        drop_device(new).await;
    }
}

async fn drop_device(settings: &Settings) {
    if settings.is_device() {
        let _ = api::sign_out(settings, "this").await;
    }
}

/// Opens the app. Devices that signed in when there was only the main token exchange it now.
pub fn enter(settings: Settings, gate: RwSignal<Gate>) {
    if settings.token.is_empty() {
        return gate.set(Gate::SignIn);
    }
    let before = Settings::load();
    if settings.is_device() && settings == before {
        return gate.set(Gate::Ready);
    }
    gate.set(Gate::Entering);
    spawn_local(async move {
        match trade(&settings, HEALTH_TIMEOUT_MS).await {
            Ok(new) => keep(&before, &new).await,
            Err(Failure::Unauthorized) => {
                let mut stored = Settings::load();
                if stored.token == settings.token {
                    stored.forget_token();
                }
                if stored.token.is_empty() {
                    return gate.set(Gate::Rejected);
                }
            }
            // It works as it is, and the next start tries again.
            Err(_) if Settings::load().token.is_empty() && before.token.is_empty() => {
                settings.save();
            }
            Err(_) => {}
        }
        gate.set(if Settings::load().token.is_empty() {
            Gate::SignIn
        } else {
            Gate::Ready
        });
    });
}

/// Signs in with the token of a link if this device turns out to be signed out.
pub fn fall_back(token: String, gate: RwSignal<Gate>) {
    spawn_local(async move {
        let tested = Settings::load();
        if api::usage(&tested).await.err() != Some(Failure::Unauthorized) {
            return;
        }
        let mut stored = Settings::load();
        if stored.token == tested.token || stored.token.is_empty() {
            stored.forget_token();
            enter(Settings { token, ..stored }, gate);
        } else if gate.get_untracked() != Gate::Ready {
            // Another tab has signed in meanwhile.
            gate.set(Gate::Ready);
        }
    });
}

/// Tells the Mac, if it can be reached, that this device is leaving. Its token may be known
/// only to another tab, or be on its way.
pub fn leave(settings: Settings) {
    let stored = Settings::load();
    let wanted = storage::get(WANTED_KEY).map(|token| Settings {
        token,
        ..settings.clone()
    });
    storage::set(WANTED_KEY, "");
    spawn_local(async move {
        push::leave(&settings).await;
        drop_device(&settings).await;
        if stored != settings {
            drop_device(&stored).await;
        }
        if let Some(wanted) = wanted {
            drop_device(&wanted).await;
        }
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    /// Without a usable token.
    None,
    /// Nobody is signed in yet.
    New(String),
    /// Its token is the saved one.
    Same,
    /// This device has a token of its own, which most likely still works.
    Spare(String),
    Ask,
}

fn judge(saved: &str, token: &str) -> Link {
    if check_token(token).is_err() {
        Link::None
    } else if saved.is_empty() {
        Link::New(token.to_owned())
    } else if saved == token {
        Link::Same
    } else if saved.starts_with(DEVICE_TOKEN_PREFIX) {
        Link::Spare(token.to_owned())
    } else {
        Link::Ask
    }
}

/// Handles the link the page was opened with, or has just been sent to. The token leaves
/// the address bar and the history in any case; `back_to` takes its place.
pub fn follow(back_to: &str, offered: RwSignal<Option<String>>) -> Link {
    let Some(token) = token_from(&fragment()) else {
        return Link::None;
    };
    set_fragment(back_to);
    let link = judge(&Settings::load().token, &token);
    if link == Link::Ask {
        offered.set(Some(token));
    }
    link
}

/// Where the page was before a `hashchange`, as a fragment without a token.
pub fn place_before(event: &web_sys::HashChangeEvent) -> String {
    fragment_of(&event.old_url())
}

fn fragment_of(url: &str) -> String {
    match url.split_once('#') {
        Some((_, place)) if token_from(place).is_none() => format!("#{place}"),
        _ => "#/".into(),
    }
}

/// Asks before the `offered` token replaces the saved one.
#[component]
pub fn ReplaceToken(
    offered: RwSignal<Option<String>>,
    #[prop(into)] on_replaced: Callback<String>,
) -> impl IntoView {
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if offered.with(Option::is_some) && !dialog.open() {
            crate::dom::show_modal(&dialog);
        } else if offered.with(Option::is_none) && dialog.open() {
            dialog.close();
        }
    });
    let replace = move |_| {
        if let Some(token) = offered.get_untracked() {
            offered.set(None);
            on_replaced.run(token);
        }
    };
    view! {
        <dialog class="dialog" node_ref=dialog aria-labelledby="replace-title" aria-describedby="replace-text"
            on:close=move |_| offered.set(None)
        >
            <div class="dialog-head">
                <h2 id="replace-title">"Replace the saved token on this device?"</h2>
            </div>
            <p id="replace-text">
                "A link brought another access token. Replace yours only if you opened that link yourself to sign in."
            </p>
            // First, so that it has the focus and Enter means no.
            <button type="button" class="button" autofocus on:click=move |_| offered.set(None)>"Cancel"</button>
            <button type="button" class="button is-quiet" on:click=replace>"Replace the token"</button>
        </dialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_first_token_is_taken_silently() {
        for (saved, token, link) in [
            ("", "abc", Link::New("abc".into())),
            ("abc", "abc", Link::Same),
            ("device-1", "abc", Link::Spare("abc".into())),
            ("abc", "xyz", Link::Ask),
            ("abc", "ABC", Link::Ask),
            ("", "", Link::None),
            ("abc", "", Link::None),
            ("abc", "a b", Link::None),
        ] {
            assert_eq!(judge(saved, token), link, "{saved:?} {token:?}");
        }
    }

    #[test]
    fn the_page_stays_where_it_was() {
        for (url, place) in [
            ("https://x.example/#/app/1-2", "#/app/1-2"),
            ("https://x.example/", "#/"),
            ("https://x.example/#token=abc", "#/"),
            ("https://x.example/#/app/1-2?token=abc", "#/"),
        ] {
            assert_eq!(fragment_of(url), place, "{url}");
        }
    }
}
