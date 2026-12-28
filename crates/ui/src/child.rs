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
                .read(|chat| {
                    chat.children.try_with(|stack| {
                        stack.is_empty()
                            || (chat.codex.get()
                                && task.with(|t| stack.iter().all(|entry| entry.key != t.key)))
                    })
                })
                .unwrap_or(false)
    };
    let open = move |_| {
        if let Some(chat) = untrack(|| side.read(Some)) {
            // A narrow panel makes the chat (including its child dialogs) inert.
            let selected = task.get_untracked();
            if untrack(|| side.is_covering()) {
                side.close();
            }
            chat.children.update(|stack| stack.push(selected));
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

/// Keep every message until a new user entry in this child's own transcript confirms it.
/// Replaying the same page, including after closing the dialog, cannot confirm a repeat.
#[derive(Default)]
pub struct Pending {
    after: Option<String>,
    texts: Vec<String>,
}

impl Pending {
    fn push(&mut self, rows: &[HistoryItem], text: String) {
        if self.texts.is_empty() {
            self.after = rows
                .iter()
                .rev()
                .find(|row| matches!(row.body, HistoryBody::User { .. }))
                .map(|row| row.id.clone());
        }
        self.texts.push(text);
    }

    fn observe(&mut self, rows: &[HistoryItem], codex: bool) {
        let start = self
            .after
            .as_ref()
            .and_then(|id| rows.iter().position(|row| row.id == *id))
            .map_or(0, |i| i + 1);
        for row in &rows[start..] {
            let HistoryBody::User { text, .. } = &row.body else {
                continue;
            };
            self.after = Some(row.id.clone());
            // Claude may wrap the original text when forwarding it.
            if let Some(at) = self
                .texts
                .iter()
                .position(|s| text == s || (!codex && text.contains(s)))
            {
                self.texts.remove(at);
            }
        }
    }
}

#[component]
pub fn ChildView(chat: Chat, task: TaskInfo) -> impl IntoView {
    let cockpit = use_cockpit();
    let route = cockpit.route.get_untracked();
    let session = route.session.unwrap_or_default();
    let parent = chat
        .children
        .with_untracked(|stack| {
            stack
                .iter()
                .position(|t| t.key == task.key)?
                .checked_sub(1)
                .map(|i| stack[i].title.clone())
        })
        .or_else(|| untrack(|| cockpit.brain.member(&session)).map(|m| m.name));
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
            crate::dom::show_modal(&d);
        }
    });
    let items = RwSignal::new(Vec::<HistoryItem>::new());
    let before = RwSignal::new(None::<String>);
    let load_more = RwSignal::new(false);
    let scroller = NodeRef::<html::Div>::new();
    let pending = chat.child_messages;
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
                            if !earlier
                                && pending.with_untracked(|all| all.contains_key(&key.get_value()))
                            {
                                pending.update(|all| {
                                    let id = key.get_value();
                                    if let Some(queue) = all.get_mut(&id) {
                                        queue.observe(&page.items, codex);
                                        if queue.texts.is_empty() {
                                            all.remove(&id);
                                        }
                                    }
                                });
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
        let target = key.get_value();
        pending.update(|all| {
            items.with_untracked(|rows| {
                all.entry(target.clone())
                    .or_default()
                    .push(rows, text.clone());
            })
        });
        request_animation_frame(move || {
            if let Some(Some(n)) = scroller.try_get_untracked() {
                n.set_scroll_top(n.scroll_height());
            }
        });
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
            if let Err(e) = response {
                pending.try_update(|all| {
                    if let Some(queue) = all.get_mut(&target)
                        && let Some(at) = queue.texts.iter().rposition(|message| message == &text)
                    {
                        queue.texts.remove(at);
                    }
                });
                draft.try_set(text);
                error.try_set(Some(e.message()));
            } else {
                epoch.try_update(|n| *n += 1);
            }
            busy.try_set(false);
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
    let messages = move || {
        pending.with(|all| {
            all.get(&key.get_value())
                .map(|q| q.texts.clone())
                .unwrap_or_default()
        })
    };
    let waiting = move || {
        if chat.running.get() {
            "Waiting…"
        } else {
            "Delivery unconfirmed"
        }
    };
    let can_send = move || chat.running.get() && ready.get();
    view! {
        <dialog class="child-chat" node_ref=dialog aria-label="Subagent" on:close=move |_| chat.children.update(|stack| {
            if stack.last().is_some_and(|entry|entry.key==key.get_value()){stack.pop();}
        })>
            <div class="side-head">
                <button type="button" class="button is-quiet" on:click=move |_| if let Some(d)=dialog.get_untracked(){d.close()}>
                    "Back"{parent.map(|name|view!{<span class="child-parent">{name}</span>})}
                </button>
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
                    {move||messages().into_iter().map(|s|view!{<article class="entry is-user"><div class="prompt">{s}</div><small>{waiting}</small></article>}).collect_view()}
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

#[cfg(test)]
mod tests {
    use super::*;
    fn user(id: &str, text: &str) -> HistoryItem {
        HistoryItem {
            id: id.into(),
            timestamp_ms: None,
            body: HistoryBody::User {
                text: text.into(),
                image_count: 0,
                images: vec![],
            },
        }
    }

    #[test]
    fn codex_confirms_each_identical_message_only_once() {
        let mut queue = Pending::default();
        let mut history = vec![user("1", "continue")];
        queue.push(&history, "continue".into());
        queue.push(&history, "continue".into());
        history.push(user("2", "continue"));
        queue.observe(&history, true);
        queue.observe(&history, true);
        assert_eq!(queue.texts, ["continue"]);
        history.push(user("3", "continue"));
        queue.observe(&history, true);
        assert!(queue.texts.is_empty());
    }

    #[test]
    fn claude_must_include_the_original_text_to_confirm_each_relay() {
        let mut queue = Pending::default();
        queue.push(&[], "line 1\nline 2".into());
        queue.push(&[], "next".into());
        queue.observe(
            &[user("1", "line 1 line 2"), user("2", "message: next")],
            false,
        );
        assert_eq!(queue.texts, ["line 1\nline 2"]);
        queue.observe(
            &[
                user("2", "message: next"),
                user("3", "message: line 1\nline 2"),
            ],
            false,
        );
        assert!(queue.texts.is_empty());
    }
}
