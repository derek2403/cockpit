//! One daemon per page. Resolve it before mounting even the sign-in screen.
use std::cell::Cell;

use leptos::prelude::*;
use protocol::{Health, HostKind};
use wasm_bindgen_futures::spawn_local;

use crate::{
    api,
    dom::{page_origin, storage},
    settings::Settings,
};

thread_local! {
    static KIND: Cell<HostKind> = const { Cell::new(HostKind::Mac) };
}

pub fn is_mac() -> bool {
    KIND.get() == HostKind::Mac
}

pub struct Labels {
    pub name: &'static str,
    pub subject: &'static str,
    pub title: &'static str,
    pub this: &'static str,
    pub yours: &'static str,
    pub possessive: &'static str,
    pub connection_check: &'static str,
    pub example: &'static str,
    pub files: &'static str,
}

pub const fn labels(kind: HostKind) -> Labels {
    match kind {
        HostKind::Mac => Labels {
            name: "the Mac",
            subject: "The Mac",
            title: "Mac",
            this: "this Mac",
            yours: "your Mac",
            possessive: "Your Mac",
            connection_check: "the Mac is awake with cockpit running",
            example: "https://mac.tailnet.ts.net",
            files: "Files on the Mac",
        },
        HostKind::Server => Labels {
            name: "the server",
            subject: "The server",
            title: "Server",
            this: "the server",
            yours: "the server",
            possessive: "Your server",
            connection_check: "cockpit is running on the server",
            example: "https://server.tailnet.ts.net",
            files: "Files on the server",
        },
    }
}

pub fn current() -> Labels {
    labels(KIND.get())
}

pub fn select(kind: HostKind) {
    KIND.set(kind);
}

/// A separately published page may connect to different hosts. Remember each
/// origin independently so a lost connection still names the right machine.
pub async fn detect(settings: &Settings) -> HostKind {
    let origin = page_origin();
    let key = format!("cockpit.host.{}", settings.origin(&origin));
    match api::health(settings).await {
        Ok(Health { host, .. }) => {
            storage::set(
                &key,
                if host == HostKind::Server {
                    "server"
                } else {
                    "mac"
                },
            );
            host
        }
        Err(_)
            if settings.origin(&origin) == origin
                && leptos::prelude::document()
                    .query_selector("meta[name='cockpit-host'][content='server']")
                    .ok()
                    .flatten()
                    .is_some() =>
        {
            HostKind::Server
        }
        Err(_) if storage::get(&key).as_deref() == Some("server") => HostKind::Server,
        Err(_) => HostKind::Mac,
    }
}

#[derive(serde::Deserialize)]
struct Status {
    host: HostKind,
    active: HostKind,
    phase: String,
    peer_url: Option<String>,
    note: Option<String>,
    switch: Option<String>,
    split_with: Option<String>,
}

#[derive(Clone, PartialEq)]
enum Page {
    Work,
    Standby(HostKind),
    Split(String, String),
}

impl Status {
    fn page(&self) -> Page {
        if self.phase == "split" {
            Page::Split(
                self.switch.clone().unwrap_or_default(),
                self.split_with.clone().unwrap_or_default(),
            )
        } else if self.active != self.host {
            Page::Standby(self.active)
        } else {
            Page::Work
        }
    }
}

/// Keep the choice available even when the standby daemon serves no work
/// routes. A background poll must never remount an unchanged dashboard.
#[component]
pub(crate) fn HostPage(
    gate: RwSignal<crate::state::Gate>,
    on_change: Callback<Settings>,
) -> impl IntoView {
    let page = RwSignal::new(None::<Page>);
    let note = RwSignal::new(None::<String>);
    spawn_local(async move {
        while !page.is_disposed() {
            let status = api::exchange::<Status>(
                &Settings::load(),
                "GET",
                "/api/host",
                None,
                api::HEALTH_TIMEOUT_MS,
            )
            .await;
            if page.is_disposed() {
                return;
            }
            match status {
                Ok(status) => {
                    let next = Some(status.page());
                    if page.get_untracked() != next {
                        page.set(next);
                    }
                    if note.get_untracked() != status.note {
                        note.set(status.note);
                    }
                    if status.peer_url.is_none() {
                        return;
                    }
                }
                Err(api::Failure::Unauthorized) => {
                    gate.set(crate::state::Gate::Rejected);
                    return;
                }
                Err(_) if page.get_untracked().is_none() => page.set(Some(Page::Work)),
                Err(_) => {}
            }
            crate::dom::sleep(3000).await;
        }
    });
    view! {
        {move || match page.get() {
            None => view! { <main class="connect"><p role="status">"Connecting…"</p></main> }.into_any(),
            Some(Page::Work) => view! {
                <crate::app::Dashboard gate=gate on_change=on_change />
                {move || note.get().map(|message| view! {
                    <p class="peer-note" role="status">{message}</p>
                })}
            }.into_any(),
            Some(Page::Standby(active)) => view! {
                <main class="connect"><section class="connect-card">
                    <crate::icons::Logo />
                    <h1>"On standby"</h1>
                    <p>{format!("Work continues on {}.", labels(active).name)}</p>
                </section></main>
            }.into_any(),
            Some(Page::Split(switch, other)) => view! { <ChooseHost switch=switch other=other /> }.into_any(),
        }}
    }
}

#[component]
fn ChooseHost(switch: String, other: String) -> impl IntoView {
    let busy = RwSignal::new(false);
    let message = RwSignal::new(String::new());
    let choose = move |active: HostKind| {
        let body = serde_json::json!({"active":active, "switch":switch, "split_with":other});
        busy.set(true);
        message.set("Saving the choice…".into());
        spawn_local(async move {
            let result = api::exchange::<serde_json::Value>(
                &Settings::load(),
                "POST",
                "/api/host/resolve",
                Some(body.to_string()),
                api::REQUEST_TIMEOUT_MS,
            )
            .await;
            if result.is_ok() {
                message.try_set(format!("Restarting on {}…", labels(active).name));
            } else {
                busy.try_set(false);
                message.try_set(
                    "Could not confirm the choice. Check that both hosts are online and try again."
                        .into(),
                );
            }
        });
    };
    let mac = choose.clone();
    view! {
        <main class="connect"><section class="connect-card">
            <crate::icons::Logo />
            <h1>"Which host should continue?"</h1>
            <p>"The Mac and server have different switch histories. Both have paused new work. The other host will stay on standby."</p>
            <div class="connect-form">
                <button class="button" disabled=busy on:click=move |_| mac(HostKind::Mac)>"Continue on the Mac"</button>
                <button class="button" disabled=busy on:click=move |_| choose(HostKind::Server)>"Continue on the server"</button>
            </div>
            <p role="status">{message}</p>
        </section></main>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_asks_for_a_choice_even_on_the_host_that_thought_it_was_active() {
        for host in ["mac", "server"] {
            let status: Status = serde_json::from_value(serde_json::json!({
                "host":host, "active":host, "phase":"split", "switch":"one", "split_with":"two"
            }))
            .unwrap();
            assert!(status.page() == Page::Split("one".into(), "two".into()));
        }
    }

    #[test]
    fn labels_and_errors_follow_the_selected_daemon() {
        for (kind, label, heading) in [
            (HostKind::Server, "the server", "Server"),
            (HostKind::Mac, "the Mac", "Mac"),
        ] {
            select(kind);
            assert_eq!(current().name, label);
            assert_eq!(current().title, heading);
            assert_eq!(
                api::Failure::Unreachable.message(),
                format!("{} did not answer.", current().subject)
            );
            assert_eq!(is_mac(), kind == HostKind::Mac);
        }
    }
}
