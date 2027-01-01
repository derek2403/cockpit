//! "While you were away": what happened since this device last had the page in sight. It
//! comes up by itself after a longer time, and as "Recent activity" from the palette.

mod clock;
mod digest;

use leptos::html;
use leptos::prelude::*;
use protocol::JournalEntry;
use send_wrapper::SendWrapper;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{Element, KeyboardEvent};

use crate::agent::{AgentMark, agent_name};
use crate::api::{self, Failure, REQUEST_TIMEOUT_MS};
use crate::dom::{is_hidden, listen, local_clock, local_minute, now_ms, sleep, storage};
use crate::icons::Icon;
use crate::panel::Side;
use crate::state::{Cockpit, Connection, use_cockpit};
use clock::{Period, is_due, is_typing};
use digest::{Go, Group, Mark, Row};

/// When the page was last in sight, on this device.
const SEEN: &str = "cockpit.last-seen";
/// The time away whose summary was not dismissed.
const PERIOD: &str = "cockpit.away";
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
/// After waking up it can take a while until the daemon can be reached.
const TRY_AGAIN_MS: u32 = 5_000;
/// Everything that asks for an answer before the page can be used again.
const DIALOGS: &str = "dialog[open], [aria-modal=\"true\"]";

#[derive(Clone)]
struct View {
    /// `None` for what was asked for.
    period: Option<Period>,
    /// `None` while it is fetched.
    rows: Option<Result<Vec<Row>, String>>,
}

#[derive(Clone, Copy)]
pub struct Away {
    /// The time away that is still to be told about.
    period: RwSignal<Option<Period>>,
    /// Waits for a good moment.
    ready: RwSignal<Option<View>>,
    view: RwSignal<Option<View>>,
    last_key: StoredValue<u64>,
}

async fn journal(cockpit: Cockpit, since: u64) -> Result<Vec<JournalEntry>, Failure> {
    let settings = cockpit
        .settings
        .try_get_value()
        .ok_or(Failure::Unreachable)?;
    let path = format!("/api/journal?since={since}");
    let result = api::exchange(&settings, "GET", &path, None, REQUEST_TIMEOUT_MS).await;
    result.inspect_err(|failure| cockpit.check(failure))
}

/// Ahead of everything on the page, such as a terminal, which lets no key get further.
fn listen_first(event: &'static str, handler: impl Fn(KeyboardEvent) + 'static) {
    let closure = Closure::<dyn Fn(KeyboardEvent)>::new(handler);
    let function = closure.as_ref().unchecked_ref();
    let _ = window().add_event_listener_with_callback_and_bool(event, function, true);
    let held = SendWrapper::new(closure);
    on_cleanup(move || {
        let closure = held.take();
        let function = closure.as_ref().unchecked_ref();
        let _ = window().remove_event_listener_with_callback_and_bool(event, function, true);
    });
}

fn is_there(selector: &str) -> bool {
    matches!(document().query_selector(selector), Ok(Some(_)))
}

impl Away {
    pub fn new() -> Self {
        Self {
            period: RwSignal::new(None),
            ready: RwSignal::new(None),
            view: RwSignal::new(None),
            last_key: StoredValue::new(0),
        }
    }

    fn watch(self, cockpit: Cockpit) {
        listen_first("keydown", move |event| {
            let is_modifier = matches!(&*event.key(), "Shift" | "Control" | "Alt" | "Meta");
            if event.key() == "Escape" {
                self.escape(&event);
            } else if !is_modifier {
                self.last_key.set_value(now_ms());
            }
        });
        // Keyboards on a screen, and dictation.
        listen_first("input", move |_| self.last_key.set_value(now_ms()));

        let kept = storage::get(PERIOD).and_then(|text| Period::read(&text, now_ms()));
        self.period.set(kept);
        // The clock ticks only while the page is visible, and at once when it becomes so.
        Effect::new(move || {
            cockpit.now.track();
            if !is_hidden() {
                self.in_sight();
            }
        });
        listen(&document(), "visibilitychange", move |_| {
            let (now, last) = (now_ms(), last_seen());
            // A page that was frozen before it could hear of it learns it only now.
            if is_hidden() && Period::ended(last, now).is_none() {
                storage::set(SEEN, &now.to_string());
            }
        });
        let online = Memo::new(move |_| cockpit.connection.get() == Connection::Online);
        Effect::new(move || {
            if let Some(period) = self.period.get().filter(|_| online.get()) {
                spawn_local(self.look_up(cockpit, period));
            }
        });
        Effect::new(move || {
            cockpit.now.track();
            if self.ready.with(Option::is_some) && self.is_good_moment() {
                self.view.set(self.ready.get_untracked());
                self.ready.set(None);
            }
        });
    }

    fn in_sight(self) {
        let (now, last) = (now_ms(), last_seen());
        if let Some(period) = Period::ended(last, now) {
            // The page may have been in sight too shortly to show the last one.
            let waits = (self.ready).try_update_untracked(Option::take).flatten();
            let untold = self.period.get_untracked();
            let period = period.with(untold.or(waits.and_then(|view| view.period)));
            storage::set(PERIOD, &period.write());
            self.period.set(Some(period));
        } else if !is_due(last, now) {
            return;
        }
        storage::set(SEEN, &now.to_string());
    }

    /// Fetches what happened in that time, until there is an answer.
    async fn look_up(self, cockpit: Cockpit, period: Period) {
        let is_current = || self.period.try_get_untracked() == Some(Some(period));
        while is_current() && cockpit.connection.get_untracked() == Connection::Online {
            let result = journal(cockpit, period.since).await;
            if !is_current() {
                return;
            }
            match result {
                Ok(entries) => {
                    let rows = digest::rows(entries);
                    self.period.set(None);
                    if rows.is_empty() {
                        self.forget(period);
                    } else {
                        self.ready.set(Some(View {
                            period: Some(period),
                            rows: Some(Ok(rows)),
                        }));
                    }
                    return;
                }
                // A daemon without a journal.
                Err(Failure::NotFound) => {
                    self.period.set(None);
                    return self.forget(period);
                }
                Err(_) => sleep(TRY_AGAIN_MS).await,
            }
        }
    }

    /// Not while somebody types or is busy with a dialog.
    fn is_good_moment(self) -> bool {
        let is_asked_for = self
            .view
            .with_untracked(|view| view.as_ref().is_some_and(|view| view.period.is_none()));
        !is_hidden()
            && !is_asked_for
            && !is_typing(self.last_key.get_value(), now_ms())
            && !is_there(DIALOGS)
            && !is_there(".has-keyboard")
    }

    /// It does not come back after a reload either.
    fn forget(self, period: Period) {
        if storage::get(PERIOD) == Some(period.write()) {
            storage::set(PERIOD, "");
        }
    }

    fn close(self) {
        if let Some(period) = self.view.get_untracked().and_then(|view| view.period) {
            self.forget(period);
        }
        self.view.set(None);
    }

    fn escape(self, event: &KeyboardEvent) {
        let target = event.target().and_then(|t| t.dyn_into::<Element>().ok());
        // There it belongs to the program that runs.
        let is_taken =
            target.is_some_and(|t| matches!(t.closest(".xterm"), Ok(Some(_)))) || is_there(DIALOGS);
        if self.view.with_untracked(Option::is_some) && !is_taken && !event.is_composing() {
            event.stop_propagation();
            event.prevent_default();
            self.close();
        }
    }

    /// Shows the last 24 hours.
    pub fn recent(self, cockpit: Cockpit) {
        let view = |rows| View { period: None, rows };
        self.close();
        self.view.set(Some(view(None)));
        spawn_local(async move {
            let result = journal(cockpit, now_ms().saturating_sub(DAY_MS)).await;
            let rows = match result {
                Ok(entries) => Ok(digest::rows(entries)),
                Err(Failure::NotFound) => Err(format!(
                    "cockpit on {} is too old for this. Update it.",
                    crate::host::current().name
                )),
                Err(failure) => Err(failure.message()),
            };
            let is_waiting = self.view.try_with_untracked(|view| {
                let view = view.as_ref();
                view.is_some_and(|view| view.period.is_none() && view.rows.is_none())
            });
            if is_waiting == Some(true) {
                self.view.set(Some(view(Some(rows))));
            }
        });
    }
}

fn last_seen() -> Option<u64> {
    storage::get(SEEN)?.parse().ok()
}

fn open(cockpit: Cockpit, side: Side, go: Go) {
    cockpit.sidebar_open.set(false);
    if untrack(|| side.is_covering()) {
        side.close();
    }
    match go {
        Go::Chat { folder, session } => {
            cockpit.changes.close();
            cockpit.navigate(folder, Some(session), false);
        }
        Go::Task { folder, id } => {
            let task = cockpit.brain.tasks.with_untracked(|tasks| {
                let mut list = tasks.value.iter().flatten();
                list.find(|task| task.id == id).cloned()
            });
            match task {
                Some(task) => crate::brain::follow(cockpit, &task),
                None => cockpit.open_folder(folder),
            }
        }
        Go::Schedule => cockpit.schedule.review(cockpit),
        Go::Terminal { folder, number } => cockpit.tabs.show_number(cockpit, folder, number),
        Go::Nothing => {}
    }
}

/// Only the time of day, if that is clear.
fn time(at_ms: u64, now: u64) -> String {
    let day = |at: u64| {
        crate::dom::local_field(at)
            .split('T')
            .next()
            .map(String::from)
    };
    if day(at_ms) == day(now) {
        local_clock(at_ms)
    } else {
        local_minute(at_ms)
    }
}

#[component]
pub fn AwaySummary() -> impl IntoView {
    let cockpit = use_cockpit();
    let away = cockpit.away;
    let side = expect_context::<Side>();
    away.watch(cockpit);
    let section = NodeRef::<html::Section>::new();
    let is_asked_for = Memo::new(move |_| {
        away.view
            .with(|view| view.as_ref().is_some_and(|view| view.period.is_none()))
    });
    // Only who has asked for it gets the focus moved.
    Effect::new(move || {
        if let Some(section) = section.get().filter(|_| is_asked_for.get()) {
            let _ = section.focus();
        }
    });
    let row = move |row: Row| {
        let Row {
            mark,
            title,
            place,
            words,
            at_ms,
            go,
            ..
        } = row;
        let mark = match mark {
            Mark::Agent(agent) => view! {
                <AgentMark agent=agent /><span class="visually-hidden">{agent_name(agent)}</span>
            }
            .into_any(),
            Mark::Glyph(glyph) => view! { <Icon glyph=glyph /> }.into_any(),
        };
        let inner = view! {
            <span class="away-mark">{mark}</span>
            <span class="away-text">
                <b>{title}</b>
                <small>{place.map(|place| format!("{place} \u{b7} "))}{words}</small>
            </span>
            <time>{time(at_ms, now_ms())}</time>
        };
        if go == Go::Nothing {
            view! { <li><div class="away-row">{inner}</div></li> }.into_any()
        } else {
            view! {
                <li>
                    <button type="button" class="away-row" on:click=move |_| {
                        away.close();
                        open(cockpit, side, go.clone());
                    }>{inner}</button>
                </li>
            }
            .into_any()
        }
    };
    let groups = move |rows: Vec<Row>| {
        let group = |group: Group| {
            let rows: Vec<_> = rows.iter().filter(|r| r.group == group).cloned().collect();
            (!rows.is_empty()).then(|| {
                view! {
                    <h3>{group.name()}" "<small>{rows.len()}</small></h3>
                    <ul>{rows.into_iter().map(row).collect_view()}</ul>
                }
            })
        };
        Group::ALL.map(group).collect_view()
    };
    let body = move |view: View| match view.rows {
        None => view! { <p class="muted" role="status">"Loading\u{2026}"</p> }.into_any(),
        Some(Err(error)) => view! { <p class="is-error" role="alert">{error}</p> }.into_any(),
        Some(Ok(rows)) if rows.is_empty() => {
            view! { <p class="muted">"Nothing has happened."</p> }.into_any()
        }
        Some(Ok(rows)) => groups(rows).into_any(),
    };
    view! {
        {move || away.view.get().map(|view| {
            let (title, about, close) = match view.period {
                Some(period) => ("While you were away", period.words(), "Dismiss"),
                None => ("Recent activity", "The last 24 hours".into(), "Close"),
            };
            view! {
                <div class="away-scrim" on:click=move |_| away.close()></div>
                <section class="away" role="dialog" aria-labelledby="away-title" tabindex="-1" node_ref=section>
                    <header>
                        <span>
                            <h2 id="away-title">{title}</h2>
                            <p class="muted">{about}</p>
                        </span>
                        <button type="button" class="button is-small" on:click=move |_| away.close()>{close}</button>
                    </header>
                    <div class="away-list">{body(view)}</div>
                </section>
            }
        })}
    }
}
