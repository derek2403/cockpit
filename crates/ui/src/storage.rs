//! The disk of the Mac: how full it is, and clearing what can be built or downloaded again.

use std::collections::HashSet;

use leptos::html;
use leptos::prelude::*;
use protocol::{
    ClearStorage, Cleared, NotCleared, STORAGE_FRESH_MS, StorageItem, StorageStatus, is_low_space,
};
use serde::{Serialize, de::DeserializeOwned};
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, Failure, REQUEST_TIMEOUT_MS};
use crate::format::age_words;
use crate::icons::{Glyph, Icon};
use crate::mac::size;
use crate::state::{Cockpit, use_cockpit};

/// Deleting a few million files takes its time.
const CLEAR_TIMEOUT_MS: u32 = 30 * 60_000;
/// More rows than these are shown on request.
const FIRST_ROWS: usize = 6;

#[derive(Clone, Copy)]
pub struct Storage {
    /// `None` until known, and with a daemon that cannot do it.
    status: RwSignal<Option<StorageStatus>>,
    /// Counts the requests, so that a late answer does not replace a newer one.
    asked: StoredValue<u32>,
}

async fn call<B: Serialize, T: DeserializeOwned>(
    cockpit: Cockpit,
    method: &str,
    path: &str,
    body: Option<&B>,
    timeout_ms: u32,
) -> Result<T, Failure> {
    let settings = cockpit
        .settings
        .try_get_value()
        .ok_or(Failure::Unreachable)?;
    let json = body.and_then(|body| serde_json::to_string(body).ok());
    let path = format!("/api/storage{path}");
    let result = api::exchange(&settings, method, &path, json, timeout_ms).await;
    result.inspect_err(|failure| cockpit.check(failure))
}

impl Storage {
    pub fn new() -> Self {
        Self {
            status: RwSignal::new(None),
            asked: StoredValue::new(0),
        }
    }

    /// Also while nobody looks at the block, as the button of the Mac warns as well.
    pub fn refresh(self, cockpit: Cockpit) {
        spawn_local(async move { drop(self.ask(cockpit, false).await) });
    }

    async fn ask(self, cockpit: Cockpit, measure: bool) -> Result<(), Failure> {
        let number = self.asked.try_get_value().unwrap_or(0) + 1;
        self.asked.try_set_value(number);
        let (method, path) = match measure {
            true => ("POST", "/measure"),
            false => ("GET", ""),
        };
        let status = call::<(), _>(cockpit, method, path, None, REQUEST_TIMEOUT_MS).await?;
        if self.asked.try_get_value() == Some(number) {
            self.status.try_set(Some(status));
        }
        Ok(())
    }

    /// Such as `14 GB`, if so little is free that it needs a warning.
    pub fn low(self) -> Option<String> {
        self.status.with(|status| {
            let status = status.as_ref().filter(|status| status.low)?;
            Some(size(status.free?, 1000))
        })
    }
}

/// Nobody needs to measure again what was measured a while ago, or runs already.
fn is_stale(status: &StorageStatus) -> bool {
    !status.measuring && !status.clearing && status.age_ms.is_none_or(|age| age > STORAGE_FRESH_MS)
}

fn items(status: &StorageStatus) -> impl Iterator<Item = &StorageItem> {
    status.build.iter().chain(&status.caches)
}

fn total<'a>(items: impl IntoIterator<Item = &'a StorageItem>) -> u64 {
    items.into_iter().filter_map(|item| item.size).sum()
}

fn amount(bytes: Option<u64>) -> String {
    match bytes {
        None => "Not measured".into(),
        Some(bytes) if bytes < 1_000_000 => "Under 1 MB".into(),
        Some(bytes) => size(bytes, 1000),
    }
}

fn folders(count: usize) -> String {
    match count {
        1 => "1 folder".into(),
        n => format!("{n} folders"),
    }
}

/// What clearing these means, before it is done.
fn consequences(items: &[StorageItem]) -> Vec<&'static str> {
    let has = |build: bool| items.iter().any(|item| item.kind.is_build() == build);
    match (has(true), has(false)) {
        (true, true) => vec![
            "Build files are built again when needed. The next build takes longer.",
            "Downloads are fetched again when needed. The next install takes longer.",
        ],
        (_, true) => vec!["They are downloaded again when needed. The next install takes longer."],
        _ => vec!["They are built again when needed. The next build takes longer."],
    }
}

/// The list changes under an open question, so it is asked about these, as they were.
type Question = RwSignal<Option<Vec<StorageItem>>>;

#[component]
pub fn StorageBlock() -> impl IntoView {
    let cockpit = use_cockpit();
    let storage = cockpit.mac.storage;
    let status = storage.status;
    let chosen = RwSignal::new(HashSet::<String>::new());
    let question: Question = RwSignal::new(None);
    // While this page waits for the answer, which is also when the daemon says so.
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let result = RwSignal::new(None::<(u64, Vec<NotCleared>)>);
    // Below a list that may be long.
    let outcome = NodeRef::<html::Div>::new();

    let measure = move || {
        error.set(None);
        spawn_local(async move {
            if let Err(failure) = storage.ask(cockpit, true).await {
                error.try_set(Some(failure.message()));
            }
        });
    };
    spawn_local(async move {
        let known = storage.ask(cockpit, false).await;
        // An older daemon does not know of it, and then the block is not there.
        if known.is_ok()
            && status.with_untracked(|s| s.as_ref().is_some_and(is_stale))
            && error.try_get_untracked().is_some()
        {
            measure();
        }
    });
    let clear = move |wanted: Vec<StorageItem>| {
        busy.set(true);
        error.set(None);
        result.set(None);
        spawn_local(async move {
            let ids = wanted.into_iter().map(|item| item.id).collect();
            let body = ClearStorage { ids };
            let answer: Result<Cleared, _> =
                call(cockpit, "POST", "/clear", Some(&body), CLEAR_TIMEOUT_MS).await;
            match answer {
                Ok(cleared) => {
                    // Answers that are still on their way are older.
                    storage.asked.try_update_value(|asked| *asked += 1);
                    status.try_set(Some(cleared.status));
                    chosen.try_set(HashSet::new());
                    result.try_set(Some((cleared.freed, cleared.refused)));
                }
                Err(failure) => {
                    // The connection can end before the work does, which goes on.
                    let _ = storage.ask(cockpit, false).await;
                    let goes_on = status
                        .try_with_untracked(|s| s.as_ref().is_some_and(|s| s.clearing))
                        .unwrap_or(true);
                    if !goes_on {
                        error.try_set(Some(failure.message()));
                    }
                }
            }
            busy.try_set(false);
            request_animation_frame(move || {
                if let Some(outcome) = outcome.try_get_untracked().flatten() {
                    let options = web_sys::ScrollIntoViewOptions::new();
                    options.set_block(web_sys::ScrollLogicalPosition::Nearest);
                    outcome.scroll_into_view_with_scroll_into_view_options(&options);
                }
            });
        });
    };

    let clearing =
        Memo::new(move |_| busy.get() || status.with(|s| s.as_ref().is_some_and(|s| s.clearing)));
    let measuring = Memo::new(move |_| status.with(|s| s.as_ref().is_some_and(|s| s.measuring)));
    // What is chosen and can still go.
    let picked = Memo::new(move |_| {
        status.with(|status| {
            let all = status.iter().flat_map(items);
            let can_go = all.filter(|item| item.in_use.is_none());
            chosen.with(|chosen| {
                can_go
                    .filter(|item| chosen.contains(&item.id))
                    .cloned()
                    .collect::<Vec<_>>()
            })
        })
    });
    let build =
        Signal::derive(move || status.with(|s| s.as_ref().map_or(Vec::new(), |s| s.build.clone())));
    let caches = Signal::derive(move || {
        status.with(|s| s.as_ref().map_or(Vec::new(), |s| s.caches.clone()))
    });
    let all_build = move || {
        let mut all = build.get();
        all.retain(|item| item.in_use.is_none());
        question.set(Some(all));
    };
    let nothing_to_build =
        Memo::new(move |_| build.with(|all| all.iter().all(|item| item.in_use.is_some())));
    let when = move || {
        status.with(|status| {
            let status = status.as_ref()?;
            Some(match status.measured_ms {
                _ if clearing.get() => "Clearing\u{2026} This can take a few minutes.".into(),
                _ if status.measuring => "Measuring\u{2026} This can take a minute.".into(),
                Some(at) => format!("Measured {}", age_words(cockpit.now.get(), at)),
                None => "Not measured yet".into(),
            })
        })
    };
    let is_there = Memo::new(move |_| status.with(Option::is_some));
    view! {
        <Show when=move || is_there.get()>
            <section class="group storage" aria-label="Storage">
                <h3>"Storage"</h3>
                <div class="mac-card">
                    <div class="mac-part">
                        {move || status.with(|s| s.as_ref().and_then(space))}
                        <div class="storage-line">
                            <span role="status">{when}</span>
                            <button type="button" class="button is-small" disabled=move || measuring.get() || clearing.get() on:click=move |_| measure()>
                                "Measure again"
                            </button>
                        </div>
                        {move || status.with(|s| s.as_ref().and_then(|s| s.problem.clone())).map(|problem| view! { <p class="group-note">{problem}</p> })}
                    </div>
                    <Group
                        title="Build files"
                        none="No build files were found in your projects."
                        list=build chosen=chosen clearing=clearing measuring=measuring
                    >
                        <button
                            type="button"
                            class="button is-small"
                            disabled=move || clearing.get() || nothing_to_build.get()
                            on:click=move |_| all_build()
                        >
                            "Clear all build files"
                        </button>
                    </Group>
                    <Group
                        title="Downloads of package managers"
                        none="None were found."
                        list=caches chosen=chosen clearing=clearing measuring=measuring
                    >
                        ""
                    </Group>
                    <Show when=move || !picked.with(Vec::is_empty)>
                        <div class="mac-part storage-chosen">
                            <span>{move || picked.with(|all| format!("{} chosen, {}", folders(all.len()), amount(Some(total(all)))))}</span>
                            <button type="button" class="button is-primary" disabled=clearing on:click=move |_| question.set(Some(picked.get_untracked()))>
                                "Clear"
                            </button>
                        </div>
                    </Show>
                </div>
                <div node_ref=outcome>
                <div role="status" class="storage-result">
                    {move || result.get().map(|(freed, refused)| told(freed, refused))}
                </div>
                {move || error.get().map(|error| view! {
                    <div class="error-box" role="alert"><Icon glyph=Glyph::Alert /><span>{error}<crate::host::OfflineLink /></span></div>
                })}
                </div>
                <Confirm question=question clear=Callback::new(clear) />
            </section>
        </Show>
    }
}

/// How full the disk is.
fn space(status: &StorageStatus) -> Option<impl IntoView + use<>> {
    let (free, all) = (status.free?, status.total?);
    let used = all.saturating_sub(free);
    let percent = (used * 100).checked_div(all).unwrap_or(0);
    let low = is_low_space(free, all);
    Some(view! {
        <div class="storage-space" class:is-high=low>
            <div class="storage-line">
                <b>{format!("{} free", size(free, 1000))}</b>
                <span>{format!("{} of {} used", size(used, 1000), size(all, 1000))}</span>
            </div>
            <i class="mac-bar" aria-hidden="true"><i style:width=format!("{percent}%")></i></i>
            {low.then(|| view! {
                <p class="mac-warning">
                    <Icon glyph=Glyph::Alert />
                    <span>{format!(
                        "{} is almost full. Programs can fail when nothing is left. Clear what can be made again.",
                        crate::host::current().possessive,
                    )}</span>
                </p>
            })}
        </div>
    })
}

fn told(freed: u64, refused: Vec<NotCleared>) -> impl IntoView {
    let freed = match freed {
        0 => "Nothing was freed.".to_owned(),
        // Under 1 MB begins a sentence elsewhere.
        bytes if bytes < 1_000_000 => "Freed less than 1 MB.".to_owned(),
        bytes => format!("Freed {}.", size(bytes, 1000)),
    };
    view! {
        <p><b>{freed}</b>{(!refused.is_empty()).then_some(" Not cleared:")}</p>
        {(!refused.is_empty()).then(|| view! {
            <ul>
                {refused.into_iter().map(|one| view! {
                    <li>{one.label.map(|label| format!("{label}: "))}{one.why}</li>
                }).collect_view()}
            </ul>
        })}
    }
}

#[component]
fn Group(
    title: &'static str,
    none: &'static str,
    #[prop(into)] list: Signal<Vec<StorageItem>>,
    chosen: RwSignal<HashSet<String>>,
    clearing: Memo<bool>,
    measuring: Memo<bool>,
    children: Children,
) -> impl IntoView {
    let all = RwSignal::new(false);
    let count = Memo::new(move |_| list.with(Vec::len));
    let is_long = Memo::new(move |_| count.get() > FIRST_ROWS);
    let shown = move || {
        let mut list = list.get();
        if !all.get() {
            list.truncate(FIRST_ROWS);
        }
        list
    };
    view! {
        <div class="storage-group">
            <div class="storage-line storage-head">
                <h4>{title}{move || list.with(|list| (!list.is_empty()).then(|| view! {
                    <span class="count">{amount(Some(total(list)))}</span>
                }))}</h4>
                {children()}
            </div>
            <Show when=move || count.get() == 0 && !measuring.get()>
                <p class="group-note">{none}</p>
            </Show>
            <ul>
                // A row is made anew when anything about it changes.
                <For each=shown key=|item| (item.id.clone(), item.size, item.changed_ms, item.in_use.clone()) let:item>
                    <Row item=item chosen=chosen clearing=clearing />
                </For>
            </ul>
            <Show when=move || is_long.get()>
                <button type="button" class="more" aria-expanded=move || all.get().to_string() on:click=move |_| all.update(|all| *all = !*all)>
                    {move || if all.get() { "Show fewer".to_owned() } else { format!("Show all {}", count.get()) }}
                </button>
            </Show>
        </div>
    }
}

#[component]
fn Row(
    item: StorageItem,
    chosen: RwSignal<HashSet<String>>,
    clearing: Memo<bool>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let id = StoredValue::new(item.id);
    let is_used = item.in_use.is_some();
    let is_on = move || !is_used && id.with_value(|id| chosen.with(|chosen| chosen.contains(id)));
    let choose = move |event| {
        let on = event_target_checked(&event);
        chosen.update(|chosen| {
            let id = id.get_value();
            if on {
                chosen.insert(id);
            } else {
                chosen.remove(&id);
            }
        });
    };
    let changed = item.changed_ms;
    let kind = item.kind.name();
    let about = move || match changed {
        Some(at) => format!("{kind}, changed {}", age_words(cockpit.now.get(), at)),
        None => kind.to_owned(),
    };
    view! {
        <li>
            <label class="storage-row" class:is-used=is_used>
                <input type="checkbox" prop:checked=is_on disabled=move || is_used || clearing.get() on:change=choose />
                <span class="storage-what">
                    <b>{item.label}</b>
                    <span>{about}</span>
                    {item.in_use.map(|why| view! { <span class="storage-why">{format!("In use. {why}.")}</span> })}
                </span>
                <span class="storage-size">{amount(item.size)}</span>
            </label>
        </li>
    }
}

#[component]
fn Confirm(question: Question, clear: Callback<Vec<StorageItem>>) -> impl IntoView {
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        let asks = question.with(Option::is_some);
        if asks && !dialog.open() {
            crate::dom::show_modal(&dialog);
        } else if !asks && dialog.open() {
            dialog.close();
        }
    });
    let yes = move |_| {
        if let Some(items) = question.get_untracked() {
            question.set(None);
            clear.run(items);
        }
    };
    view! {
        <dialog class="dialog storage-ask" node_ref=dialog aria-labelledby="storage-ask-title" on:close=move |_| question.set(None)>
            {move || question.get().map(|items| view! {
                <h2 id="storage-ask-title">{format!("Clear {} and free {}?", folders(items.len()), match total(&items) {
                    bytes if bytes < 1_000_000 => "less than 1 MB".to_owned(),
                    bytes => format!("about {}", size(bytes, 1000)),
                })}</h2>
                {consequences(&items).into_iter().map(|words| view! { <p>{words}</p> }).collect_view()}
                <div class="storage-buttons">
                    <button type="button" class="button" on:click=move |_| question.set(None)>"Cancel"</button>
                    <button type="button" class="button is-primary" on:click=yes>"Clear"</button>
                </div>
            })}
        </dialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::StorageKind;

    fn item(kind: StorageKind, size: Option<u64>) -> StorageItem {
        StorageItem {
            id: "a".into(),
            kind,
            label: "~/app/target".into(),
            size,
            changed_ms: None,
            in_use: None,
        }
    }

    #[test]
    fn measures_by_itself_only_what_is_old() {
        let mut status = StorageStatus::default();
        assert!(is_stale(&status));
        status.age_ms = Some(STORAGE_FRESH_MS);
        assert!(!is_stale(&status));
        status.age_ms = Some(STORAGE_FRESH_MS + 1);
        assert!(is_stale(&status));
        status.measuring = true;
        assert!(!is_stale(&status));
        (status.measuring, status.clearing) = (false, true);
        assert!(!is_stale(&status));
    }

    #[test]
    fn sizes_and_consequences_in_words() {
        assert_eq!(amount(None), "Not measured");
        assert_eq!(amount(Some(4_096)), "Under 1 MB");
        assert_eq!(amount(Some(42_000_000_000)), "42 GB");
        assert_eq!(
            (folders(1), folders(3)),
            ("1 folder".into(), "3 folders".into())
        );
        let build = item(StorageKind::Rust, Some(5));
        let cache = item(StorageKind::Npm, None);
        assert_eq!(total([&build, &cache, &build]), 10);
        assert_eq!(consequences(&[build.clone(), cache.clone()]).len(), 2);
        assert!(consequences(&[build])[0].contains("built again when needed"));
        assert!(consequences(&[cache])[0].contains("downloaded again"));
    }
}
