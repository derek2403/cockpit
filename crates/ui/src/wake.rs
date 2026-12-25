//! Waking the Mac for scheduled prompts: a row below their list. Until it is allowed, it
//! shows what to run on the Mac.

use leptos::prelude::*;
use protocol::{SetWake, WakeStatus};
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, Failure, REQUEST_TIMEOUT_MS};
use crate::copy::CopyButton;
use crate::dom::{is_hidden, listen, local_clock, local_minute};
use crate::state::{Cockpit, use_cockpit};

const DAY: u64 = 24 * 3_600_000;

#[derive(Clone, Copy)]
pub struct Wake {
    /// `None` until known, and with a daemon that cannot do it.
    status: RwSignal<Option<WakeStatus>>,
    /// Asking makes the daemon look at the permission, so it is only done while it shows.
    shown: StoredValue<bool>,
}

async fn call(cockpit: Cockpit, wanted: Option<SetWake>) -> Result<WakeStatus, Failure> {
    let settings = cockpit
        .settings
        .try_get_value()
        .ok_or(Failure::Unreachable)?;
    let method = if wanted.is_some() { "PUT" } else { "GET" };
    let json = wanted.and_then(|wanted| serde_json::to_string(&wanted).ok());
    let result = api::exchange(&settings, method, "/api/wake", json, REQUEST_TIMEOUT_MS).await;
    result.inspect_err(|failure| cockpit.check(failure))
}

impl Wake {
    pub fn new() -> Self {
        Self {
            status: RwSignal::new(None),
            shown: StoredValue::new(false),
        }
    }

    pub fn refresh(self, cockpit: Cockpit) {
        if !self.shown.get_value() || is_hidden() {
            return;
        }
        spawn_local(async move {
            if let Ok(status) = call(cockpit, None).await {
                self.status.try_set(Some(status));
            }
        });
    }
}

/// `time` is that of the clock, and `date` has the day as well.
fn words(status: &WakeStatus, now: u64, time: &str, date: &str) -> String {
    match status.next_ms {
        _ if !status.on => "Off. Prompts wait until the Mac is awake".into(),
        Some(at) if at < now + DAY => format!("Wakes at {time}"),
        Some(_) => format!("Wakes on {date}"),
        None => "No wake time is needed right now".into(),
    }
}

#[component]
pub fn WakeRow() -> impl IntoView {
    let cockpit = use_cockpit();
    let wake = cockpit.wake;
    wake.shown.set_value(true);
    on_cleanup(move || {
        wake.shown.try_set_value(false);
    });
    wake.refresh(cockpit);
    // Back from the terminal, where it may have been allowed.
    listen(&document(), "visibilitychange", move |_| {
        wake.refresh(cockpit)
    });
    // Only this decides what is there, so that the switch keeps the focus.
    let allowed = Memo::new(move |_| wake.status.with(|s| s.as_ref().map(|s| s.allowed)));
    view! {
        {move || allowed.get().map(|allowed| if allowed {
            view! { <WakeSwitch /> }.into_any()
        } else {
            view! { <AllowWake /> }.into_any()
        })}
    }
}

#[component]
fn AllowWake() -> impl IntoView {
    let cockpit = use_cockpit();
    let status = cockpit.wake.status;
    let command = status.with_untracked(|s| s.as_ref().map(|s| s.command.clone()));
    let busy = RwSignal::new(false);
    let said = RwSignal::new(None::<String>);
    let check = move |_| {
        busy.set(true);
        said.set(None);
        spawn_local(async move {
            let result = call(cockpit, None).await;
            busy.try_set(false);
            match result {
                Ok(new) => {
                    if !new.allowed {
                        said.try_set(Some("Not allowed yet.".into()));
                    }
                    status.try_set(Some(new));
                }
                Err(failure) => {
                    said.try_set(Some(failure.message()));
                }
            }
        });
    };
    view! {
        <section class="wake" aria-label="Wake the Mac">
            <p>"To let the Mac wake up for scheduled prompts, run this once in a terminal on the Mac:"</p>
            {command.filter(|command| !command.is_empty()).map(|command| view! {
                <div class="wake-command">
                    <code>{command.clone()}</code>
                    <CopyButton text=command label="Copy the command" />
                </div>
            })}
            <div class="wake-check">
                <button type="button" class="button is-small" disabled=busy on:click=check>"Check again"</button>
                <span role="status">{said}</span>
            </div>
        </section>
    }
}

#[component]
fn WakeSwitch() -> impl IntoView {
    let cockpit = use_cockpit();
    let status = cockpit.wake.status;
    let error = RwSignal::new(None::<String>);
    let is_on = move || status.with(|s| s.as_ref().is_some_and(|s| s.on));
    let toggle = move |_| {
        let on = !untrack(is_on);
        let show = move |on| {
            status.try_update(|s| {
                if let Some(s) = s {
                    s.on = on;
                }
            });
        };
        show(on);
        error.set(None);
        spawn_local(async move {
            match call(cockpit, Some(SetWake { on })).await {
                Ok(new) => drop(status.try_set(Some(new))),
                Err(failure) => {
                    show(!on);
                    error.try_set(Some(failure.message()));
                }
            }
        });
    };
    let line = move || {
        let now = cockpit.now.get();
        status.with(|s| {
            let s = s.as_ref()?;
            let at = s.next_ms.unwrap_or_default();
            Some(words(s, now, &local_clock(at), &local_minute(at)))
        })
    };
    let problem = move || {
        error.get().or_else(|| {
            let problem = status.with(|s| s.as_ref()?.problem.clone())?;
            Some(format!("The Mac may not wake in time: {problem}"))
        })
    };
    view! {
        <section class="wake" aria-label="Wake the Mac">
            <button type="button" class="switch-row" role="switch" aria-checked=move || is_on().to_string() on:click=toggle>
                <span class="switch-text">
                    <b>"Wake the Mac for scheduled prompts"</b>
                    <span>{line}</span>
                </span>
                <i class="switch" aria-hidden="true"></i>
            </button>
            {move || problem().map(|problem| view! { <p class="is-error" role="status">{problem}</p> })}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn when_it_wakes() {
        let say = |on, next_ms| {
            let status = WakeStatus {
                on,
                next_ms,
                ..WakeStatus::default()
            };
            words(&status, 1_000, "08:58", "Dec 26, 2026, 08:58")
        };
        assert_eq!(say(true, Some(2_000)), "Wakes at 08:58");
        assert_eq!(say(true, Some(DAY + 2_000)), "Wakes on Dec 26, 2026, 08:58");
        assert!(say(true, None).starts_with("No wake time"));
        assert!(say(false, Some(2_000)).starts_with("Off"));
    }
}
