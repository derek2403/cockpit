//! The parent remains mounted behind the dialog, including its scroll position and draft.
use crate::{
    api,
    ask::Questions,
    chat::{Chat, on_copy_click},
    dom::{is_hidden, sleep},
    entry::EntryView,
    icons::{Glyph, Icon},
    panel::use_side,
    route::encode,
    state::use_cockpit,
    tasks::StopTask,
    timeline::Timeline,
};
use leptos::{ev, html, prelude::*};
use protocol::{
    Agent, ChildPage, HistoryBody, HistoryItem, HistoryPage, TaskInfo, TaskKind, TaskState,
};
use wasm_bindgen_futures::spawn_local;

#[component]
pub fn OpenChild(task: Signal<TaskInfo>) -> impl IntoView {
    let side = use_side();
    let available = move || {
        task.with(|t| t.kind == TaskKind::Agent && !t.key.is_empty())
            && side
                .read(|chat| chat.child.try_with(Option::is_none))
                .unwrap_or(false)
    };
    let open = move |_| {
        if let Some(chat) = untrack(|| side.read(Some)) {
            chat.child.set(Some(task.get_untracked()));
        }
    };
    view! {<Show when=available><button type="button" class="more open-child" on:click=open>
        "Open"<span class="visually-hidden">" " {move||task.with(|t|t.title.clone())}</span>
    </button></Show>}
}

/// A Codex collaboration may involve more than one thread.
#[component]
pub fn ChildLinks(input: std::sync::Arc<serde_json::Value>) -> impl IntoView {
    let title = input["prompt"].as_str().unwrap_or("Codex subagent");
    input["children"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|key| {
            let key = key.as_str()?.to_owned();
            let task = TaskInfo {
                key,
                title: title.chars().take(120).collect(),
                kind: TaskKind::Agent,
                agent_type: None,
                model: None,
                state: TaskState::Unknown,
                background: true,
                activity: None,
                tool_count: 0,
                started_at_ms: None,
                ended_at_ms: None,
            };
            Some(view! {<OpenChild task=Signal::stored(task) />})
        })
        .collect_view()
}

fn merge(items: &mut Vec<HistoryItem>, mut newer: Vec<HistoryItem>, older: bool) {
    if older {
        newer.append(items);
        *items = newer;
    } else {
        let cut = newer
            .first()
            .and_then(|row| items.iter().position(|known| row.id == known.id))
            .unwrap_or(0);
        items.truncate(cut);
        items.append(&mut newer);
    }
}

#[component]
pub fn ChildView(chat: Chat, task: TaskInfo) -> impl IntoView {
    let cockpit = use_cockpit();
    let route = cockpit.route.get_untracked();
    let session = route.session.unwrap_or_default();
    let path = StoredValue::new(format!("/api/sessions/{session}/child"));
    let query = format!(
        "{}?folder={}&key={}",
        path.get_value(),
        encode(&route.folder.unwrap_or_default()),
        encode(&task.key)
    );
    let key = StoredValue::new(task.key.clone());
    let title = task.title.clone();
    let task = Signal::stored(task);
    let codex = chat.codex.get_untracked();
    let error = RwSignal::new(None::<String>);
    let failed = RwSignal::new(None::<String>);
    let ready = RwSignal::new(false);
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        if let Some(d) = dialog.get() {
            let _ = d.show_modal();
        }
    });
    let items = RwSignal::new(Vec::<HistoryItem>::new());
    let before = RwSignal::new(None::<String>);
    let load_more = RwSignal::new(false);
    let scroller = NodeRef::<html::Div>::new();
    let pending = RwSignal::new(None::<String>);
    let draft = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let live = Memo::new(move |_| {
        chat.working.with(|rows| {
            rows.iter()
                .any(|row| row.can_stop && row.task.key == key.get_value())
        })
    });
    let settings = cockpit.settings.get_value();
    let epoch = RwSignal::new(0u32);
    Effect::new(move |_| {
        let generation = epoch.get();
        let settings = settings.clone();
        let query = query.clone();
        let older = load_more.get_untracked();
        spawn_local(async move {
            let mut first = true;
            loop {
                if epoch.try_get_untracked() != Some(generation) {
                    break;
                }
                let running = chat.running.get_untracked();
                if is_hidden() {
                    sleep(1000).await;
                    continue;
                }
                let earlier = older && first;
                let url = if earlier {
                    format!(
                        "{query}&before={}",
                        encode(&before.get_untracked().unwrap_or_default())
                    )
                } else {
                    query.clone()
                };
                let result = api::exchange::<ChildPage>(
                    &settings,
                    "GET",
                    &url,
                    None,
                    api::REQUEST_TIMEOUT_MS,
                )
                .await;
                if epoch.try_get_untracked() != Some(generation) {
                    break;
                }
                load_more.set(false);
                match result {
                    Ok(page) => {
                        failed.set(None);
                        ready.set(page.can_send);
                        if earlier
                            || before.get_untracked().is_none()
                                && items.with_untracked(Vec::is_empty)
                        {
                            before.set(page.before)
                        }
                        let changed =
                            earlier || !items.with_untracked(|rows| rows.ends_with(&page.items));
                        if changed {
                            if let Some(text)=pending.get_untracked() && page.items.iter().any(|i|matches!(&i.body,HistoryBody::User{text:seen,..} if seen==&text || seen.contains(&text))){
                                pending.set(None);
                            }
                            let old = scroller
                                .get_untracked()
                                .map(|n| (n.scroll_height(), n.scroll_top(), n.client_height()));
                            items.update(|rows| merge(rows, page.items, earlier));
                            request_animation_frame(move || {
                                if let Some(n) = scroller.get_untracked()
                                    && let Some((height, y, client)) = old
                                {
                                    if earlier {
                                        n.set_scroll_top(y + n.scroll_height() - height)
                                    } else if height - y - client < 60 {
                                        n.set_scroll_top(n.scroll_height())
                                    }
                                }
                            });
                        }
                    }
                    Err(e) => {
                        failed.set(Some(e.message()));
                    }
                }
                if !running && !earlier {
                    break;
                }
                first = false;
                sleep(1000).await;
            }
        });
    });
    let entries = move || {
        let mut timeline = Timeline::default();
        timeline.merge_tail(HistoryPage {
            agent: if codex { Agent::Codex } else { Agent::Claude },
            session_id: session.clone(),
            items: items.get(),
            prev_cursor: None,
            completed_run_id: None,
            model: None,
            context: None,
        });
        timeline
            .entries()
            .into_iter()
            .map(|entry| view! {<EntryView entry=entry/>})
            .collect_view()
    };
    let submit = move || {
        let text = draft.get_untracked();
        if text.trim().is_empty() || busy.get_untracked() || !ready.get_untracked() {
            return;
        }
        let settings = cockpit.settings.get_value();
        let data = serde_json::json!({"key":key.get_value(),"text":text});
        let url = path.get_value();
        busy.set(true);
        pending.set(Some(text.clone()));
        draft.set(String::new());
        error.set(None);
        spawn_local(async move {
            let response = api::exchange::<()>(
                &settings,
                "POST",
                &url,
                Some(data.to_string()),
                api::REQUEST_TIMEOUT_MS,
            )
            .await;
            if busy.try_set(false).is_some() {
                return;
            }
            if let Err(e) = response {
                draft.set(text);
                error.set(Some(e.message()));
                pending.set(None);
            } else {
                epoch.update(|n| *n += 1);
            }
        });
    };
    let typing = move |event: ev::KeyboardEvent| {
        if event.key() == "Enter"
            && !event.shift_key()
            && !event.is_composing()
            && event.key_code() != 229
        {
            event.prevent_default();
            submit()
        }
    };
    let waiting = move || {
        busy.get()
            || chat.unread.with(|all| {
                all.iter()
                    .any(|m| m.to.as_deref() == Some(&key.get_value()))
            })
    };
    let can_send = move || chat.running.get() && ready.get();
    view! {
        <dialog class="child-chat" node_ref=dialog aria-label="Subagent" on:close=move |_| chat.child.set(None)>
            <div class="side-head">
                <button type="button" class="button is-quiet" on:click=move |_| if let Some(d)=dialog.get_untracked(){d.close()}>"Back"</button>
                <b>{if codex {"Codex"}else{"Claude"}}" · "{title}</b>
                <Show when=move||live.get()><StopTask task=task /></Show>
            </div>
            <div class="scroller" node_ref=scroller>
                <div class="column">
                    <Show when=move||before.with(Option::is_some)>
                        <div class="older"><button type="button" class="button" disabled=load_more on:click=move |_|{load_more.set(true);epoch.update(|n|*n+=1)}>"Load earlier messages"</button></div>
                    </Show>
                    <div class="entries" on:click=on_copy_click>{entries}</div>
                    {move||failed.get().map(|s|view!{<p role="alert">{s}</p>})}
                    {move||pending.get().map(|s|view!{<article class="entry is-user"><div class="prompt">{s}</div><small>{move||if waiting(){"Waiting…"}else if codex{"Sent to Codex"}else{"Sent to Claude to pass on"}}</small></article>})}
                </div>
            </div>
            <div class="composer">
                <Questions chat=chat child=key.get_value() />
                {move||error.get().map(|s|view!{<p role="alert">{s}</p>})}
                <Show when=can_send fallback=||view!{<p class="muted">"This subagent cannot take messages here."</p>}>
                    <div class="composer-box">
                        <textarea rows="2" aria-label="Message this subagent" placeholder="Message this subagent…" prop:value=move||draft.get() disabled=busy
                            on:input=move |ev|draft.set(event_target_value(&ev)) on:keydown=typing></textarea>
                        <div class="composer-foot">
                            <span class="muted">{if codex{"Direct to this subagent"}else{"Passed on by Claude"}}</span>
                            <button type="button" class="send" aria-label="Send to subagent" disabled=move||busy.get()||draft.with(|s|s.trim().is_empty()) on:click=move |_|submit()><Icon glyph=Glyph::Send /></button>
                        </div>
                    </div>
                </Show>
            </div>
        </dialog>
    }
}
