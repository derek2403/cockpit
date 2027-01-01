//! Notifications on this device while no page is open. The daemon sends them and
//! `assets/sw.js` shows them.

use js_sys::{JSON, Reflect};
use leptos::prelude::*;
use protocol::{Notices, PushKey, PushTarget};
use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{
    MessageEvent, Notification, NotificationPermission, PushSubscription,
    PushSubscriptionOptionsInit, ServiceWorkerContainer, ServiceWorkerRegistration,
};

use crate::api::{self, Failure, REQUEST_TIMEOUT_MS};
use crate::dom::{listen, media, storage};
use crate::route::Route;
use crate::settings::Settings;
use crate::state::{Cockpit, use_cockpit};

/// The key of the daemon this device has subscribed to; absent when notifications are off.
const KEY: &str = "cockpit.push-key";

const BLOCKED: &str = "Notifications are blocked. Allow them for cockpit in the settings of \
                       the browser or the device.";
const NOT_SUBSCRIBED: &str = "This device could not be registered for notifications.";

fn workers() -> Option<ServiceWorkerContainer> {
    let navigator = window().navigator();
    Reflect::has(&navigator, &"serviceWorker".into())
        .unwrap_or(false)
        .then(|| navigator.service_worker())
}

/// Why this page cannot have notifications, if so.
pub(crate) fn missing() -> Option<&'static str> {
    let has = |name: &str| Reflect::has(&window(), &name.into()).unwrap_or(false);
    if workers().is_some() && has("PushManager") && has("Notification") {
        return None;
    }
    let agent = window().navigator().user_agent().unwrap_or_default();
    // Safari on an iPad calls itself a Mac.
    let mobile = agent.contains("iPhone")
        || agent.contains("iPad")
        || (agent.contains("Macintosh") && window().navigator().max_touch_points() > 1);
    let app = media("(display-mode: standalone)");
    Some(needed(window().is_secure_context(), mobile, app))
}

fn needed(secure: bool, mobile: bool, app: bool) -> &'static str {
    match (secure, mobile, app) {
        (false, ..) => "This needs an https address, such as the one from tailscale serve.",
        (_, true, false) => {
            "On an iPad or iPhone, add cockpit to the home screen and open it from there."
        }
        (_, true, true) => "This needs iPadOS or iOS 16.4 or later.",
        _ => "This browser has no notifications from websites. A private window has none either.",
    }
}

pub(crate) fn is_on() -> bool {
    storage::get(KEY).is_some()
        && missing().is_none()
        && Notification::permission() == NotificationPermission::Granted
}

async fn send<T: DeserializeOwned>(
    settings: &Settings,
    method: &str,
    path: &str,
    json: Option<String>,
) -> Result<T, String> {
    api::exchange(settings, method, path, json, REQUEST_TIMEOUT_MS)
        .await
        .map_err(|failure| match failure {
            Failure::NotFound => format!(
                "cockpit on {} is too old for this. Update it.",
                crate::host::current().name
            ),
            failure => failure.message(),
        })
}

fn json(value: &impl Serialize) -> Option<String> {
    serde_json::to_string(value).ok()
}

async fn subscription() -> Option<PushSubscription> {
    let registration = JsFuture::from(workers()?.get_registration()).await.ok()?;
    let registration: ServiceWorkerRegistration = registration.dyn_into().ok()?;
    let found = registration.push_manager().ok()?.get_subscription().ok()?;
    JsFuture::from(found).await.ok()?.dyn_into().ok()
}

/// Subscribes to pushes signed with `key`, or returns the subscription there is.
async fn subscribe(key: &str) -> Result<PushSubscription, JsValue> {
    let workers = workers().ok_or(JsValue::NULL)?;
    JsFuture::from(workers.register("/sw.js")).await?;
    if let Some(current) = subscription().await {
        if storage::get(KEY).as_deref() == Some(key) {
            return Ok(current);
        }
        JsFuture::from(current.unsubscribe()?).await?;
    }
    let ready: ServiceWorkerRegistration = JsFuture::from(workers.ready()?).await?.dyn_into()?;
    let options = PushSubscriptionOptionsInit::new();
    options.set_user_visible_only(true);
    options.set_application_server_key(&key.into());
    let made = ready.push_manager()?.subscribe_with_options(&options)?;
    JsFuture::from(made).await?.dyn_into()
}

/// Makes sure that the browser is subscribed and that the daemon knows. A `renewal` stops
/// when notifications are turned off meanwhile.
pub(crate) async fn register(settings: &Settings, renewal: bool) -> Result<(), String> {
    let ended = || renewal && storage::get(KEY).is_none();
    let PushKey { public_key } = send(settings, "GET", "/api/push", None).await?;
    if ended() {
        return Ok(());
    }
    let subscription = subscribe(&public_key)
        .await
        .map_err(|_| NOT_SUBSCRIBED.to_owned())?;
    let body = JSON::stringify(&subscription).map_err(|_| NOT_SUBSCRIBED.to_owned())?;
    send::<()>(settings, "POST", "/api/push", Some(body.into())).await?;
    if !ended() {
        storage::set(KEY, &public_key);
    }
    Ok(())
}

/// Asks for permission. Call it straight from the click, or Safari refuses.
pub(crate) fn ask() -> impl Future<Output = Result<(), String>> {
    let asked = Notification::request_permission();
    async move {
        if let Ok(asked) = asked {
            let _ = JsFuture::from(asked).await;
        }
        match Notification::permission() {
            NotificationPermission::Granted => Ok(()),
            NotificationPermission::Denied => Err(BLOCKED.into()),
            _ => Err("Notifications stay off until you allow them.".into()),
        }
    }
}

/// Ends notifications on this device before the token is forgotten.
pub async fn leave(settings: &Settings) {
    if storage::get(KEY).is_some() {
        end(settings).await;
    }
}

/// Works without the daemon too: that notices with the next notification it sends.
pub(crate) async fn end(settings: &Settings) {
    storage::set(KEY, "");
    let Some(subscription) = subscription().await else {
        return;
    };
    let target = PushTarget {
        endpoint: subscription.endpoint(),
    };
    if let Ok(ended) = subscription.unsubscribe() {
        let _ = JsFuture::from(ended).await;
    }
    let _ = send::<()>(settings, "DELETE", "/api/push", json(&target)).await;
}

async fn test(settings: &Settings) -> Result<(), String> {
    let subscription = subscription().await.ok_or(NOT_SUBSCRIBED)?;
    let target = PushTarget {
        endpoint: subscription.endpoint(),
    };
    send(settings, "POST", "/api/push/test", json(&target)).await
}

/// The terminal in the address with which a notification has opened the page, which goes
/// from there: `/?terminal=2#/app`.
fn terminal_in_address() -> Option<u32> {
    let location = window().location();
    let search = location.search().ok()?;
    let number = terminal_in(&search)?;
    let rest = location.pathname().ok()? + &location.hash().ok()?;
    let history = window().history().ok()?;
    let _ = history.replace_state_with_url(&JsValue::NULL, "", Some(&rest));
    Some(number)
}

fn terminal_in(search: &str) -> Option<u32> {
    search.strip_prefix("?terminal=")?.parse().ok()
}

/// Renews the subscription, as browser and daemon can both lose it, and opens the chat of
/// a notification that was clicked.
pub fn watch(cockpit: Cockpit) {
    if let Some(number) = terminal_in_address() {
        let folder = cockpit.route.with_untracked(|route| route.folder.clone());
        cockpit.tabs.show_number(cockpit, folder, number);
    }
    let Some(workers) = workers() else { return };
    listen(&workers, "message", move |event| {
        let event: MessageEvent = event.unchecked_into();
        let field = |name: &str| Reflect::get(&event.data(), &name.into()).ok();
        let terminal = field("terminal").and_then(|number| number.as_f64());
        let chat = field("chat");
        let route = chat.and_then(|chat| chat.as_string());
        let route = route.map(|fragment| Route::parse(&fragment));
        if let (Some(route), Some(number)) = (&route, terminal) {
            let folder = route.folder.clone();
            return cockpit.tabs.show_number(cockpit, folder, number as u32);
        }
        if let Some(Route {
            folder: Some(folder),
            session,
        }) = route
        {
            cockpit.sidebar_open.set(false);
            cockpit.navigate(folder, session, false);
        }
    });
    if is_on() {
        let settings = cockpit.settings.get_value();
        spawn_local(async move {
            let _ = register(&settings, true).await;
        });
    }
}

#[component]
pub fn PushChoice() -> impl IntoView {
    let cockpit = use_cockpit();
    let missing = missing();
    let on = RwSignal::new(is_on());
    let busy = RwSignal::new(false);
    let said = RwSignal::new(None::<String>);
    let toggle = move |_| {
        if missing.is_some() || busy.get_untracked() {
            return;
        }
        said.set(None);
        busy.set(true);
        let settings = cockpit.settings.get_value();
        if on.get_untracked() {
            on.set(false);
            return spawn_local(async move {
                end(&settings).await;
                busy.try_set(false);
            });
        }
        let asked = ask();
        spawn_local(async move {
            let result = match asked.await {
                Ok(()) => register(&settings, false).await,
                refused => refused,
            };
            busy.try_set(false);
            on.try_set(result.is_ok());
            said.try_set(result.err());
        });
    };
    let try_it = move |_| {
        busy.set(true);
        said.set(None);
        let settings = cockpit.settings.get_value();
        spawn_local(async move {
            let result = test(&settings).await;
            busy.try_set(false);
            said.try_set(Some(result.err().unwrap_or("Sent.".into())));
        });
    };
    view! {
        <div class="push-choice">
            <button
                type="button"
                class="switch-row"
                role="switch"
                aria-checked=move || on.get().to_string()
                aria-describedby="push-note"
                disabled=missing.is_some()
                on:click=toggle
            >
                <span class="switch-text">
                    <b>"Notify this device when a chat finishes"</b>
                    <span>"Also while cockpit is closed"</span>
                </span>
                <span class="switch"></span>
            </button>
            <Show when=move || on.get()>
                <button type="button" class="button is-small" disabled=busy on:click=try_it>"Send a test"</button>
            </Show>
            <Show when=move || on.get()><TerminalChoice /></Show>
            <p id="push-note" class="muted" role="status">
                {move || said.get().or(missing.map(Into::into))}
            </p>
        </div>
    }
}

/// Whether the end of a long command in a terminal is told. The daemon decides what it
/// sends, so this is one choice for all devices.
#[component]
fn TerminalChoice() -> impl IntoView {
    const PATH: &str = "/api/journal/notices";
    let cockpit = use_cockpit();
    // Not known with a daemon that cannot do it, and then there is no switch.
    let notices = RwSignal::new(None::<Notices>);
    let error = RwSignal::new(None::<String>);
    let ask = move |wanted: Option<Notices>| {
        let settings = cockpit.settings.get_value();
        spawn_local(async move {
            let method = if wanted.is_some() { "PUT" } else { "GET" };
            match send(&settings, method, PATH, wanted.and_then(|w| json(&w))).await {
                Ok(now) => drop(notices.try_set(Some(now))),
                Err(message) if wanted.is_some() => drop(error.try_set(Some(message))),
                Err(_) => {}
            }
        });
    };
    ask(None);
    let toggle = move |_| {
        error.set(None);
        let terminal = notices.with_untracked(|now| now.is_some_and(|now| !now.terminal));
        ask(Some(Notices { terminal }));
    };
    view! {
        <Show when=move || notices.with(Option::is_some)>
            <button
                type="button"
                class="switch-row"
                role="switch"
                aria-checked=move || notices.get().is_some_and(|now| now.terminal).to_string()
                on:click=toggle
            >
                <span class="switch-text">
                    <b>"Also when a long terminal command finishes"</b>
                    <span>"After 30 seconds or more, if no device shows it. Counts for all your devices."</span>
                </span>
                <span class="switch"></span>
            </button>
        </Show>
        {move || error.get().map(|text| view! { <p class="is-error" role="alert">{text}</p> })}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notification_names_a_terminal() {
        assert_eq!(terminal_in("?terminal=3"), Some(3));
        for other in ["", "?", "?terminal=", "?terminal=x", "?terminal=-1", "?a=3"] {
            assert_eq!(terminal_in(other), None, "{other}");
        }
    }

    #[test]
    fn what_is_missing() {
        assert!(needed(false, true, false).contains("https"));
        assert!(needed(true, true, false).contains("home screen"));
        assert!(needed(true, true, true).contains("16.4"));
        assert!(needed(true, false, false).contains("browser"));
    }
}
