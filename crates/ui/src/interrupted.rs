//! The daemon's interrupted turns never enter the composer's live queue.

use leptos::{html, prelude::*};
use protocol::{InterruptedRun, LiveMessage, Recovery};
use wasm_bindgen_futures::spawn_local;

use crate::{
    api::{self, REQUEST_TIMEOUT_MS},
    dom::{local_minute, show_modal},
    icons::{Glyph, Icon},
    state::{Cockpit, use_cockpit},
};

const PATH: &str = "/api/interrupted";

#[derive(Clone, Copy, Default)]
pub struct Interrupted {
    runs: RwSignal<Vec<InterruptedRun>>,
    revision: StoredValue<u64>,
    busy: RwSignal<bool>,
    error: RwSignal<Option<String>>,
}

impl Interrupted {
    pub fn refresh(self, cockpit: Cockpit) {
        let Some(settings) = cockpit.settings.try_get_value() else {
            return;
        };
        let revision = self.revision.get_value() + 1;
        self.revision.set_value(revision);
        spawn_local(async move {
            let result = api::exchange(&settings, "GET", PATH, None, REQUEST_TIMEOUT_MS).await;
            if self.revision.try_get_value() != Some(revision) {
                return;
            }
            match result {
                Ok(runs) => self.runs.set(runs),
                Err(failure) => cockpit.check(&failure),
            }
        });
    }

    fn act(self, cockpit: Cockpit, action: Recovery) {
        if self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        self.error.set(None);
        let settings = cockpit.settings.get_value();
        spawn_local(async move {
            let body = serde_json::to_string(&action).ok();
            let result =
                api::exchange::<()>(&settings, "POST", PATH, body, REQUEST_TIMEOUT_MS).await;
            if let Err(failure) = result {
                cockpit.check(&failure);
                self.error.try_set(Some(failure.message()));
            }
            self.busy.try_set(false);
            self.refresh(cockpit);
        });
    }
}

#[component]
pub fn InterruptedChats() -> impl IntoView {
    let cockpit = use_cockpit();
    let review = cockpit.interrupted;
    let count = Memo::new(move |_| review.runs.with(Vec::len));
    let dialog = NodeRef::<html::Dialog>::new();
    let open = RwSignal::new(false);
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if open.get() && count.get() > 0 {
            if !dialog.open() {
                review.error.set(None);
                show_modal(&dialog);
            }
        } else if dialog.open() {
            dialog.close();
        }
    });
    let dictated = Memo::new(move |_| cockpit.voice.has_kept_elsewhere());
    view! {
        <Show when=move || count.get() != 0 || cockpit.schedule.missed() || dictated.get()>
            <div class="interrupted-bar">
            <crate::voice::KeptElsewhere />
            <Show when=move || cockpit.schedule.missed()>
                <button type="button" aria-haspopup="dialog" on:click=move |_|cockpit.schedule.review(cockpit)>"Overdue schedules"</button>
            </Show>
            <Show when=move || count.get() != 0>
            <button type="button" aria-haspopup="dialog" on:click=move |_| open.set(true)>
                {move || match count.get(){
                    1 => "1 interrupted chat".into(),
                    n => format!("{n} interrupted chats"),
                }}
                {move || (!cockpit.schedule.missed() && !dictated.get()).then_some(" · Review")}
            </button>
            </Show>
            </div>
        </Show>
        <dialog class="dialog interrupted-dialog" node_ref=dialog aria-labelledby="interrupted-title" on:close=move |_| open.set(false)>
            <div class="dialog-head">
                <h2 id="interrupted-title">"Interrupted chats"</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| open.set(false)>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <Show when=move || open.get()>
                <p class="muted">"Check the chat before sending. Nothing here is sent automatically."</p>
                {move || review.error.get().map(|text| view! { <p role="alert" class="is-error">{text}</p> })}
                {move || review.runs.get().into_iter().map(|run| {
                    let InterruptedRun { run_id, session_id, folder, title, started_ms, messages } = run;
                    let label = title.unwrap_or_else(|| session_id.clone());
                    let dismiss_id = session_id.clone();
                    let empty = messages.is_empty();
                    view! {
                        <section>
                            <strong>{folder.clone()}</strong>
                            <small>{format!("Started {}", local_minute(started_ms))}</small>
                            <p>{label}</p>
                            <div class="interrupted-actions">
                                <button class="button is-small" type="button" on:click=move |_| {
                                    open.set(false);
                                    cockpit.sidebar_open.set(false);
                                    cockpit.navigate(folder.clone(), Some(session_id.clone()), false);
                                }>"Open chat"</button>
                                {empty.then(|| view! {
                                    <button class="button is-small" type="button" disabled=review.busy on:click=move |_| {
                                        review.act(cockpit, Recovery::Dismiss { run_id, session_id: dismiss_id.clone() })
                                    }>"Dismiss"</button>
                                })}
                            </div>
                            {messages.into_iter().map(|message| waiting(cockpit, message)).collect_view()}
                        </section>
                    }
                }).collect_view()}
            </Show>
        </dialog>
    }
}

fn waiting(cockpit: Cockpit, message: LiveMessage) -> impl IntoView {
    let review = cockpit.interrupted;
    let id = message.id;
    let send_id = id.clone();
    let has_text = !message.text.trim().is_empty();
    view! {
        <div class="queued-text">{message.text}
            {(!message.images.is_empty()).then(|| view! { <small>"Images aren’t included. Attach them again in the chat."</small> })}
            {message.to.map(|_| view! { <small>"Originally for a subagent. Send text goes to the main chat."</small> })}
        </div>
        <div class="interrupted-actions">
            {has_text.then(|| view! {
                <button type="button" class="button is-small is-primary" disabled=review.busy on:click=move |_| {
                    review.act(cockpit, Recovery::Send { message_id: send_id.clone() })
                }>"Send text"</button>
            })}
            <button type="button" class="button is-small" disabled=review.busy on:click=move |_| {
                review.act(cockpit, Recovery::Drop { message_id: id.clone() })
            }>"Drop"</button>
        </div>
    }
}
