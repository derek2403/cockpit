//! On the standby page: whether the server tells the devices when the Mac stops answering,
//! and whether this device is one of them.
use leptos::prelude::*;
use serde::Deserialize;
use wasm_bindgen_futures::spawn_local;

use crate::{api, push, settings::Settings};

/// `alert` in `GET /api/host`. Absent where nothing watches the Mac.
#[derive(Clone, PartialEq, Deserialize)]
pub(super) struct Status {
    on: bool,
    #[serde(default)]
    busy_ms: u64,
    #[serde(default)]
    idle_ms: u64,
    /// What ran on the Mac when it last answered, if anything.
    #[serde(default)]
    pub was: Option<String>,
}

fn wait(ms: u64) -> String {
    let (count, unit) = match ms {
        0..60_000 => (ms / 1000, "second"),
        _ => (ms / 60_000, "minute"),
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

fn when(busy_ms: u64, idle_ms: u64) -> String {
    format!(
        "After {} without an answer if it was at work, or {} if it was only kept awake. Not when it goes to sleep idle. Once, and again when it is back.",
        wait(busy_ms),
        wait(idle_ms)
    )
}

fn state(on: bool) -> &'static str {
    if on { "On" } else { "Off" }
}

#[component]
pub(super) fn AlertChoice(status: Memo<Option<Status>>, offline: RwSignal<bool>) -> impl IntoView {
    // What was pressed counts until the page has asked the server again.
    let chosen = RwSignal::new(None::<bool>);
    let busy = RwSignal::new(false);
    let said = RwSignal::new(None::<String>);
    let saved = move || status.with(|s| s.as_ref().map(|s| s.on));
    let on = Memo::new(move |_| chosen.get().or_else(saved).unwrap_or(false));
    Effect::new(move || {
        if chosen.get().is_some_and(|chosen| saved() == Some(chosen)) {
            chosen.set(None);
        }
    });
    let toggle = move |_| {
        if busy.get_untracked() {
            return;
        }
        let next = !on.get_untracked();
        busy.set(true);
        said.set(None);
        spawn_local(async move {
            let body = serde_json::json!({ "on": next }).to_string();
            let result = api::exchange::<serde_json::Value>(
                &Settings::load(),
                "PUT",
                "/api/host/alert",
                Some(body),
                api::REQUEST_TIMEOUT_MS,
            )
            .await;
            busy.try_set(false);
            match result {
                Ok(_) => drop(chosen.try_set(Some(next))),
                Err(failure) => drop(said.try_set(Some(failure.message()))),
            }
        });
    };
    let when = move || {
        status.with(|s| {
            s.as_ref()
                .map(|s| when(s.busy_ms, s.idle_ms))
                .unwrap_or_default()
        })
    };
    view! {
        <Show when=move || status.with(Option::is_some)>
            <section class="standby-alert">
                <button
                    type="button"
                    class="switch-row"
                    role="switch"
                    aria-checked=move || on.get().to_string()
                    aria-describedby="alert-note"
                    disabled=move || offline.get()
                    on:click=toggle
                >
                    <span class="switch-text">
                        <b>"Tell me when the Mac stops answering"</b>
                        <span>{when}</span>
                    </span>
                    <span class="switch-state" aria-hidden="true">{move || state(on.get())}</span>
                    <span class="switch"></span>
                </button>
                <p id="alert-note" class="muted" role="status">{said}</p>
                <ThisDevice />
            </section>
        </Show>
    }
}

/// The server can only tell a device that has allowed it, and each one has to do that
/// for itself. The dashboard has this switch in its settings, which are not here.
#[component]
fn ThisDevice() -> impl IntoView {
    let missing = push::missing();
    let on = RwSignal::new(push::is_on());
    let busy = RwSignal::new(false);
    let said = RwSignal::new(None::<String>);
    if on.get_untracked() {
        // Browser and server can both lose the subscription.
        spawn_local(async move {
            let _ = push::register(&Settings::load(), true).await;
        });
    }
    let toggle = move |_| {
        if missing.is_some() || busy.get_untracked() {
            return;
        }
        said.set(None);
        busy.set(true);
        let settings = Settings::load();
        if on.get_untracked() {
            on.set(false);
            return spawn_local(async move {
                push::end(&settings).await;
                busy.try_set(false);
            });
        }
        // Straight from the press, or Safari does not ask.
        let asked = push::ask();
        spawn_local(async move {
            let result = match asked.await {
                Ok(()) => push::register(&settings, false).await,
                refused => refused,
            };
            busy.try_set(false);
            on.try_set(result.is_ok());
            said.try_set(result.err());
        });
    };
    view! {
        <button
            type="button"
            class="switch-row"
            role="switch"
            aria-checked=move || on.get().to_string()
            aria-describedby="device-note"
            disabled=missing.is_some()
            on:click=toggle
        >
            <span class="switch-text">
                <b>"Notify this device"</b>
                <span>"Each device is switched on by itself. It also works while cockpit is closed."</span>
            </span>
            <span class="switch-state" aria-hidden="true">{move || state(on.get())}</span>
            <span class="switch"></span>
        </button>
        <p id="device-note" class="muted" role="status">
            {move || said.get().or(missing.map(Into::into))}
        </p>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_waits_are_said_in_whole_units() {
        assert_eq!(
            when(180_000, 1_800_000),
            "After 3 minutes without an answer if it was at work, or 30 minutes if it was \
             only kept awake. Not when it goes to sleep idle. Once, and again when it is back."
        );
        assert_eq!(wait(60_000), "1 minute");
        assert_eq!(wait(600), "0 seconds");
        assert_eq!(wait(1000), "1 second");
    }

    #[test]
    fn an_older_server_has_no_switch_and_a_newer_one_may_say_more() {
        let status: Status = serde_json::from_str(r#"{"on":false,"later":1}"#).unwrap();
        assert!(!status.on && status.was.is_none());
    }
}
