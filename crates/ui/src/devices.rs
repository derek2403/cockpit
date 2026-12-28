//! The devices that are signed in, among the settings, and what this one calls itself.

use leptos::html;
use leptos::prelude::*;
use protocol::DeviceInfo;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, Failure};
use crate::dom::media;
use crate::format::plural;
use crate::state::use_cockpit;

/// Such as `iPad app` or `Mac · Safari`.
pub fn own_name() -> String {
    let navigator = window().navigator();
    let agent = navigator.user_agent().unwrap_or_default();
    let app = media("(display-mode: standalone)");
    name(&agent, navigator.max_touch_points() > 1, app)
}

fn name(agent: &str, touch: bool, app: bool) -> String {
    let first = |known: &[(&str, &'static str)]| {
        let found = known.iter().find(|(sign, _)| agent.contains(sign));
        found.map(|(_, name)| *name)
    };
    let device = match first(&[
        ("iPad", "iPad"),
        ("iPhone", "iPhone"),
        ("Macintosh", "Mac"),
        ("Android", "Android"),
        ("Windows", "Windows"),
        ("CrOS", "Chromebook"),
        ("Linux", "Linux"),
    ]) {
        // Safari on an iPad calls itself a Mac.
        Some("Mac") if touch => "iPad",
        Some(device) => device,
        None => "Device",
    };
    if app {
        return format!("{device} app");
    }
    // Most also name those they descend from.
    let browser = first(&[
        ("Edg", "Edge"),
        ("OPR/", "Opera"),
        ("Firefox/", "Firefox"),
        ("FxiOS/", "Firefox"),
        ("CriOS/", "Chrome"),
        ("Chrome/", "Chrome"),
        ("Safari/", "Safari"),
    ]);
    browser.map_or(device.into(), |browser| {
        format!("{device} \u{b7} {browser}")
    })
}

fn describe(device: &DeviceInfo, now_ms: u64) -> String {
    const MINUTE: u64 = 60_000;
    if device.is_this {
        return "This device".into();
    }
    if device.is_active {
        return "Active now".into();
    }
    let minutes = now_ms.saturating_sub(device.seen_ms) / MINUTE;
    let (count, unit) = match minutes {
        0..60 => (minutes.max(1), "minute"),
        60..1_440 => (minutes / 60, "hour"),
        _ => (minutes / 1_440, "day"),
    };
    format!("Last used {} ago", plural(count as u32, unit))
}

#[derive(Clone, PartialEq)]
enum Ask {
    One(String),
    Others,
}

#[component]
pub fn Devices(#[prop(into)] on_leave: Callback<()>) -> impl IntoView {
    let cockpit = use_cockpit();
    // `None` until known, and with a daemon that knows no devices.
    let list = RwSignal::new(None::<Vec<DeviceInfo>>);
    let asking = RwSignal::new(None::<Ask>);
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);

    let call = move |ask: Option<Ask>| {
        let settings = cockpit.settings.get_value();
        error.set(None);
        busy.set(true);
        spawn_local(async move {
            let mut answer = match &ask {
                None => api::devices(&settings).await,
                Some(Ask::One(id)) => api::sign_out(&settings, id).await,
                Some(Ask::Others) => api::sign_out_others(&settings).await,
            };
            if ask.is_some() && answer == Err(Failure::NotFound) {
                // It was signed out elsewhere meanwhile.
                answer = api::devices(&settings).await;
            }
            busy.try_set(false);
            asking.try_set(None);
            match answer {
                Ok(devices) => drop(list.try_set(Some(devices))),
                Err(Failure::NotFound) => {}
                Err(failure) => {
                    error.try_set(Some(failure.message()));
                    cockpit.check(&failure);
                }
            }
        });
    };
    call(None);

    let row = move |device: DeviceInfo| {
        let name = StoredValue::new(device.name.clone());
        let ask = StoredValue::new(Ask::One(device.id.clone()));
        let is_this = device.is_this;
        let label = format!("Sign out {}", device.name);
        view! {
            <li>
                <div>
                    <strong>{device.name.clone()}</strong>
                    <span>{move || describe(&device, cockpit.now.get())}</span>
                </div>
                <button type="button" class="button is-small" aria-label=label on:click=move |_| asking.set(Some(ask.get_value()))>
                    "Sign out"
                </button>
                <Show when=move || asking.get() == Some(ask.get_value())>
                    <SignOut
                        title=format!("Sign out \u{201c}{}\u{201d}?", name.get_value())
                        note=if is_this { "The access token brings it back." } else { "It is cut off at once." }
                        asking=asking
                        busy=busy
                        on_yes=move |()| if is_this { on_leave.run(()) } else { call(Some(ask.get_value())) }
                    />
                </Show>
            </li>
        }
    };
    view! {
        <Show when=move || list.with(Option::is_some) || error.with(Option::is_some)>
            <section class="devices" aria-labelledby="devices-title">
                <h3 id="devices-title">"Devices"</h3>
                {move || error.get().map(|error| view! { <p class="is-error" role="alert">{error}</p> })}
                <ul>{move || list.get().unwrap_or_default().into_iter().map(row).collect_view()}</ul>
                <Show when=move || list.with(|list| list.as_ref().is_some_and(|list| list.len() > 1))>
                    <div class="devices-rest">
                        <button type="button" class="button is-small" on:click=move |_| asking.set(Some(Ask::Others))>
                            "Sign out all other devices"
                        </button>
                        <Show when=move || asking.get() == Some(Ask::Others)>
                            <SignOut
                                title="Sign out all others?".to_owned()
                                note="They are cut off at once."
                                asking=asking
                                busy=busy
                                on_yes=move |()| call(Some(Ask::Others))
                            />
                        </Show>
                    </div>
                </Show>
            </section>
        </Show>
    }
}

/// Over the row, like the question before a chat is deleted.
#[component]
fn SignOut(
    title: String,
    note: &'static str,
    asking: RwSignal<Option<Ask>>,
    busy: RwSignal<bool>,
    #[prop(into)] on_yes: Callback<()>,
) -> impl IntoView {
    // Not the other one: a key pressed once too often signs out nothing.
    let cancel = NodeRef::<html::Button>::new();
    Effect::new(move || {
        if let Some(cancel) = cancel.get() {
            let _ = cancel.focus();
        }
    });
    view! {
        <div class="session-ask" role="group" aria-label=title.clone()>
            <span role="status"><b>{title.clone()}</b><small>{note}</small></span>
            <button type="button" class="button is-small is-delete" disabled=busy on:click=move |_| on_yes.run(())>"Sign out"</button>
            <button type="button" class="button is-small" node_ref=cancel on:click=move |_| asking.set(None)>"Cancel"</button>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        const MAC: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)";
        let safari = format!("{MAC} Version/18.0 Safari/605.1.15");
        let chrome = format!("{MAC} Chrome/140.0.0.0 Safari/537.36");
        let edge = format!("{chrome} Edg/140.0.0.0");
        let iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) CriOS/140.0 Mobile/15E148 Safari/604.1";
        let android =
            "Mozilla/5.0 (Linux; Android 15; Pixel 9) Chrome/140.0.0.0 Mobile Safari/537.36";
        for (agent, touch, app, expected) in [
            (safari.as_str(), false, false, "Mac \u{b7} Safari"),
            (&safari, true, false, "iPad \u{b7} Safari"),
            (MAC, true, true, "iPad app"),
            (&safari, false, true, "Mac app"),
            (&chrome, false, false, "Mac \u{b7} Chrome"),
            (&edge, false, false, "Mac \u{b7} Edge"),
            (iphone, true, false, "iPhone \u{b7} Chrome"),
            (iphone, true, true, "iPhone app"),
            (android, true, false, "Android \u{b7} Chrome"),
            ("curl", false, false, "Device"),
        ] {
            assert_eq!(name(agent, touch, app), expected, "{agent}");
        }
    }

    #[test]
    fn last_use() {
        let mut device = DeviceInfo {
            id: "x".into(),
            name: "iPad".into(),
            created_ms: 0,
            seen_ms: 0,
            is_active: false,
            is_this: false,
        };
        let minute = 60_000;
        for (minutes, words) in [
            (0, "Last used 1 minute ago"),
            (59, "Last used 59 minutes ago"),
            (60, "Last used 1 hour ago"),
            (3 * 1_440, "Last used 3 days ago"),
        ] {
            assert_eq!(describe(&device, minutes * minute), words);
        }
        device.is_active = true;
        assert_eq!(describe(&device, 0), "Active now");
        device.is_this = true;
        assert_eq!(describe(&device, 0), "This device");
    }
}
