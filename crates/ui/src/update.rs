//! Which version of cockpit is installed, installing a newer one, and noticing that this
//! page is older than what the server has.

use leptos::html;
use leptos::prelude::*;
use protocol::{InstalledVersion, SetUpdate, UpdateKind, UpdateStatus, UpdateStep};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, Failure, REQUEST_TIMEOUT_MS};
use crate::dom::{is_hidden, local_minute, on_wake, sleep};
use crate::icons::{Glyph, Icon};
use crate::state::{Cockpit, use_cockpit};

#[derive(Clone, Copy)]
pub struct Updates {
    /// `None` until known, and with a daemon that cannot do it.
    status: RwSignal<Option<UpdateStatus>>,
    /// The server has another page than this one.
    stale: RwSignal<bool>,
    open: RwSignal<bool>,
    /// Started here, so this page loads itself again afterwards.
    mine: StoredValue<bool>,
}

async fn call(cockpit: Cockpit, wanted: Option<SetUpdate>) -> Result<UpdateStatus, Failure> {
    let settings = cockpit
        .settings
        .try_get_value()
        .ok_or(Failure::Unreachable)?;
    let method = if wanted.is_some() { "PUT" } else { "GET" };
    let json = wanted.and_then(|wanted| serde_json::to_string(&wanted).ok());
    let result = api::exchange(&settings, method, "/api/update", json, REQUEST_TIMEOUT_MS).await;
    result.inspect_err(|failure| cockpit.check(failure))
}

/// The script, the program and the styles of this page. Each has a name that changes with its
/// content, and a new version may change only one of them.
fn own_files() -> Vec<String> {
    const FILES: &str = "link[rel=modulepreload], link[rel=preload], link[rel=stylesheet]";
    let Ok(links) = document().query_selector_all(FILES) else {
        return Vec::new();
    };
    (0..links.length())
        .filter_map(|at| links.get(at)?.dyn_into::<web_sys::Element>().ok())
        .filter_map(|link| link.get_attribute("href"))
        .collect()
}

/// False also for anything that is not the page, such as an error of a proxy.
fn is_newer(page: &str, own: &[String]) -> bool {
    page.contains("modulepreload") && own.iter().any(|file| !page.contains(file.as_str()))
}

impl Updates {
    pub fn new() -> Self {
        Self {
            status: RwSignal::new(None),
            stale: RwSignal::new(false),
            open: RwSignal::new(false),
            mine: StoredValue::new(false),
        }
    }

    pub fn refresh(self, cockpit: Cockpit) {
        if !crate::host::is_mac() || is_hidden() {
            return;
        }
        spawn_local(async move {
            if let Ok(status) = call(cockpit, None).await {
                self.status.try_set(Some(status));
            }
        });
    }

    async fn look(self, cockpit: Cockpit) {
        let own = own_files();
        let Ok(page) = api::own_page().await else {
            return;
        };
        if !is_newer(&page, &own) {
            return;
        }
        self.stale.try_set(true);
        // What is being dictated would be lost. `follow` comes here again, and there is a button.
        let holds = untrack(|| cockpit.voice.holds_anything());
        if self.mine.try_get_value() == Some(true) && !holds {
            reload();
        }
    }

    /// The daemon may be a new one now.
    pub fn connected(self, cockpit: Cockpit) {
        if !crate::host::is_mac() {
            return;
        }
        self.refresh(cockpit);
        spawn_local(self.follow(cockpit));
    }

    async fn follow(self, cockpit: Cockpit) {
        self.look(cockpit).await;
        // A page that is published elsewhere follows a little later.
        for _ in 0..24 {
            if self.mine.try_get_value() != Some(true) {
                return;
            }
            sleep(5_000).await;
            self.look(cockpit).await;
        }
        // There was no new page in it. The next one may be somebody else's update.
        if self.status.try_with_untracked(at_rest) == Some(true) {
            self.mine.try_set_value(false);
        }
    }

    /// The daemon says that an update went on. It may have brought a new page without
    /// ending the daemon, and then no new connection tells of it.
    pub fn changed(self, cockpit: Cockpit) {
        if !crate::host::is_mac() || is_hidden() {
            return;
        }
        spawn_local(async move {
            let Ok(status) = call(cockpit, None).await else {
                return;
            };
            let ended = status.step == UpdateStep::Idle && status.problem.is_none();
            if status.step == UpdateStep::Idle && !ended {
                // The next new page may be somebody else's update.
                self.mine.try_set_value(false);
            }
            self.status.try_set(Some(status));
            if ended {
                self.follow(cockpit).await;
            }
        });
    }

    fn change(self, cockpit: Cockpit, on: bool, error: RwSignal<Option<String>>) {
        error.set(None);
        self.mine.set_value(on);
        spawn_local(async move {
            match call(cockpit, Some(SetUpdate { on })).await {
                Ok(status) => drop(self.status.try_set(Some(status))),
                Err(failure) => drop(error.try_set(Some(failure.message()))),
            }
        });
    }

    fn kind(self) -> UpdateKind {
        self.status
            .with(|s| s.as_ref().map_or(UpdateKind::Full, |s| s.kind))
    }

    fn step(self) -> UpdateStep {
        self.status
            .with(|s| s.as_ref().map_or(UpdateStep::Idle, |s| s.step))
    }

    /// What the button in the top bar says, if there is a reason for it.
    fn call_to(self) -> Option<&'static str> {
        match self.step() {
            UpdateStep::Building | UpdateStep::Waiting => Some("Updating"),
            UpdateStep::Installing => Some("Installing"),
            UpdateStep::Idle if self.stale.get() => Some("Reload"),
            UpdateStep::Idle => self
                .status
                .with(|s| s.as_ref().is_some_and(|s| s.count > 0))
                .then_some("Update"),
        }
    }
}

fn at_rest(status: &Option<UpdateStatus>) -> bool {
    status.as_ref().is_none_or(|s| s.step == UpdateStep::Idle)
}

/// What sets an update apart that leaves the daemon alone.
fn spares(kind: UpdateKind) -> Option<&'static str> {
    match kind {
        UpdateKind::Full => None,
        UpdateKind::Screen => {
            Some("Only the screen changes. It installs right away and nothing is interrupted.")
        }
        UpdateKind::Docs => {
            Some("Only the documentation changes. Nothing is built and nothing is interrupted.")
        }
    }
}

/// Drafts and the place in the app are saved all the time, but not a dictation.
fn reload() {
    let _ = window().location().reload();
}

#[component]
pub fn UpdateButton() -> impl IntoView {
    let cockpit = use_cockpit();
    let update = cockpit.update;
    on_wake(move |_| {
        if !is_hidden() {
            update.refresh(cockpit);
            spawn_local(update.look(cockpit));
        }
    });
    let label = Memo::new(move |_| update.call_to());
    view! {
        {move || label.get().map(|label| view! {
            <button type="button" class="button is-small update-button" title="A newer version of cockpit" on:click=move |_| {
                update.refresh(cockpit);
                update.open.set(true);
            }>
                <Icon glyph=Glyph::Download /><span>{label}</span><i aria-hidden="true"></i>
            </button>
        })}
    }
}

fn version(installed: InstalledVersion) -> impl IntoView {
    view! {
        <p>{installed.subject}<br /><span>{local_minute(installed.date_ms)}" · "{installed.commit}</span></p>
    }
}

#[component]
pub fn VersionRow(leave: RwSignal<bool>) -> impl IntoView {
    let cockpit = use_cockpit();
    let update = cockpit.update;
    update.refresh(cockpit);
    let installed = move || update.status.with(|s| s.as_ref()?.installed.clone());
    view! {
        {move || installed().map(|installed| view! {
            <div class="version-row">
                <span>"Version"<small>{local_minute(installed.date_ms)}" · "{installed.commit}</small></span>
                <button type="button" class="button is-small" on:click=move |_| {
                    leave.set(false);
                    update.open.set(true);
                }>"Updates"</button>
            </div>
        })}
    }
}

fn list(items: Vec<String>) -> impl IntoView {
    let rows: Vec<_> = items
        .into_iter()
        .map(|item| view! { <li>{item}</li> })
        .collect();
    view! { <ul>{rows}</ul> }
}

#[component]
pub fn UpdateDialog() -> impl IntoView {
    let cockpit = use_cockpit();
    let update = cockpit.update;
    let open = update.open;
    let error = RwSignal::new(None::<String>);
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if open.get() && !dialog.open() {
            error.set(None);
            crate::dom::show_modal(&dialog);
        } else if !open.get() && dialog.open() {
            dialog.close();
        }
    });
    let body = move || {
        let status = update.status.get().unwrap_or_default();
        let step = status.step;
        let has_new = status.count > 0;
        let more = status.count.saturating_sub(status.changes.len());
        let says = match step {
            UpdateStep::Idle if update.stale.get() => {
                Some("The new version is installed. This page is still the old one.")
            }
            UpdateStep::Idle if !has_new => Some("This is the newest version."),
            UpdateStep::Idle => spares(status.kind),
            UpdateStep::Building if status.kind == UpdateKind::Screen => {
                Some("Building the new screen. Nothing is interrupted.")
            }
            UpdateStep::Building => {
                Some("Building the new version. You can keep working meanwhile.")
            }
            UpdateStep::Waiting if status.running.is_empty() => {
                Some("Built. It is installed in a few seconds.")
            }
            UpdateStep::Waiting => Some("Built. It is installed when nothing runs any more."),
            UpdateStep::Installing if status.kind != UpdateKind::Full => {
                Some("Installing the new screen. Nothing is interrupted.")
            }
            UpdateStep::Installing => Some("Installing. cockpit is back in a few seconds."),
        };
        let waits = matches!(
            step,
            UpdateStep::Idle | UpdateStep::Building | UpdateStep::Waiting
        ) && !status.running.is_empty()
            && (has_new || step != UpdateStep::Idle);
        view! {
            {says.map(|says| view! { <p role="status">{says}</p> })}
            {(update.stale.get() && cockpit.voice.holds_anything()).then(|| view! {
                <p class="update-note">"A dictation is not written down yet. Loading the page again would lose it."</p>
            })}
            {status.problem.map(|problem| view! { <p class="is-error" role="alert">{problem}</p> })}
            {status.installed.map(|installed| view! { <h3>"Installed"</h3>{version(installed)} })}
            {has_new.then(|| view! {
                <h3>"New"</h3>
                {list(status.changes)}
                {(more > 0).then(|| view! { <p class="update-note">{format!("And {more} more")}</p> })}
            })}
            {waits.then(|| view! {
                <h3>{if step == UpdateStep::Idle { "It lets these finish first" } else { "Waiting for" }}</h3>
                {list(status.running)}
            })}
        }
    };
    let action = Memo::new(move |_| {
        let has_new = update
            .status
            .with(|s| s.as_ref().is_some_and(|s| s.count > 0));
        match update.step() {
            UpdateStep::Idle if update.stale.get() => Some("Reload"),
            UpdateStep::Idle if has_new => Some("Update now"),
            UpdateStep::Building | UpdateStep::Waiting => Some("Cancel the update"),
            _ => None,
        }
    });
    view! {
        <dialog class="dialog update-dialog" node_ref=dialog aria-labelledby="update-title" on:close=move |_| open.set(false)>
            <div class="dialog-head">
                <h2 id="update-title">"cockpit version"</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| open.set(false)>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <Show when=move || open.get()>
                {body}
                {move || error.get().map(|error| view! { <p class="is-error" role="alert">{error}</p> })}
                <Show when=move || action.get() == Some("Update now") && update.kind() == UpdateKind::Full>
                    <p class="update-note">"Terminals that only wait for a command are closed."</p>
                </Show>
            </Show>
            {move || action.get().map(|action| view! {
                <button
                    type="button"
                    class="button"
                    class:is-primary=action != "Cancel the update"
                    on:click=move |_| match action {
                        "Reload" => reload(),
                        action => update.change(cockpit, action == "Update now", error),
                    }
                >{action}</button>
            })}
        </dialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_script_program_or_style_means_another_version() {
        let page = r#"<link rel="stylesheet" href="/app-5c.css"><link rel="modulepreload" href="/ui-2b.js"><link rel="preload" href="/ui-9f_bg.wasm">"#;
        let own = |files: [&str; 3]| files.map(str::to_owned);
        let same = own(["/app-5c.css", "/ui-2b.js", "/ui-9f_bg.wasm"]);
        assert!(!is_newer(page, &same));
        for old in [
            own(["/app-5c.css", "/ui-1a.js", "/ui-9f_bg.wasm"]),
            own(["/app-5c.css", "/ui-2b.js", "/ui-8e_bg.wasm"]),
            own(["/app-4d.css", "/ui-2b.js", "/ui-9f_bg.wasm"]),
        ] {
            assert!(is_newer(page, &old), "{old:?}");
            assert!(!is_newer("<h1>502 Bad Gateway</h1>", &old));
        }
    }
}
