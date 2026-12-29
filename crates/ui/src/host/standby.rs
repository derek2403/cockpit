//! Copy times are per part. A failed attempt can still have an older good copy.
use leptos::prelude::*;
use protocol::HostKind;
use serde_json::Value;

use super::{Peer, Status, labels};
use crate::{
    dom::{local_clock, local_minute, local_time, now_ms, parse_local, sleep},
    format::age_words,
    header::HostBadge,
    icons::{Glyph, Icon, Logo},
    theme::ThemeButton,
};

const STALE: u64 = 30 * 60_000;

#[derive(Clone, PartialEq)]
struct Part {
    name: String,
    good: Option<u64>,
    icon: Glyph,
}

impl Part {
    fn stale(&self, now: u64) -> bool {
        self.good.is_some_and(|at| now.saturating_sub(at) > STALE)
    }
}

fn parts(status: &Value) -> Vec<Part> {
    let parts = &status["parts"];
    let part = |key: &str, name: &str, icon| {
        let at = &parts[key]["good_at"];
        Part {
            name: name.to_owned(),
            good: at.as_str().and_then(parse_local).or_else(|| at.as_u64()),
            icon,
        }
    };
    let mut rows = vec![
        part("claude", "Claude chats", Glyph::Chats),
        part("codex", "Codex data", Glyph::Terminal),
        part("cockpit", "cockpit state", Glyph::Settings),
    ];
    if let Some(map) = parts.as_object() {
        for key in map.keys() {
            if !matches!(key.as_str(), "claude" | "codex" | "cockpit") {
                rows.push(part(key, key, Glyph::Folder));
            }
        }
    }
    rows
}

#[derive(Clone)]
pub(super) struct Details {
    peer: Peer,
    since: Option<u64>,
    answered: Option<u64>,
    parts: Vec<Part>,
}

impl Details {
    pub(super) fn new(status: &Status, peer: Peer) -> Self {
        Self {
            peer,
            since: status.at_ms,
            answered: status.peer_last_seen_ms,
            parts: parts(&status.status),
        }
    }
}

#[component]
pub(super) fn Standby(
    active: HostKind,
    details: RwSignal<Option<Details>>,
    offline: RwSignal<bool>,
) -> impl IntoView {
    let peer = Memo::new(move |_| details.with(|d| d.as_ref().map(|d| d.peer.clone())));
    let now = RwSignal::new(now_ms());
    wasm_bindgen_futures::spawn_local(async move {
        loop {
            sleep(10_000).await;
            if now.try_set(now_ms()).is_some() {
                break;
            }
        }
    });
    let since = Memo::new(move |_| details.with(|d| d.as_ref().and_then(|d| d.since)));
    let answered = move || details.with(|d| d.as_ref().and_then(|d| d.answered));
    let rows = Memo::new(move |_| {
        details.with(|d| d.as_ref().map(|d| d.parts.clone()).unwrap_or_default())
    });
    let stale = Memo::new(move |_| rows.with(|rows| rows.iter().any(|row| row.stale(now.get()))));
    let host = labels(active);
    view! {
        {move || match peer.get() {
            None => view! {
                <main class="connect"><section class="connect-card">
                    <Logo />
                    <h1>"On standby"</h1>
                    <p>{format!("Work continues on {}.", host.name)}</p>
                </section></main>
            }.into_any(),
            Some(peer) => view! {
                <div class="standby">
                    <header class="topbar">
                        <div class="brand">
                            <Logo /><span class="wordmark">"cockpit"</span>
                            <HostBadge peer=peer.clone() standby=true offline=offline.into() />
                        </div>
                        <ThemeButton />
                    </header>
                    <main>
                        <section class="standby-summary">
                            <div>
                                <h1>{format!("{} is active", host.subject)}</h1>
                                <p>{move || since.get().map_or_else(|| "No switch recorded".to_owned(), |at| format!("Since {}", local_minute(at)))}</p>
                            </div>
                            {peer.link("button is-primary")}
                        </section>
                        <p class="standby-contact">
                            <Icon glyph=Glyph::Clock />
                            <span title=move || answered().map(local_time)>{move || match answered() {
                                Some(at) => format!("Last reply from {} {} · {}", host.name, age_words(now.get(), at), local_clock(at)),
                                None => format!("No reply from {} since startup", host.name),
                            }}</span>
                        </p>
                        <section class="standby-copies">
                            <h2>"Last good copies"</h2>
                            <Show when=move || stale.get()>
                                <p class="copy-warning" role="status">
                                    <Icon glyph=Glyph::Alert />"Some copies are more than 30 minutes old."
                                </p>
                            </Show>
                            <ul>
                                <For each=move || rows.get() key=|row| (row.name.clone(), row.good) let:row>
                                    {copy_row(row, now)}
                                </For>
                            </ul>
                        </section>
                    </main>
                </div>
            }.into_any(),
        }}
    }
}

fn copy_row(row: Part, now: RwSignal<u64>) -> impl IntoView {
    let good = row.good;
    let name = row.name.clone();
    let icon = row.icon;
    let stale = Memo::new(move |_| row.stale(now.get()));
    view! {
        <li class:is-stale=stale>
            <Icon glyph=icon />
            <span>{name}</span>
            <strong title=good.map(local_time)>
                <Show when=move || stale.get()><Icon glyph=Glyph::Alert /></Show>
                {move || good.map_or_else(|| "No good copy".to_owned(), |at| age_words(now.get(), at))}
            </strong>
        </li>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ages_use_the_last_success_even_if_the_latest_attempt_failed() {
        let rows = parts(&json!({"at":9000000, "parts":{
            "Developer/site":{"ok":false, "good_at":100},
            "Developer/other":{"good_at":null},
            "cockpit":{"good_at":200},
            "claude":{"good_at":300},
            "codex":{"good_at":400}
        }}));
        assert_eq!(rows.len(), 5);
        let site = rows
            .iter()
            .find(|row| row.name == "Developer/site")
            .unwrap();
        assert!(!site.stale(100 + STALE));
        assert!(site.stale(101 + STALE));
        assert_eq!(rows.iter().filter(|r| r.stale(101 + STALE)).count(), 1);
        assert_eq!(rows.iter().filter(|r| r.good.is_none()).count(), 1);
        assert!(parts(&Value::Null).iter().all(|row| row.good.is_none()));
    }
}
