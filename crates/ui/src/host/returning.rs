use crate::{api, settings::Settings};
use leptos::prelude::*;

#[derive(Clone, PartialEq, serde::Deserialize)]
pub(super) struct Status {
    server: bool,
    busy: bool,
    error: Option<String>,
    pub(super) finished: Option<usize>,
    #[serde(default)]
    pub(super) confirm: bool,
    #[serde(default)]
    conflicts: Vec<String>,
}

#[component]
pub(crate) fn ReturnPanel(#[prop(optional)] frozen: bool) -> impl IntoView {
    let status = expect_context::<RwSignal<Option<Status>>>();
    let message = RwSignal::new(String::new());
    let sending = RwSignal::new(false);
    let send = move |action: &'static str| {
        if sending.get_untracked() {
            return;
        }
        sending.set(true);
        message.set(String::new());
        wasm_bindgen_futures::spawn_local(async move {
            let body = serde_json::json!({"action":action});
            let reply = api::exchange::<serde_json::Value>(
                &Settings::load(),
                "POST",
                "/api/host/return",
                Some(body.to_string()),
                120_000,
            )
            .await;
            if sending.is_disposed() {
                return;
            }
            sending.set(false);
            message.set(match reply {
                Err(e) => e.message(),
                Ok(_) if action == "return" && !super::is_mac() => {
                    "Return requested. Check progress on the Mac.".into()
                }
                Ok(_) => String::new(),
            });
        });
    };
    move || {
        let s = status.get()?;
        let label = if s.confirm {
            "Confirm return"
        } else if frozen || s.finished.is_some() {
            "Resume return"
        } else {
            "Return to Mac"
        };
        let action = if s.confirm { "confirm" } else { "return" };
        let note = if s.confirm {
            "Check the returned work. Copies resume after confirmation.".into()
        } else if let Some(e) = s.error {
            e
        } else if s.busy {
            format!(
                "Returning to the Mac… {} items completed.",
                s.finished.unwrap_or(0)
            )
        } else if s.finished.is_some() {
            "Return paused. Both copies are kept.".into()
        } else {
            String::new()
        };
        Some(view! {
            <section class="return-home">
                <span role="status">{note}" "{message}</span>
                {(!s.conflicts.is_empty()).then(|| view! {
                    <details open>
                        <summary>"Return details to review"</summary>
                        <ul>{s.conflicts.into_iter().map(|item|view!{<li>{item}</li>}).collect_view()}</ul>
                    </details>
                })}
                <button class="button" class:is-primary=s.confirm type="button" disabled=move || sending.get() || s.busy
                    on:click=move |_| send(action)>{label}</button>
                {(frozen && s.server).then(||view!{
                    <button class="button" type="button" disabled=sending on:click=move |_|send("continue")>"Continue here"</button>
                })}
            </section>
        })
    }
}

#[derive(Clone, serde::Deserialize)]
struct Export {
    id: String,
    path: String,
}

#[derive(Clone, serde::Deserialize)]
struct Item {
    #[serde(default)]
    unchanged: bool,
    action: String,
    locations: Vec<String>,
    entries: Vec<String>,
    exports: Vec<Export>,
}
type Report = std::collections::BTreeMap<String, Item>;

fn download(file: Export) -> impl IntoView {
    let busy = RwSignal::new(false);
    let error = RwSignal::new(String::new());
    let name = file.path.rsplit('/').next().unwrap_or_default().to_owned();
    let label = if name.ends_with(".md") {
        "Download Markdown".into()
    } else {
        format!("Download {name}")
    };
    let save = move |_| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(String::new());
        let (name, id) = (name.clone(), file.id.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let result = api::return_export(&Settings::load(), &id).await;
            if busy.is_disposed() {
                return;
            }
            busy.set(false);
            match result {
                Ok(blob) => {
                    if crate::export::save_blob(&blob, &name).is_none() {
                        error.set("Download failed.".into());
                    }
                }
                Err(e) => error.set(e.message()),
            }
        });
    };
    view! {
        <button type="button" class="button" on:click=save disabled=busy>{label}</button>
        <span role="status">{error}</span>
    }
}

fn row((path, item): (String, Item)) -> impl IntoView {
    view! {
        <li>
            <h2>{path}</h2>
            <p>{item.action}</p>
            {item.locations.into_iter().map(|line| view!{<p class="return-path">{line}</p>}).collect_view()}
            {(!item.entries.is_empty()).then(|| view!{
                <details open>
                    <summary>{format!("Differing entries ({})",item.entries.len())}</summary>
                    {item.entries.into_iter().map(|key|view!{<p class="return-path">{key}</p>}).collect_view()}
                </details>
            })}
            {item.exports.into_iter().map(download).collect_view()}
        </li>
    }
}

#[component]
pub(super) fn Review() -> impl IntoView {
    use crate::{icons::Logo, theme::ThemeButton};
    let retry = RwSignal::new(0);
    let report = LocalResource::new(move || {
        retry.track();
        async move {
            api::exchange::<Report>(
                &Settings::load(),
                "GET",
                "/api/host/return/results",
                None,
                api::REQUEST_TIMEOUT_MS,
            )
            .await
        }
    });
    view! {
        <div class="standby">
            <header class="topbar">
                <div class="brand"><Logo /><span class="wordmark">"cockpit"</span></div>
                <ThemeButton />
            </header>
            <main class="return-review">
                <section class="standby-summary">
                    <div><h1>"Returned to the Mac"</h1><p>"The Mac is active. Review the files and download exports before confirming."</p></div>
                </section>
                <Suspense fallback=||view!{<p role="status">"Loading results…"</p>}>
                    {move || report.get().map(|result| match result {
                        Ok(items) => {
                            let (same, changed): (Vec<_>,Vec<_>) = items.into_iter().partition(|(_,i)|i.unchanged);
                            view!{
                                <ul>{changed.into_iter().map(row).collect_view()}</ul>
                                {(!same.is_empty()).then(||view!{
                                    <details><summary>{format!("Unchanged ({})",same.len())}</summary>
                                        <ul>{same.into_iter().map(row).collect_view()}</ul>
                                    </details>
                                })}
                                <ReturnPanel />
                            }.into_any()
                        }
                        Err(err) => view!{
                            <p role="alert">{err.message()}</p>
                            <button class="button" on:click=move |_|retry.update(|n|*n+=1)>"Retry"</button>
                        }.into_any()
                    })}
                </Suspense>
            </main>
        </div>
    }
}
