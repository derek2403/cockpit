//! Prompts for later: the clock in the strip at the left, the list behind it and the form.
//! The daemon keeps and sends them, so no page has to be open by then.

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{Agent, Job, RunOptions, SessionSummary, UsageSnapshot, When};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, Failure};
use crate::dom::{local_field, local_minute, now_ms, parse_local};
use crate::format::countdown;
use crate::icons::{Glyph, Icon};
use crate::quick::first_words;
use crate::state::{Cockpit, use_cockpit};
use crate::wake::WakeRow;

const HOUR: u64 = 3_600_000;
/// Chats offered in the form.
const MAX_CHATS: usize = 30;
const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// The usual lines of a crontab, for those who do not write them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rhythm {
    Once,
    Hourly,
    Daily,
    Weekdays,
    Weekly,
    Custom,
}

impl Rhythm {
    const ALL: [(Self, &str, &str); 6] = [
        (Self::Once, "once", "Once"),
        (Self::Hourly, "hourly", "Every hour"),
        (Self::Daily, "daily", "Every day"),
        (Self::Weekdays, "weekdays", "Monday to Friday"),
        (Self::Weekly, "weekly", "Every week"),
        (Self::Custom, "custom", "Cron line"),
    ];

    fn key(self) -> &'static str {
        let found = Self::ALL.iter().find(|(this, ..)| *this == self);
        found.map_or("", |(_, key, _)| key)
    }

    fn parse(key: &str) -> Self {
        let found = Self::ALL.iter().find(|(_, this, _)| *this == key);
        found.map_or(Self::Once, |(this, ..)| *this)
    }
}

/// What a cron line comes down to: how often, the time as `09:00`, and the day of the week.
fn read_line(line: &str) -> (Rhythm, String, usize) {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let number = |text: &str, max: usize| text.parse::<usize>().ok().filter(|n| *n <= max);
    let custom = (Rhythm::Custom, "09:00".to_owned(), 1);
    let [minute, hour, "*", "*", day] = fields[..] else {
        return custom;
    };
    if (minute, hour, day) == ("0", "*", "*") {
        return (Rhythm::Hourly, custom.1, 1);
    }
    let (Some(minute), Some(hour)) = (number(minute, 59), number(hour, 23)) else {
        return custom;
    };
    let time = format!("{hour:02}:{minute:02}");
    match (day, number(day, 6)) {
        ("*", _) => (Rhythm::Daily, time, 1),
        ("1-5", _) => (Rhythm::Weekdays, time, 1),
        (_, Some(day)) => (Rhythm::Weekly, time, day),
        _ => custom,
    }
}

fn write_line(rhythm: Rhythm, time: &str, day: usize, line: &str) -> Option<String> {
    let days = match rhythm {
        Rhythm::Once => return None,
        Rhythm::Custom => return Some(line.trim().to_owned()).filter(|line| !line.is_empty()),
        Rhythm::Hourly => return Some("0 * * * *".into()),
        Rhythm::Daily => "*".to_owned(),
        Rhythm::Weekdays => "1-5".to_owned(),
        Rhythm::Weekly => day.to_string(),
    };
    // Some browsers add the seconds.
    let mut parts = time.split(':').map(|part| part.parse::<u32>().ok());
    let (hour, minute) = (parts.next()??, parts.next()??);
    Some(format!("{minute} {hour} * * {days}"))
}

fn describe(line: &str) -> String {
    let (rhythm, time, day) = read_line(line);
    match rhythm {
        Rhythm::Hourly => "Every hour".into(),
        Rhythm::Daily => format!("Every day at {time}"),
        Rhythm::Weekdays => format!("Monday to Friday at {time}"),
        Rhythm::Weekly => format!("Every {} at {time}", DAYS[day]),
        _ => format!("Cron {line}"),
    }
}

/// When Claude can be used again: the end of a window that is used up, else that of the one
/// that ends first. A little later, as the clocks may differ.
fn limit_reset(usage: &UsageSnapshot, now: u64) -> Option<u64> {
    let windows = [&usage.five_hour, &usage.seven_day];
    let ends = |full: bool| {
        windows
            .into_iter()
            .flatten()
            .filter(move |window| !full || window.used_percent >= 99.5)
            .filter_map(|window| window.resets_at_ms)
            .filter(move |at| *at > now)
    };
    let at = ends(true).max().or_else(|| ends(false).min())?;
    Some(at + 60_000)
}

#[derive(Clone, Copy)]
pub struct Schedule {
    open: RwSignal<bool>,
    /// `None` until the daemon has answered.
    jobs: RwSignal<Option<Vec<Job>>>,
    /// What is being written, as it was at first.
    form: RwSignal<Option<Job>>,
    error: RwSignal<Option<String>>,
    busy: RwSignal<bool>,
}

impl Schedule {
    pub fn new() -> Self {
        Self {
            open: RwSignal::new(false),
            jobs: RwSignal::new(None),
            form: RwSignal::new(None),
            error: RwSignal::new(None),
            busy: RwSignal::new(false),
        }
    }

    pub fn refresh(self, cockpit: Cockpit) {
        spawn_local(async move {
            let Some(settings) = cockpit.settings.try_get_value() else {
                return;
            };
            match api::jobs(&settings).await {
                Ok(jobs) => {
                    self.jobs.try_set(Some(jobs));
                }
                Err(failure) => cockpit.check(&failure),
            }
        });
    }

    pub fn missed(self) -> bool {
        self.jobs
            .with(|jobs| jobs.iter().flatten().any(|job| job.overdue))
    }

    pub fn review(self, cockpit: Cockpit) {
        cockpit.sidebar_open.set(false);
        self.refresh(cockpit);
        self.open.set(true);
    }

    fn begin(self, job: Job) {
        self.error.set(None);
        self.form.set(Some(job));
    }

    fn leave_form(self) {
        self.form.set(None);
        self.error.set(None);
    }

    fn close(self) {
        self.open.set(false);
        self.leave_form();
    }

    /// The browser gives the focus back to the clock, where the next Enter, meant for the
    /// prompt, would open the dialog again.
    fn closed(self) {
        self.close();
        let clock = document().query_selector(".schedule-button:focus");
        let clock = clock.ok().flatten().map(|e| e.dyn_into());
        if let Some(Ok(clock)) = clock {
            let clock: web_sys::HtmlElement = clock;
            let _ = clock.blur();
        }
    }

    fn send(self, cockpit: Cockpit, request: Request) {
        if self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        self.error.set(None);
        spawn_local(async move {
            let Some(settings) = cockpit.settings.try_get_value() else {
                return;
            };
            let result = match &request {
                Request::Save(job) => api::save_job(&settings, job).await,
                Request::Remove(id) => api::remove_job(&settings, *id).await,
                Request::Decide(id, at, send) => {
                    api::exchange(
                        &settings,
                        "POST",
                        &format!("/api/jobs/{id}/overdue"),
                        Some(serde_json::json!({"at_ms":at,"send":send}).to_string()),
                        api::REQUEST_TIMEOUT_MS,
                    )
                    .await
                }
                Request::Run(id) => api::run_job(&settings, *id).await,
            };
            if self.busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(jobs) => {
                    self.jobs.set(Some(jobs));
                    if matches!(request, Request::Save(_)) {
                        self.leave_form();
                    }
                }
                Err(Failure::NotFound) => {
                    self.error.set(Some("It was deleted meanwhile.".into()));
                    self.refresh(cockpit);
                }
                Err(failure) => {
                    self.error.set(Some(failure.message()));
                    cockpit.check(&failure);
                }
            }
        });
    }
}

const CONTINUE: &str = "Continue where you left off before the usage limit was reached.";

#[component]
pub fn ContinueAtReset(chat: crate::chat::Chat) -> impl IntoView {
    let cockpit = use_cockpit();
    let schedule = cockpit.schedule;
    let reset = Memo::new(move |_| {
        if !chat.finished.get().is_some_and(|done| done.limited) || chat.running.get() {
            return None;
        }
        let usage = if chat.codex.get() {
            cockpit.codex_usage
        } else {
            cockpit.usage
        };
        usage.with(|report| limit_reset(report, now_ms()))
    });
    let pending = Memo::new(move |_| {
        let id = cockpit.route.with(|r| r.session.clone())?;
        schedule.jobs.with(|list| {
            list.as_ref()?
                .iter()
                .find(|j| {
                    j.text == CONTINUE && j.session_id.as_ref() == Some(&id) && j.next_ms.is_some()
                })
                .map(|job| job.id)
        })
    });
    let click = move |_| {
        if let Some(id) = pending.get_untracked() {
            schedule.send(cockpit, Request::Remove(id));
            return;
        }
        let route = cockpit.route.get_untracked();
        let (Some(folder), Some(id), Some(at_ms)) =
            (route.folder, route.session, reset.get_untracked())
        else {
            return;
        };
        if !chat.is_session(&id) || at_ms <= now_ms() {
            return;
        }
        let job = Job {
            session_id: Some(id),
            when: When::Once { at_ms },
            agent: if chat.codex.get_untracked() {
                Agent::Codex
            } else {
                Agent::Claude
            },
            text: CONTINUE.into(),
            options: cockpit.choice.get_untracked(),
            ..blank(folder)
        };
        schedule.send(cockpit, Request::Save(Box::new(job)));
    };
    view! {
        <Show when=move || reset.get().is_some()>
            <button type="button" class="button resume-job" disabled=move ||schedule.busy.get() ||schedule.jobs.with(Option::is_none) on:click=click>
                {move ||if pending.get().is_some(){"Cancel scheduled continuation".into()}else{
                    format!("Continue when it resets · {}",local_minute(reset.get().unwrap_or_default()))
                }}
            </button>
            {move ||schedule.error.get().map(|error|view!{<p role="alert">{error}</p>})}
        </Show>
    }
}

enum Request {
    Save(Box<Job>),
    Remove(u64),
    Run(u64),
    Decide(u64, u64, bool),
}

fn blank(folder: String) -> Job {
    Job {
        agent: Agent::Claude,
        id: 0,
        folder,
        session_id: None,
        text: String::new(),
        options: RunOptions::default(),
        when: When::Once {
            at_ms: now_ms() + HOUR,
        },
        paused: false,
        overdue: false,
        next_ms: None,
        last: None,
    }
}

#[component]
pub fn ScheduleButton() -> impl IntoView {
    let cockpit = use_cockpit();
    let schedule = cockpit.schedule;
    let count = Memo::new(move |_| {
        schedule.jobs.with(|jobs| {
            let jobs = jobs.iter().flatten();
            jobs.filter(|job| job.next_ms.is_some()).count()
        })
    });
    // One that was to be sent once and was not needs somebody to look at it.
    let failed = Memo::new(move |_| {
        schedule.jobs.with(|jobs| {
            let mut jobs = jobs.iter().flatten();
            jobs.any(|job| {
                job.overdue
                    || job.next_ms.is_none()
                        && !job.paused
                        && job.last.as_ref().is_some_and(|last| last.error.is_some())
            })
        })
    });
    let show = move |_| schedule.review(cockpit);
    view! {
        <button type="button" class="rail-button schedule-button" aria-label="Scheduled prompts" title="Scheduled prompts: send one later, or again and again" on:click=show>
            <Icon glyph=Glyph::Clock />
            {move || if failed.get() {
                view! { <i class="rail-dot is-failed" title="A scheduled prompt was not sent"></i> }.into_any()
            } else if count.get() > 0 {
                view! { <span class="rail-count">{count}</span> }.into_any()
            } else {
                ().into_any()
            }}
        </button>
    }
}

#[component]
pub fn ScheduleDialog() -> impl IntoView {
    let schedule = use_cockpit().schedule;
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if schedule.open.get() && !dialog.open() {
            crate::dom::show_modal(&dialog);
        } else if !schedule.open.get() && dialog.open() {
            dialog.close();
        }
    });
    // The browser closes the dialog, and nothing behind it.
    let on_keydown = |event: ev::KeyboardEvent| {
        if event.key() == "Escape" {
            event.stop_propagation();
        }
    };
    let title = move || {
        schedule.form.with(|form| match form {
            None => "Scheduled prompts",
            Some(job) if job.id == 0 => "Send later",
            Some(_) => "Change scheduled prompt",
        })
    };
    view! {
        <dialog class="dialog schedule" node_ref=dialog aria-labelledby="schedule-title" on:close=move |_| schedule.closed() on:keydown=on_keydown>
            <div class="dialog-head">
                <h2 id="schedule-title">{title}</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| schedule.close()>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <Show when=move || schedule.open.get()>
                {move || schedule.error.get().map(|error| view! {
                    <div class="error-box" role="alert"><Icon glyph=Glyph::Alert /><span>{error}</span></div>
                })}
                {move || match schedule.form.get() {
                    Some(job) => view! { <JobForm job=job /> }.into_any(),
                    None => view! { <JobList /> }.into_any(),
                }}
            </Show>
        </dialog>
    }
}

#[component]
fn JobList() -> impl IntoView {
    let cockpit = use_cockpit();
    let schedule = cockpit.schedule;
    let asking = RwSignal::new(None::<u64>);
    let add = move |_| {
        let folder = cockpit.route.with_untracked(|route| route.folder.clone());
        let first = || {
            cockpit.folders.with_untracked(|folders| {
                let mut list = folders.value.iter().flatten();
                list.find(|f| f.trusted).map(|f| f.name.clone())
            })
        };
        schedule.begin(blank(folder.or_else(first).unwrap_or_default()));
    };
    let row = move |job: Job| {
        let id = job.id;
        let next = job.next_ms;
        let missed = next.filter(|_| job.overdue);
        let label = first_words(&job.text, 60);
        let how = match &job.when {
            When::Once { at_ms } => local_minute(*at_ms),
            When::Cron { line } => describe(line),
        };
        let place = if job.session_id.is_some() {
            "same chat"
        } else {
            "new chat"
        };
        let agent = match job.agent {
            Agent::Codex => "Codex · ",
            Agent::Claude if cockpit.has_codex() => "Claude · ",
            Agent::Claude => "",
        };
        let repeats = matches!(job.when, When::Cron { .. });
        let paused = job.paused;
        let (folder, last) = (job.folder.clone(), job.last.clone());
        let (edited, toggled) = (job.clone(), job.clone());
        let toggle = move |_| {
            let paused = !toggled.paused;
            let job = Job {
                paused,
                ..toggled.clone()
            };
            schedule.send(cockpit, Request::Save(Box::new(job)));
        };
        let busy = move || schedule.busy.get();
        view! {
            <li class="job" class:is-over=next.is_none()>
                <div class="job-text">
                    <strong title=job.text.clone()>{label}</strong>
                    <span class="muted">{format!("{agent}{} \u{b7} {place} \u{b7} {how}", job.folder)}</span>
                    {missed.map(|at|view!{<span class="is-error">{format!("Due before takeover · {}",local_minute(at))}</span>})}
                    {next.filter(|_|missed.is_none()).map(|at| view! {
                        <span title=local_minute(at)>{move || match at.saturating_sub(cockpit.now.get()) {
                            0 => "Sending\u{2026}".to_owned(),
                            left => format!("Next in {}", countdown(left)),
                        }}</span>
                    })}
                    {paused.then(|| view! { <span>"Paused"</span> })}
                    {last.map(|last| {
                        let at = local_minute(last.at_ms);
                        match last.error {
                            Some(error) => view! { <span class="is-error">{format!("Not sent, {at}: {error}")}</span> }.into_any(),
                            None => view! {
                                <span>
                                    {format!("Sent {at} \u{b7} ")}
                                    <button type="button" class="job-link" on:click=move |_| {
                                        schedule.close();
                                        cockpit.navigate(folder.clone(), Some(last.session_id.clone()), false);
                                    }>"Open the chat"</button>
                                </span>
                            }.into_any(),
                        }
                    })}
                </div>
                {move || if let Some(at)=missed {
                    view!{<div class="job-actions">
                        <button type="button" class="button is-small is-primary" disabled=busy on:click=move |_|schedule.send(cockpit,Request::Decide(id,at,true))>"Send"</button>
                        <button type="button" class="button is-small" disabled=busy on:click=move |_|schedule.send(cockpit,Request::Decide(id,at,false))>"Skip"</button>
                    </div>}.into_any()
                } else if asking.get() == Some(id) {
                    view! {
                        <div class="job-actions">
                            <button type="button" class="button is-small" disabled=busy on:click=move |_| schedule.send(cockpit, Request::Remove(id))>"Delete"</button>
                            <button type="button" class="button is-small is-quiet" on:click=move |_| asking.set(None)>"Keep"</button>
                        </div>
                    }.into_any()
                } else {
                    let (edited, toggle) = (edited.clone(), toggle.clone());
                    let prompt=format!("Send one prompt to {} in {} now?\n\n{}",crate::agent::agent_name(edited.agent),edited.folder,edited.text);
                    view! {
                        <div class="job-actions">
                            {repeats.then(|| view! {
                                <button type="button" class="button is-small is-quiet" disabled=busy on:click=toggle>{if paused { "Resume" } else { "Pause" }}</button>
                            })}
                            <button type="button" class="button is-small" disabled=busy on:click=move |_|{
                                if web_sys::window().is_some_and(|w|w.confirm_with_message(&prompt).unwrap_or(false)){
                                    schedule.send(cockpit,Request::Run(id));
                                }
                            }>"Send now"</button>
                            <button type="button" class="icon-button" aria-label="Change" title="Change" on:click=move |_| schedule.begin(edited.clone())>
                                <Icon glyph=Glyph::Pencil />
                            </button>
                            <button type="button" class="icon-button" aria-label="Delete" title="Delete" on:click=move |_| asking.set(Some(id))>
                                <Icon glyph=Glyph::Trash />
                            </button>
                        </div>
                    }.into_any()
                }}
            </li>
        }
    };
    view! {
        <ul class="job-list" aria-label="Scheduled prompts">
            {move || schedule.jobs.get().into_iter().flatten().map(row).collect_view()}
        </ul>
        {move || schedule.jobs.with(|jobs| match jobs {
            None => Some(format!("Asking {}\u{2026}", crate::host::current().name)),
            Some(jobs) if jobs.is_empty() => Some("Nothing is scheduled.".into()),
            _ => None,
        }).map(|text| view! { <p class="job-note" role="status">{text}</p> })}
        <button type="button" class="button is-primary" on:click=add>
            <Icon glyph=Glyph::Plus />
            "New scheduled prompt"
        </button>
        {crate::host::is_mac().then(|| view! {
        <WakeRow />
        <p class="job-note">"Best with the Mac plugged in and its lid open. After a restart, somebody has to log in there first. A prompt that was due while the Mac slept is sent once when it wakes."</p>
        })}
    }
}

#[component]
fn JobForm(job: Job) -> impl IntoView {
    let cockpit = use_cockpit();
    let schedule = cockpit.schedule;
    let (rhythm, time, day) = match &job.when {
        When::Once { .. } => (Rhythm::Once, "09:00".to_owned(), 1),
        When::Cron { line } => read_line(line),
    };
    let at = match &job.when {
        // One that is over is most likely wanted again.
        When::Once { at_ms } if *at_ms > now_ms() => *at_ms,
        _ => now_ms() + HOUR,
    };
    let line = match &job.when {
        When::Cron { line } => line.clone(),
        When::Once { .. } => String::new(),
    };
    let text = RwSignal::new(job.text.clone());
    let folder = RwSignal::new(job.folder.clone());
    let chat = RwSignal::new(job.session_id.clone());
    let agent = RwSignal::new(job.agent);
    let codex = move || agent.get() == Agent::Codex;
    let rhythm = RwSignal::new(rhythm);
    let at = RwSignal::new(local_field(at));
    let time = RwSignal::new(time);
    let day = RwSignal::new(day);
    let line = RwSignal::new(line);
    let chats = RwSignal::new(Vec::<SessionSummary>::new());
    let is_waiting = job.next_ms.is_some() || job.paused;
    let base = StoredValue::new(job);
    let field = NodeRef::<html::Textarea>::new();

    Effect::new(move || {
        let Some(field) = field.get() else { return };
        // iPadOS looks at it as the field gets the focus.
        let _ = field.set_attribute("autocorrect", "off");
        if base.with_value(|job| job.text.is_empty()) {
            let _ = field.focus();
        }
    });
    Effect::new(move || {
        let folder_name = folder.get();
        let selected = agent.get();
        // Codex chats can arrive after the first response for this folder.
        if selected == Agent::Codex {
            cockpit.folders.track();
        }

        if folder_name.is_empty() {
            return;
        }
        spawn_local(async move {
            let Some(settings) = cockpit.settings.try_get_value() else {
                return;
            };
            if let Ok(mut found) = api::sessions(&settings, &folder_name).await
                && folder.try_get_untracked() == Some(folder_name)
                && agent.try_get_untracked() == Some(selected)
            {
                let chosen = chat.try_get_untracked().flatten();
                let mut left = MAX_CHATS;
                found.retain(|s| {
                    if s.agent != selected {
                        return false;
                    }
                    let is_kept = left > 0 || chosen.as_ref() == Some(&s.session_id);
                    left = left.saturating_sub(1);
                    is_kept
                });
                chats.try_set(found);
            }
        });
    });

    let folders = move || {
        cockpit.folders.with(|folders| {
            let list = folders.value.iter().flatten();
            let mut names: Vec<_> = list.filter(|f| f.trusted).map(|f| f.name.clone()).collect();
            let chosen = folder.get_untracked();
            if !chosen.is_empty() && !names.contains(&chosen) {
                names.push(chosen);
            }
            names
        })
    };
    let when = move || match rhythm.get() {
        Rhythm::Once => parse_local(&at.get()).map(|at_ms| When::Once { at_ms }),
        rhythm => {
            write_line(rhythm, &time.get(), day.get(), &line.get()).map(|line| When::Cron { line })
        }
    };
    let wanted = move || {
        let is_ready = text.with(|text| !text.trim().is_empty()) && !folder.with(String::is_empty);
        let when = when().filter(|_| is_ready)?;
        // A change does not start one that is paused, but only repeating ones can be resumed.
        let paused = base.with_value(|job| job.paused) && matches!(when, When::Cron { .. });
        Some(Job {
            agent: agent.get(),
            options: base.with_value(|job| {
                if job.agent == agent.get() {
                    job.options.clone()
                } else {
                    RunOptions::default()
                }
            }),
            text: text.get(),
            folder: folder.get(),
            session_id: chat.get(),
            when,
            paused,
            ..base.get_value()
        })
    };
    let save = move |event: ev::SubmitEvent| {
        event.prevent_default();
        if let Some(job) = untrack(wanted) {
            schedule.send(cockpit, Request::Save(Box::new(job)));
        }
    };
    let set_at = move |ms: u64| at.set(local_field(ms));
    let reset = Memo::new(move |_| {
        let usage = if codex() {
            cockpit.codex_usage
        } else {
            cockpit.usage
        };
        usage.with(|usage| limit_reset(usage, now_ms()))
    });
    let has_time = move || {
        matches!(
            rhythm.get(),
            Rhythm::Daily | Rhythm::Weekdays | Rhythm::Weekly
        )
    };

    view! {
        <form class="job-form" on:submit=save>
            <label>
                <span>"Prompt"</span>
                <textarea
                    node_ref=field
                    rows="4"
                    placeholder=move || if codex() {"What should Codex do?"} else {"What should Claude do?"}
                    autocomplete="off"
                    autocapitalize="off"
                    spellcheck="false"
                    prop:value=text
                    on:input=move |event| text.set(event_target_value(&event))
                ></textarea>
            </label>
            <Show when=move || cockpit.has_codex() || codex()>
                <label>
                    <span>"Agent"</span>
                    <select on:change=move |event| {
                        chat.set(None);
                        chats.set(Vec::new());
                        agent.set(if event_target_value(&event)=="codex" {Agent::Codex} else {Agent::Claude});
                    }>
                        <option value="claude" selected=move || !codex()>"Claude"</option>
                        <option value="codex" selected=codex>"Codex"</option>
                    </select>
                </label>
            </Show>
            <div class="job-pair">
                <label>
                    <span>"Folder"</span>
                    <select on:change=move |event| {
                        chat.set(None);
                        chats.set(Vec::new());
                        folder.set(event_target_value(&event));
                    }>
                        {move || folders().into_iter().map(|name| {
                            let is_chosen = folder.get_untracked() == name;
                            view! { <option value=name.clone() selected=is_chosen>{name.clone()}</option> }
                        }).collect_view()}
                    </select>
                </label>
                <label>
                    <span>"Chat"</span>
                    <select on:change=move |event| chat.set(Some(event_target_value(&event)).filter(|id| !id.is_empty()))>
                        {move || {
                            let chosen = chat.get_untracked();
                            let mut list: Vec<_> = chats.get().into_iter().map(|s| (s.session_id, first_words(&s.title, 40))).collect();
                            if let Some(id) = &chosen && !list.iter().any(|(other, _)| other == id) {
                                list.insert(0, (id.clone(), "This chat".into()));
                            }
                            view! {
                                <option value="" selected=chosen.is_none()>"New chat"</option>
                                {list.into_iter().map(|(id, title)| {
                                    let is_chosen = chosen.as_ref() == Some(&id);
                                    view! { <option value=id selected=is_chosen>{title}</option> }
                                }).collect_view()}
                            }
                        }}
                    </select>
                </label>
            </div>
            <div class="job-pair">
                <label>
                    <span>"How often"</span>
                    <select on:change=move |event| rhythm.set(Rhythm::parse(&event_target_value(&event)))>
                        {Rhythm::ALL.map(|(this, key, name)| view! {
                            <option value=key selected=rhythm.get_untracked().key() == this.key()>{name}</option>
                        }).collect_view()}
                    </select>
                </label>
                <Show when=move || rhythm.get() == Rhythm::Once>
                    <label>
                        <span>"When"</span>
                        <input type="datetime-local" required prop:value=at on:input=move |event| at.set(event_target_value(&event)) />
                    </label>
                </Show>
                <Show when=move || rhythm.get() == Rhythm::Weekly>
                    <label>
                        <span>"Day"</span>
                        <select on:change=move |event| day.set(event_target_value(&event).parse().unwrap_or(1))>
                            {[1, 2, 3, 4, 5, 6, 0].map(|n| view! {
                                <option value=n.to_string() selected=day.get_untracked() == n>{DAYS[n]}</option>
                            }).collect_view()}
                        </select>
                    </label>
                </Show>
                <Show when=has_time>
                    <label>
                        <span>"Time"</span>
                        <input type="time" required prop:value=time on:input=move |event| time.set(event_target_value(&event)) />
                    </label>
                </Show>
                <Show when=move || rhythm.get() == Rhythm::Custom>
                    <label>
                        <span>"Cron line"</span>
                        <input
                            type="text"
                            class="job-cron"
                            placeholder="*/30 9-17 * * 1-5"
                            title="Minute, hour, day of the month, month, weekday"
                            autocomplete="off"
                            autocapitalize="off"
                            spellcheck="false"
                            prop:value=line
                            on:input=move |event| line.set(event_target_value(&event))
                        />
                    </label>
                </Show>
            </div>
            <Show when=move || rhythm.get() == Rhythm::Once>
                <div class="job-chips">
                    <button type="button" class="button is-small" on:click=move |_| set_at(now_ms() + HOUR)>"In 1 hour"</button>
                    <button type="button" class="button is-small" on:click=move |_| {
                        // The day after, whatever the clocks do.
                        let tomorrow = local_field(now_ms() + 24 * HOUR);
                        if let Some((date, _)) = tomorrow.split_once('T') {
                            at.set(format!("{date}T09:00"));
                        }
                    }>"Tomorrow 09:00"</button>
                    {move || reset.get().map(|ms| view! {
                        <button type="button" class="button is-small" title=local_minute(ms) on:click=move |_| set_at(ms)>"When the limit resets"</button>
                    })}
                </div>
            </Show>
            <div class="job-foot">
                <button type="button" class="button" on:click=move |_| schedule.leave_form()>"Back"</button>
                <button type="submit" class="button is-primary" disabled=move || schedule.busy.get() || wanted().is_none()>{if is_waiting { "Save" } else { "Schedule" }}</button>
            </div>
        </form>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::UsageWindow;

    #[test]
    fn lines() {
        for (line, rhythm, words) in [
            ("0 * * * *", Rhythm::Hourly, "Every hour"),
            ("5 9 * * *", Rhythm::Daily, "Every day at 09:05"),
            (
                "0 18 * * 1-5",
                Rhythm::Weekdays,
                "Monday to Friday at 18:00",
            ),
            ("30 8 * * 0", Rhythm::Weekly, "Every Sunday at 08:30"),
            ("*/5 * * * *", Rhythm::Custom, "Cron */5 * * * *"),
            ("0 9 1 * *", Rhythm::Custom, "Cron 0 9 1 * *"),
            ("0 9 * * 7", Rhythm::Custom, "Cron 0 9 * * 7"),
            ("61 9 * * *", Rhythm::Custom, "Cron 61 9 * * *"),
        ] {
            let (found, time, day) = read_line(line);
            assert_eq!(found, rhythm, "{line}");
            assert_eq!(describe(line), words);
            assert_eq!(write_line(found, &time, day, line).as_deref(), Some(line));
        }
        assert_eq!(write_line(Rhythm::Daily, "", 1, ""), None);
        assert_eq!(write_line(Rhythm::Custom, "09:00", 1, " "), None);
        let with_seconds = write_line(Rhythm::Daily, "07:30:00", 1, "");
        assert_eq!(with_seconds.as_deref(), Some("30 7 * * *"));
    }

    #[test]
    fn resets() {
        let window = |used_percent, at| {
            Some(UsageWindow {
                used_percent,
                resets_at_ms: Some(at),
            })
        };
        let usage = |five_hour, seven_day| UsageSnapshot {
            five_hour,
            seven_day,
            updated_at_ms: None,
        };
        let minute = 60_000;
        let soonest = usage(window(40.0, 5_000), window(80.0, 9_000));
        assert_eq!(limit_reset(&soonest, 1_000), Some(5_000 + minute));
        let week_is_full = usage(window(40.0, 5_000), window(100.0, 9_000));
        assert_eq!(limit_reset(&week_is_full, 1_000), Some(9_000 + minute));
        assert_eq!(limit_reset(&soonest, 10_000), None);
    }
}
