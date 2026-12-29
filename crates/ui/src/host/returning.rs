use crate::{api, settings::Settings};
use leptos::prelude::*;

#[derive(Clone, PartialEq, serde::Deserialize)]
pub(super) struct Status {
    server: bool,
    busy: bool,
    error: Option<String>,
    pub(super) finished: Option<usize>,
    #[serde(default)]
    confirm: bool,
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
                        <summary>"Kept on the Mac for review"</summary>
                        <ul>{s.conflicts.into_iter().map(|item|view!{<li>{item}</li>}).collect_view()}</ul>
                    </details>
                })}
                <button class="button" type="button" disabled=move || sending.get() || s.busy
                    on:click=move |_| send(action)>{label}</button>
                {(frozen && s.server).then(||view!{
                    <button class="button" type="button" disabled=sending on:click=move |_|send("continue")>"Continue here"</button>
                })}
            </section>
        })
    }
}
