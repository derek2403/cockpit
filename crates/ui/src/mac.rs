//! The Mac itself: keeping it awake, how it is doing, what runs on it, and its clipboard.

use leptos::html;
use leptos::prelude::*;
use protocol::{
    AwakeEnd, AwakeFor, Battery, ClipboardText, KeepAwake, LOW_BATTERY_PERCENT,
    MAX_CLIPBOARD_BYTES, MacProcess, MacStatus, MemoryPressure, SetAwake, StopProcess, Stopped,
    Temperature, is_low_space,
};
use serde::{Serialize, de::DeserializeOwned};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::HtmlElement;

use crate::api::{self, Failure, REQUEST_TIMEOUT_MS};
use crate::copy::{Copier, CopyIcon};
use crate::dom::{is_hidden, listen, sleep};
use crate::format::countdown;
use crate::icons::{Glyph, Icon};
use crate::panel::Choices;
use crate::state::{Cockpit, use_cockpit};
use crate::storage::{Storage, StorageBlock};

const REFRESH_MS: u32 = 5_000;
const CHOICES: [(AwakeFor, &str, &str); 4] = [
    (AwakeFor::Off, "off", "Off"),
    (AwakeFor::OneHour, "1", "1 hour"),
    (AwakeFor::FourHours, "4", "4 hours"),
    (AwakeFor::UntilOff, "on", "Always"),
];

#[derive(Clone, Copy)]
pub struct MacSection {
    open: RwSignal<bool>,
    /// The screen of the Mac lies over the whole page.
    pub screen_open: RwSignal<bool>,
    /// `None` until known, and with a daemon that cannot do it.
    awake: RwSignal<Option<KeepAwake>>,
    pub storage: Storage,
}

impl MacSection {
    pub fn new() -> Self {
        Self {
            open: RwSignal::new(false),
            screen_open: RwSignal::new(false),
            awake: RwSignal::new(None),
            storage: Storage::new(),
        }
    }

    /// Whether the Mac is kept awake and how full it is, which the button shows even while the
    /// section is closed.
    pub fn refresh(self, cockpit: Cockpit) {
        self.storage.refresh(cockpit);
        if !crate::host::is_mac() {
            return;
        }
        spawn_local(async move {
            if let Ok(awake) = call::<()>(cockpit, "GET", "/awake", None).await {
                self.awake.try_set(Some(awake));
            }
        });
    }
}

/// Both requests about staying awake answer alike.
async fn call<B: Serialize>(
    cockpit: Cockpit,
    method: &str,
    path: &str,
    body: Option<&B>,
) -> Result<KeepAwake, Failure> {
    ask(cockpit, method, path, body).await
}

async fn ask<B: Serialize, T: DeserializeOwned>(
    cockpit: Cockpit,
    method: &str,
    path: &str,
    body: Option<&B>,
) -> Result<T, Failure> {
    let settings = cockpit
        .settings
        .try_get_value()
        .ok_or(Failure::Unreachable)?;
    let json = body.and_then(|body| serde_json::to_string(body).ok());
    let path = format!("/api/mac{path}");
    let result = api::exchange(&settings, method, &path, json, REQUEST_TIMEOUT_MS).await;
    result.inspect_err(|failure| cockpit.check(failure))
}

fn message(failure: &Failure) -> String {
    match failure {
        Failure::NotFound => format!(
            "cockpit on {} is too old for this. Update it there.",
            crate::host::current().name
        ),
        Failure::Conflict => format!(
            "{}'s clipboard has just changed. Try again.",
            crate::host::current().subject
        ),
        other => other.message(),
    }
}

fn focus(root: NodeRef<html::Div>, selector: &'static str) {
    request_animation_frame(move || {
        let found = root
            .try_get_untracked()
            .flatten()
            .and_then(|root| root.query_selector(selector).ok().flatten())
            .and_then(|e| e.dyn_into::<HtmlElement>().ok());
        if let Some(found) = found {
            let _ = found.focus();
        }
    });
}

/// `None` while it may sleep.
fn awake_words(awake: Option<KeepAwake>, now_ms: u64) -> Option<String> {
    let awake = awake.filter(|awake| awake.choice != AwakeFor::Off)?;
    Some(match awake.until_ms {
        Some(until) => format!(
            "Stays awake for {}",
            countdown(until.saturating_sub(now_ms))
        ),
        None => "Stays awake until you turn it off".into(),
    })
}

#[component]
pub fn MacButton() -> impl IntoView {
    let cockpit = use_cockpit();
    let words = move || awake_words(cockpit.mac.awake.get(), cockpit.now.get());
    let low = Memo::new(move |_| cockpit.mac.storage.low());
    let label = Memo::new(move |_| {
        let full = low.get().map(|free| format!("Almost full: {free} free"));
        let parts = [Some(crate::host::current().title.into()), full, words()];
        parts.into_iter().flatten().collect::<Vec<_>>().join(". ")
    });
    let is_awake = move || {
        cockpit
            .mac
            .awake
            .get()
            .is_some_and(|a| a.choice != AwakeFor::Off)
    };
    view! {
        <button
            type="button"
            class="icon-button host-button"
            class:has-shell=is_awake
            class:is-low=move || low.with(Option::is_some)
            aria-label=label
            title=label
            aria-haspopup="dialog"
            on:click=move |_| cockpit.mac.open.set(true)
        >
            <Icon glyph=Glyph::Laptop />
            {move || low.get().map(|free| view! { <span class="host-low" aria-hidden="true"><b>"!"</b><i>{format!("{free} free")}</i></span> })}
        </button>
    }
}

#[component]
pub fn MacDialog() -> impl IntoView {
    let open = use_cockpit().mac.open;
    let dialog = NodeRef::<html::Dialog>::new();
    let uptime = RwSignal::new(None::<String>);
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if open.get() && !dialog.open() {
            crate::dom::show_modal(&dialog);
        } else if !open.get() && dialog.open() {
            dialog.close();
        }
    });
    // The browser closes the dialog, and nothing behind it.
    let on_keydown = |event: leptos::ev::KeyboardEvent| {
        if event.key() == "Escape" {
            event.stop_propagation();
        }
    };
    view! {
        <dialog class="dialog mac" node_ref=dialog aria-labelledby="mac-title" on:keydown=on_keydown on:close=move |_| open.set(false)>
            <div class="dialog-head">
                <h2 id="mac-title">{crate::host::current().title}<span class="mac-uptime">{move || uptime.get().map(|since| format!("Running for {since}"))}</span></h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| open.set(false)>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <Show when=move || open.get()>
                <Section uptime=uptime />
            </Show>
        </dialog>
    }
}

#[component]
fn Section(uptime: RwSignal<Option<String>>) -> impl IntoView {
    let cockpit = use_cockpit();
    let status = RwSignal::new(None::<MacStatus>);
    let error = RwSignal::new(None::<String>);
    let step = RwSignal::new(None::<(Key, Step)>);
    let busy = StoredValue::new(false);
    let refresh = Callback::new(move |()| {
        // The rows stay where they are while one of them asks something.
        let asks = step.try_with_untracked(Option::is_some).unwrap_or(true);
        if asks || is_hidden() || busy.try_get_value().unwrap_or(true) {
            return;
        }
        busy.set_value(true);
        spawn_local(async move {
            let result = ask::<(), MacStatus>(cockpit, "GET", "", None).await;
            if busy.try_set_value(false).is_some() || step.with_untracked(Option::is_some) {
                return;
            }
            match result {
                Ok(new) => {
                    error.set(None);
                    if crate::host::is_mac() {
                        cockpit.mac.awake.set(Some(new.awake));
                    }
                    let now = cockpit.now.get_untracked();
                    uptime.set(new.booted_ms.map(|at| countdown(now.saturating_sub(at))));
                    status.set(Some(new));
                }
                Err(failure) => error.set(Some(message(&failure))),
            }
        });
    });
    spawn_local(async move {
        while refresh.try_run(()).is_some() {
            sleep(REFRESH_MS).await;
        }
    });
    listen(&document(), "visibilitychange", move |_| refresh.run(()));

    let battery = Memo::new(move |_| status.with(|s| s.as_ref()?.battery));
    let servers = Signal::derive(move || status.with(|s| s.as_ref().map(|s| s.servers.clone())));
    let busiest = Signal::derive(move || status.with(|s| s.as_ref().map(|s| s.busiest.clone())));
    let show_screen = move |_| {
        cockpit.mac.open.set(false);
        cockpit.mac.screen_open.set(true);
    };
    view! {
        <section class="group" aria-label="Status">
            {move || error.get().map(|error| view! {
                <div class="error-box" role="alert"><Icon glyph=Glyph::Alert /><span>{error}<crate::host::OfflineLink /></span></div>
            })}
            {move || match status.with(|s| s.as_ref().map(|s| s.temperature)) {
                _ if !crate::host::is_mac() => None,
                None => Some(heat(None)),
                Some(temperature) => temperature.map(|temperature| heat(Some(temperature))),
            }}
            <dl class="mac-facts">
                {move || status.with(|s| facts(s.as_ref()))
                    .into_iter()
                    .map(|fact| view! {
                        <div class:is-high=fact.is_high>
                            <dt>{fact.name}</dt>
                            <dd>
                                <b>{fact.percent.map_or("\u{2013}".into(), |percent| format!("{percent}%"))}</b>
                                <i class="mac-bar" aria-hidden="true"><i style:width=format!("{}%", fact.percent.unwrap_or(0).min(100))></i></i>
                                <span>{fact.note}</span>
                            </dd>
                        </div>
                    })
                    .collect_view()}
            </dl>
        </section>
        {crate::host::is_mac().then(|| view! {
        <section class="group" aria-label="Control">
            <h3>"Control"</h3>
            <div class="mac-card">
                <button type="button" class="mac-row mac-link" on:click=show_screen>
                    <span class="mac-what">
                        <b>"Screen"</b>
                        <span>"See and use the Mac from here"</span>
                    </span>
                    <Icon glyph=Glyph::Chevron />
                </button>
                <Awake battery=battery />
                <Clipboard />
            </div>
        </section>
        })}
        <StorageBlock />
        <Processes title="Servers" none="None of your programs listens on a port." list=servers step=step refresh=refresh />
        <Processes title="Busiest" none="Nothing is busy." list=busiest step=step refresh=refresh />
    }
}

#[component]
fn Awake(battery: Memo<Option<Battery>>) -> impl IntoView {
    let cockpit = use_cockpit();
    let awake = cockpit.mac.awake;
    let error = RwSignal::new(None::<String>);
    let offers = Memo::new(|_| {
        CHOICES
            .map(|(_, value, label)| (Some(value.to_owned()), label.to_owned()))
            .to_vec()
    });
    let current = Signal::derive(move || {
        let choice = awake.get()?.choice;
        let known = CHOICES.iter().find(|known| known.0 == choice)?;
        Some(known.1.to_owned())
    });
    let choose = move |value: Option<String>| {
        let known = CHOICES
            .iter()
            .find(|known| Some(known.1) == value.as_deref());
        let Some(&(choice, ..)) = known else { return };
        let before = awake.get_untracked();
        error.set(None);
        // Shown at once; the time left follows with the answer.
        awake.set(Some(KeepAwake {
            choice,
            until_ms: before
                .filter(|b| b.choice == choice)
                .and_then(|b| b.until_ms),
            ended: None,
        }));
        spawn_local(async move {
            match call(cockpit, "PUT", "/awake", Some(&SetAwake { choice })).await {
                Ok(new) => drop(awake.try_set(Some(new))),
                Err(failure) => {
                    awake.try_set(before);
                    error.try_set(Some(message(&failure)));
                }
            }
        });
    };
    let words = move || {
        let awake = awake.get();
        if is_pending(awake) {
            return "Stays awake".into();
        }
        awake_words(awake, cockpit.now.get()).unwrap_or_else(|| {
            match awake.and_then(|awake| awake.ended) {
                Some(AwakeEnd::LowBattery) => format!(
                    "Turned off, as the battery was below {LOW_BATTERY_PERCENT}%. The Mac may sleep."
                ),
                Some(AwakeEnd::Failed) => {
                    "Turned off, as macOS ended it. The Mac may sleep.".into()
                }
                None => "The Mac sleeps when nobody uses it".into(),
            }
        })
    };
    view! {
        <div class="mac-part">
            <div class="mac-what">
                <b>"Keep awake"</b>
                <span role="status">{words}</span>
            </div>
            <Choices name="Keep awake" offers=offers current=current choose=choose />
            {move || error.get().map(|error| view! {
                <div class="error-box" role="alert"><Icon glyph=Glyph::Alert /><span>{error}<crate::host::OfflineLink /></span></div>
            })}
            {move || battery.get().filter(|battery| !battery.on_power).map(|battery| view! {
                <p class="mac-warning">
                    <Icon glyph=Glyph::Alert />
                    <span>{format!(
                        "On battery, {}% left. Staying awake uses it up, and ends by itself below {LOW_BATTERY_PERCENT}%.",
                        battery.percent,
                    )}</span>
                </p>
            })}
            <p class="group-note">"Closing the lid still puts it to sleep, unless it has power and an external display."</p>
        </div>
    }
}

/// Between a press and the answer the end is not known yet.
fn is_pending(awake: Option<KeepAwake>) -> bool {
    awake.is_some_and(|awake| {
        awake.until_ms.is_none() && matches!(awake.choice, AwakeFor::OneHour | AwakeFor::FourHours)
    })
}

// ---------------------------------------------------------------- Status

/// All are a share, so that they can be read and compared alike.
struct Fact {
    name: &'static str,
    percent: Option<u32>,
    note: String,
    is_high: bool,
}

impl Fact {
    fn unknown(name: &'static str) -> Self {
        Self {
            name,
            percent: None,
            note: "\u{a0}".into(),
            is_high: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Heat {
    Normal,
    Hot,
    VeryHot,
}

/// Apple's chips are made to work at up to about 100 degrees, and slow down above that.
fn heat_of(chip: f32) -> Heat {
    match chip {
        chip if chip >= 95.0 => Heat::VeryHot,
        chip if chip >= 80.0 => Heat::Hot,
        _ => Heat::Normal,
    }
}

fn degrees(value: f32) -> String {
    format!("{value:.0}\u{b0}")
}

/// How hot it is, across the whole width. Without numbers while they are on their way.
fn heat(now: Option<Temperature>) -> impl IntoView {
    let kind = now.map_or(Heat::Normal, |now| heat_of(now.chip));
    let words = match (now, kind) {
        (None, _) => "\u{a0}",
        (_, Heat::Normal) => "Normal",
        (_, Heat::Hot) => "Hot, from hard work",
        (_, Heat::VeryHot) => "Very hot, and may slow down",
    };
    let part = |name: &'static str, value: Option<f32>| {
        value.map(|value| view! { <div><dt>{name}</dt><dd>{degrees(value)}</dd></div> })
    };
    // From a room to the most that the chip may have.
    let filled = now.map_or(0.0, |now| (now.chip - 20.0) / 85.0 * 100.0);
    let filled = filled.clamp(0.0, 100.0);
    view! {
        <div class="mac-heat" class:is-high=kind == Heat::Hot class:is-critical=kind == Heat::VeryHot>
            <dl>
                <div class="mac-chip">
                    <dt>{if now.is_some_and(|now| now.hottest.is_some()) { "CPU average" } else { "Temperature" }}</dt>
                    <dd>{now.map_or("\u{2013}".into(), |now| format!("{:.0} \u{b0}C", now.chip))}</dd>
                </div>
                {part("Hottest spot", now.and_then(|now| now.hottest))}
                {part("SSD", now.and_then(|now| now.disk))}
                {part("Battery", now.and_then(|now| now.battery))}
            </dl>
            <i class="mac-bar" aria-hidden="true"><i style:width=format!("{filled:.0}%")></i></i>
            <p>{words}</p>
        </div>
    }
}

/// Storage is sold in thousands, memory in units of 1024.
pub fn size(bytes: u64, unit: u64) -> String {
    let mega = unit * unit;
    let giga = mega * unit;
    match bytes {
        b if b >= 10 * giga => format!("{} GB", b / giga),
        b if b >= giga => format!("{:.1} GB", b as f64 / giga as f64),
        b => format!("{} MB", b / mega),
    }
}

fn facts(status: Option<&MacStatus>) -> Vec<Fact> {
    let Some(status) = status else {
        let mut pending = Vec::new();
        if crate::host::is_mac() {
            pending.push(Fact::unknown("Battery"));
        }
        pending.extend(["Storage used", "Memory used", "Processor"].map(Fact::unknown));
        return pending;
    };
    let mut facts = Vec::new();
    let mut add = |name, percent: u32, note: String, is_high| {
        facts.push(Fact {
            name,
            percent: Some(percent),
            note,
            is_high,
        });
    };
    if crate::host::is_mac()
        && let Some(battery) = status.battery
    {
        let note = match (battery.charging, battery.on_power) {
            (true, _) => "Charging",
            (_, true) => "On power",
            _ => "Not on power",
        };
        let is_low = !battery.on_power && battery.percent < 20;
        add("Battery", battery.percent.into(), note.into(), is_low);
    }
    if let (Some(free), Some(total)) = (status.disk_free, status.disk_total) {
        let used = 100 - (free.min(total) * 100).checked_div(total).unwrap_or(0);
        let note = format!("{} free", size(free, 1000));
        add("Storage used", used as u32, note, is_low_space(free, total));
    }
    if let Some(free) = status.memory_free_percent {
        let note = match (status.memory_pressure, status.memory_total) {
            (Some(MemoryPressure::High), _) => "High pressure".into(),
            (Some(MemoryPressure::Critical), _) => "Critical".into(),
            (_, Some(total)) => format!("{} free", size(total * u64::from(free) / 100, 1024)),
            _ => String::new(),
        };
        let is_high = status
            .memory_pressure
            .is_some_and(|pressure| pressure != MemoryPressure::Normal);
        let used = 100_u32.saturating_sub(free.into());
        add("Memory used", used, note, is_high);
    }
    if let Some(load) = status.load {
        let cores = status.cores.max(1) as f64;
        let note = format!("{load:.1} of {} cores", status.cores);
        let percent = (load / cores * 100.0).round() as u32;
        add("Processor", percent, note, load > 1.5 * cores);
    }
    facts
}

// ---------------------------------------------------------------- Processes

/// The pid and the start.
type Key = (i32, Option<u64>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Asking,
    Stopping,
    /// It was asked to end, and is still there.
    Stuck,
}

/// The end of a long path tells the most.
fn short(folder: &str) -> String {
    let mut ends = folder.rmatch_indices('/').map(|(at, _)| &folder[at..]);
    match ends.nth(1) {
        Some(end) if folder.chars().count() > 40 => format!("\u{2026}{end}"),
        _ => folder.to_owned(),
    }
}

fn details(process: &MacProcess, now_ms: u64) -> String {
    let ports = process.ports.iter().map(|port| format!(":{port}"));
    let mut parts: Vec<String> = vec![ports.collect::<Vec<_>>().join(" ")];
    parts.extend(process.folder.as_deref().map(short));
    if process.ports.is_empty() {
        parts.push(format!("{:.0}% CPU", process.cpu_percent));
        parts.push(size(process.memory, 1024));
    } else if let Some(started) = process.started_ms {
        parts.push(format!("for {}", countdown(now_ms.saturating_sub(started))));
    }
    parts.retain(|part| !part.is_empty());
    parts.join(" \u{b7} ")
}

#[component]
fn Processes(
    title: &'static str,
    none: &'static str,
    #[prop(into)] list: Signal<Option<Vec<MacProcess>>>,
    step: RwSignal<Option<(Key, Step)>>,
    refresh: Callback<()>,
) -> impl IntoView {
    let key = |process: &MacProcess| (process.pid, process.started_ms);
    view! {
        <section class="group" aria-label=title>
            <h3>{title}</h3>
            {move || match list.with(|list| list.as_ref().map(Vec::len)) {
                None => Some(view! { <p class="group-note">"Loading\u{2026}"</p> }),
                Some(0) => Some(view! { <p class="group-note">{none}</p> }),
                Some(_) => None,
            }}
            <ul class="mac-card" class:is-empty=move || list.with(|list| list.as_ref().is_none_or(Vec::is_empty))>
                <For each=move || list.get().unwrap_or_default() key=key let:process>
                    {
                        let key = key(&process);
                        let latest = Memo::new(move |before: Option<&MacProcess>| {
                            let found = list.with(|list| {
                                let mut all = list.iter().flatten();
                                all.find(|p| (p.pid, p.started_ms) == key).cloned()
                            });
                            found.or_else(|| before.cloned()).unwrap_or_else(|| process.clone())
                        });
                        view! { <Row key=key process=latest step=step refresh=refresh /> }
                    }
                </For>
            </ul>
        </section>
    }
}

#[component]
fn Row(
    key: Key,
    process: Memo<MacProcess>,
    step: RwSignal<Option<(Key, Step)>>,
    refresh: Callback<()>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let root = NodeRef::<html::Div>::new();
    let error = RwSignal::new(None::<String>);
    let here = Memo::new(move |_| step.get().filter(|(k, _)| *k == key).map(|(_, step)| step));
    let name = move || process.with(|p| p.name.clone());
    let stop = move |force: bool| {
        let Some(started_ms) = key.1 else { return };
        step.set(Some((key, Step::Stopping)));
        spawn_local(async move {
            let body = StopProcess {
                pid: key.0,
                started_ms,
                force,
            };
            let result = ask::<_, Stopped>(cockpit, "POST", "/stop", Some(&body)).await;
            let next = match result {
                Ok(Stopped { gone: true }) => None,
                Ok(Stopped { gone: false }) => Some((key, Step::Stuck)),
                Err(failure) => {
                    error.try_set(Some(message(&failure)));
                    None
                }
            };
            if step.try_set(next).is_none() {
                if next.is_some() {
                    focus(root, "button");
                }
                refresh.try_run(());
            }
        });
    };
    let cancel = move || {
        step.set(None);
        refresh.run(());
        focus(root, "button");
    };
    let controls = move || {
        match here.get() {
        None => process.with(|p| p.kept.clone()).map_or_else(
            || {
                view! {
                    <button
                        type="button"
                        class="button is-small"
                        aria-label=move || format!("Stop {}", details_name(&process.get()))
                        disabled=move || key.1.is_none() || step.with(Option::is_some)
                        on:click=move |_| {
                            error.set(None);
                            step.set(Some((key, Step::Asking)));
                            focus(root, "button");
                        }
                    >
                        "Stop"
                    </button>
                }
                .into_any()
            },
            |why| view! { <span class="mac-kept">{why}</span> }.into_any(),
        ),
        Some(Step::Stopping) => {
            view! { <span class="mac-kept" role="status">"Stopping\u{2026}"</span> }.into_any()
        }
        // Cancel takes the place of the first button, so that a double tap does no harm.
        Some(Step::Asking) => view! {
            <button type="button" class="button is-small is-stop" on:click=move |_| stop(false)>"Stop it"</button>
            <button type="button" class="button is-small" on:click=move |_| cancel()>"Cancel"</button>
        }
        .into_any(),
        Some(Step::Stuck) => view! {
            <button type="button" class="button is-small is-stop" on:click=move |_| stop(true)>"Force quit"</button>
            <button type="button" class="button is-small" on:click=move |_| cancel()>"Leave it"</button>
        }
        .into_any(),
    }
    };
    view! {
        <li>
            <div class="mac-row" node_ref=root>
                <div class="mac-what" title=move || process.with(|p| p.folder.clone())>
                    <b>{name}</b>
                    <span role=move || here.get().map(|_| "status")>{move || match here.get() {
                        Some(Step::Asking) => process.with(|p| format!("End {}? What it has not saved is lost.", details_name(p))),
                        Some(Step::Stuck) => "It is still running. Forcing it gives it no time to clean up.".into(),
                        _ => process.with(|p| details(p, cockpit.now.get_untracked())),
                    }}</span>
                </div>
                {controls}
            </div>
            {move || error.get().map(|error| view! { <p class="mac-error" role="alert">{error}</p> })}
        </li>
    }
}

fn details_name(process: &MacProcess) -> String {
    match process.ports.first() {
        Some(port) => format!("{} on port {port}", process.name),
        None => process.name.clone(),
    }
}

// ---------------------------------------------------------------- Clipboard

/// What to do by hand where the browser does not let the page at the device's clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ByHand {
    No,
    /// Text of the Mac, to copy with a press of its own.
    Copy(String),
    /// A field to paste into.
    Send,
}

#[component]
fn Clipboard() -> impl IntoView {
    let cockpit = use_cockpit();
    let root = NodeRef::<html::Div>::new();
    let by_hand = RwSignal::new(ByHand::No);
    let typed = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    // Whether it is an error, and the words.
    let said = RwSignal::new(None::<(bool, String)>);
    let copier = Copier::new();
    let done = move |result: Result<String, String>| {
        busy.try_set(false);
        said.try_set(Some(match result {
            Ok(words) => (false, words),
            Err(words) => (true, words),
        }));
    };

    let copy = move || {
        said.set(None);
        by_hand.set(ByHand::No);
        busy.set(true);
        crate::dom::copy_later(
            async move {
                ask::<(), ClipboardText>(cockpit, "GET", "/clipboard", None)
                    .await
                    .map(|answer| answer.text)
            },
            move |answer| match answer {
                Err(failure) => done(Err(message(&failure))),
                Ok(None) => done(Ok("Copied. You can paste it on this device.".into())),
                Ok(Some(text)) => {
                    by_hand.try_set(ByHand::Copy(text));
                    done(Ok("The browser wants a press of its own for this:".into()));
                    focus(root, ".mac-by-hand button");
                }
            },
        );
    };

    let send = move |text: String| {
        if text.is_empty() {
            return done(Err("There is no text on this device's clipboard.".into()));
        }
        if text.len() > MAX_CLIPBOARD_BYTES {
            return done(Err(format!(
                "Only up to {} MB of text can be sent.",
                MAX_CLIPBOARD_BYTES >> 20
            )));
        }
        busy.set(true);
        spawn_local(async move {
            let content = ClipboardText { text };
            match ask::<_, ()>(cockpit, "PUT", "/clipboard", Some(&content)).await {
                Ok(()) => {
                    by_hand.try_set(ByHand::No);
                    typed.try_set(String::new());
                    done(Ok("Sent. You can paste it on the Mac.".into()));
                }
                Err(failure) => done(Err(message(&failure))),
            }
        });
    };
    let paste = move || {
        said.set(None);
        by_hand.set(ByHand::No);
        let refused = move || {
            by_hand.try_set(ByHand::Send);
            done(Ok(
                "The browser does not let this page read the clipboard. Paste the text here:"
                    .into(),
            ));
            focus(root, ".mac-by-hand textarea");
        };
        let clipboard = window().navigator().clipboard();
        // Missing on plain-http pages, and its method in some browsers.
        let is_there = js_sys::Reflect::has(&clipboard, &"readText".into()).unwrap_or(false);
        if !is_there {
            return refused();
        }
        busy.set(true);
        let read = clipboard.read_text();
        spawn_local(async move {
            match JsFuture::from(read).await {
                Ok(text) if busy.try_get_untracked().is_some() => {
                    send(text.as_string().unwrap_or_default());
                }
                Ok(_) => {}
                Err(_) => refused(),
            }
        });
    };

    view! {
            <div class="mac-part" node_ref=root>
                <div class="mac-what">
                    <b>"Clipboard"</b>
                    <span>"Text only. Passwords marked as secret stay on the Mac."</span>
                </div>
                <div class="mac-buttons">
                    <button type="button" class="button" disabled=busy on:click=move |_| copy()>"Copy from Mac"</button>
                    <button type="button" class="button" disabled=busy on:click=move |_| paste()>"Send to Mac"</button>
                </div>
                <p role="status" class="mac-said" class:is-error=move || said.with(|s| s.as_ref().is_some_and(|s| s.0))>
                    {move || said.get().map(|(_, words)| words)}
                </p>
                {move || match by_hand.get() {
                    ByHand::No => ().into_any(),
                    ByHand::Copy(text) => {
                        let shown = text.clone();
                        view! {
                            <div class="mac-by-hand">
                                <textarea readonly rows="3" aria-label="Text on the Mac's clipboard" prop:value=shown></textarea>
                                <button type="button" class="button is-primary" on:click=move |_| copier.copy(text.clone())>
                                    <CopyIcon copier=copier />
                                    {move || match copier.result() {
                                        None => "Copy",
                                        Some(true) => "Copied",
                                        Some(false) => "Select it and copy",
                                    }}
                                </button>
                            </div>
                        }.into_any()
                    }
                    ByHand::Send => view! {
                        <div class="mac-by-hand">
                            <textarea
                                rows="3"
                                aria-label="Text for the Mac's clipboard"
                                autocomplete="off"
                                autocapitalize="off"
                                spellcheck="false"
                                prop:value=typed
                                on:input=move |event| typed.set(event_target_value(&event))
                            ></textarea>
                            <button
                                type="button"
                                class="button is-primary"
                                disabled=move || busy.get() || typed.with(String::is_empty)
                                on:click=move |_| send(typed.get_untracked())
                            >
                                "Send"
                            </button>
                        </div>
                    }.into_any(),
                }}
            </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size(994_662_584_320, 1000), "994 GB");
        assert_eq!(size(38_654_705_664, 1024), "36 GB");
        assert_eq!(size(1_610_612_736, 1024), "1.5 GB");
        assert_eq!(size(300 << 20, 1024), "300 MB");
    }

    #[test]
    fn all_facts_are_shares() {
        let mut status = MacStatus {
            awake: KeepAwake {
                choice: AwakeFor::Off,
                until_ms: None,
                ended: None,
            },
            battery: None,
            disk_free: Some(25_000_000_000),
            disk_total: Some(100_000_000_000),
            memory_pressure: Some(MemoryPressure::Normal),
            memory_free_percent: Some(50),
            memory_total: Some(24 << 30),
            load: Some(18.0),
            cores: 12,
            temperature: None,
            booted_ms: None,
            servers: vec![],
            busiest: vec![],
        };
        let shown: Vec<_> = facts(Some(&status))
            .into_iter()
            .map(|fact| (fact.percent.unwrap(), fact.note, fact.is_high))
            .collect();
        assert_eq!(
            shown,
            [
                (75, "25 GB free".to_owned(), false),
                (50, "12 GB free".to_owned(), false),
                (150, "18.0 of 12 cores".to_owned(), false),
            ]
        );
        status.battery = Some(Battery {
            percent: 85,
            charging: false,
            on_power: false,
        });
        for kind in [protocol::HostKind::Server, protocol::HostKind::Mac] {
            crate::host::select(kind);
            for loaded in [None, Some(&status)] {
                let shown = facts(loaded);
                assert_eq!(
                    shown.iter().any(|fact| fact.name == "Battery"),
                    kind == protocol::HostKind::Mac
                );
                assert!(shown.iter().any(|fact| fact.name == "Processor"));
            }
        }
    }

    #[test]
    fn heat_in_words() {
        assert_eq!(degrees(67.6), "68\u{b0}");
        assert_eq!(heat_of(79.9), Heat::Normal);
        assert_eq!(heat_of(80.0), Heat::Hot);
        assert_eq!(heat_of(101.0), Heat::VeryHot);
    }

    #[test]
    fn awake_in_words() {
        let awake = |choice, until_ms| {
            let awake = KeepAwake {
                choice,
                until_ms,
                ended: None,
            };
            awake_words(Some(awake), 1_000)
        };
        assert_eq!(awake(AwakeFor::Off, None), None);
        let hour = awake(AwakeFor::OneHour, Some(3_601_000)).unwrap();
        assert_eq!(hour, "Stays awake for 1h 00m");
        assert!(
            awake(AwakeFor::UntilOff, None)
                .unwrap()
                .ends_with("turn it off")
        );
        assert_eq!(awake_words(None, 0), None);
    }

    #[test]
    fn processes_in_words() {
        let mut process = MacProcess {
            pid: 7,
            started_ms: Some(1_000),
            name: "node".into(),
            ports: vec![5173, 24678],
            folder: Some("~/w/app".into()),
            cpu_percent: 12.4,
            memory: 300 << 20,
            kept: None,
        };
        let text = details(&process, 121_000);
        assert_eq!(text, ":5173 :24678 \u{b7} ~/w/app \u{b7} for 2m 00s");
        assert_eq!(details_name(&process), "node on port 5173");
        assert_eq!(
            short("~/w/some/very/long/way/down/to/the/project/app"),
            "\u{2026}/project/app"
        );
        process.ports.clear();
        assert_eq!(details(&process, 0), "~/w/app \u{b7} 12% CPU \u{b7} 300 MB");
    }
}
