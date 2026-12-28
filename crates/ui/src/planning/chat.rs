use super::*;
use crate::{
    agent::{AgentMark, agent_name},
    format::model_label,
    markdown,
};
use protocol::{BrainMember, PlanMessage};
use std::collections::HashSet;

fn recipients(members: &[BrainMember], excluded: &HashSet<String>) -> Vec<String> {
    members
        .iter()
        .filter(|m| !excluded.contains(&m.session_id))
        .map(|m| m.session_id.clone())
        .collect()
}

#[component]
pub(super) fn Conversation(room: Room) -> impl IntoView {
    let task = room.task;
    let draft_key = StoredValue::new(format!("cockpit.plan.draft.{}", room.id.get_value()));
    let draft = RwSignal::new(storage::get(&draft_key.get_value()).unwrap_or_default());
    let field = NodeRef::<html::Textarea>::new();
    let scroll = NodeRef::<html::Div>::new();
    let pinned = StoredValue::new(true);
    let write = move |text: String| {
        storage::set(&draft_key.get_value(), &text);
        draft.set(text);
    };
    let suggest = Callback::new(move |prompt: &'static str| {
        write(prompt.to_owned());
        if let Some(field) = field.get_untracked() {
            let _ = field.focus();
        }
    });
    let done = move || task.with(|t| t.as_ref().is_none_or(|t| t.done));
    let members = Memo::new(move |_| {
        task.with(|t| t.as_ref().map(|t| t.members.clone()).unwrap_or_default())
    });
    let empty = move || members.with(Vec::is_empty);
    let started = Memo::new(move |_| room.has_messages());
    let messages = Memo::new(move |_| {
        room.plan
            .with(|p| p.as_ref().map(|p| p.messages.clone()).unwrap_or_default())
    });
    Effect::new(move || {
        messages.track();
        if pinned.get_value() {
            request_animation_frame(move || {
                // The page may be gone by the next frame.
                if let Some(el) = scroll.try_get_untracked().flatten() {
                    el.set_scroll_top(el.scroll_height());
                }
            });
        }
    });
    // Returning from a lead chat should not silently re-invite excluded leads.
    let audience_key = StoredValue::new(format!("cockpit.plan.excluded.{}", room.id.get_value()));
    let excluded = RwSignal::new(
        storage::get(&audience_key.get_value())
            .and_then(|s| serde_json::from_str::<HashSet<String>>(&s).ok())
            .unwrap_or_default(),
    );
    Effect::new(move || {
        let json = excluded.with(|ids| serde_json::to_string(ids).unwrap_or_default());
        storage::set(&audience_key.get_value(), &json);
    });
    let selected = Memo::new(move |_| members.with(|ms| excluded.with(|off| recipients(ms, off))));
    let busy = move || room.busy.get() || room.pending();
    let draft_cards = move |_| {
        let Some(lead) = selected.get_untracked().into_iter().next() else {
            return;
        };
        excluded.set(
            members
                .get_untracked()
                .into_iter()
                .map(|m| m.session_id)
                .filter(|id| id != &lead)
                .collect(),
        );
        suggest.run(
            "Propose cards for our agreed plan. Use one numbered line per card and four fields separated by |. Use exact cluster names, short titles, self-contained instructions and earlier prerequisite numbers separated by commas (- for none). Do not execute the work. Example\n1. Backend | Define API | Specify response fields | -\n2. Frontend | Connect UI | Use the agreed API | 1",
        );
    };
    let combine = move |_| {
        // Draft a follow-up to a single lead. The user still chooses who sends
        // the final answer, and can change the wording before spending a turn.
        let Some(lead) = selected.get_untracked().into_iter().next() else {
            return;
        };
        excluded.set(
            members
                .get_untracked()
                .into_iter()
                .map(|m| m.session_id)
                .filter(|id| id != &lead)
                .collect(),
        );
        suggest.run("Combine the leads’ replies into one project plan. List owners, handoffs and checks. Flag unresolved choices and save agreed decisions to project memory.");
    };
    let can_combine = move || {
        // First, as the rest is gone when the task is deleted.
        !done()
            && !busy()
            && draft.with(String::is_empty)
            && !selected.with(Vec::is_empty)
            && messages.with(|ms| {
                ms.iter()
                    .rev()
                    .take_while(|m| m.session_id.is_some())
                    .filter(|m| m.state == PlanState::Done)
                    .take(2)
                    .count()
                    == 2
            })
    };
    let disabled = move || {
        busy()
            || selected.with(Vec::is_empty)
            || draft.with(|s| s.trim().is_empty() || s.chars().count() > 8000)
            || room.plan.with(Option::is_none)
            || done()
    };
    let send = move || {
        if untrack(disabled) {
            return;
        }
        pinned.set_value(true);
        let action = PlanAction::Send {
            id: room.id.get_value(),
            text: draft.get_untracked(),
            sessions: selected.get_untracked(),
        };
        room.submit(action, move || write(String::new()));
    };
    view! {
        <div class="plan-stream" node_ref=scroll on:scroll=move |_|{
            if let Some(el)=scroll.get_untracked() {
                pinned.set_value(el.scroll_height()-el.scroll_top()-el.client_height()<72);
            }
        }>
            <Show when=move ||room.plan.with(Option::is_some) fallback=||view!{<p class="plan-welcome">"Loading conversation…"</p>}>
                <Show when=move ||started.get() fallback=move||view!{
                    <div class="plan-welcome">
                        <Icon glyph=Glyph::Chats />
                        <h3>{move ||if done() {"Task complete"} else if empty() {"Add your first cluster"}else{"What’s the plan?"}}</h3>
                        <p class="plan-objective">{move||task.with(|t|t.as_ref().map(|t|t.goal.clone()))}</p>
                        {move || if done() {
                            ().into_any()
                        }else if empty() {
                            view!{
                                <p>"A cluster is one Claude or Codex chat with its own part of the work. You can add more anytime."</p>
                                {move ||task.get().map(|t|view!{<NewCluster task=t/>})}
                            }.into_any()
                        }else{
                            view!{
                                <Show when=move ||draft.with(String::is_empty)>
                                    <div class="plan-starters">
                                        <button class="button" on:click=move |_|suggest.run("Propose a plan for this goal. Include milestones, dependencies and how we will verify the result.")>
                                            <Icon glyph=Glyph::Rows/>"Draft a plan"
                                        </button>
                                        <button class="button" on:click=move |_|suggest.run("Divide the work between our clusters. Identify owners, handoffs and any open questions.")>
                                            <Icon glyph=Glyph::Agent/>"Divide the work"
                                        </button>
                                    </div>
                                </Show>
                            }.into_any()
                        }}
                    </div>
                }>
                    <div class="plan-transcript" role="log" aria-label="Planning messages">
                        <For each=move ||messages.get() key=|m|(m.id.clone(),m.state as u8) let:message>
                            <Message room=room message=message />
                        </For>
                        <Show when=can_combine>
                            <button class="button" type="button" on:click=combine>
                                <Icon glyph=Glyph::Rows/>"Combine into one plan"
                            </button>
                        </Show>
                    </div>
                </Show>
            </Show>
        </div>
        <Show when=move ||!done() && !empty() fallback=move||view!{
            <Show when=move ||started.get()>
                <div class="plan-closed">
                    {move ||if done(){
                        view!{<span>"This task is done. Reopen it under Summary to continue."</span>}.into_any()
                    }else{
                        task.get().map(|t|view!{<NewCluster task=t/>}).into_any()
                    }}
                </div>
            </Show>
        }>
            <div class="plan-compose">
                <div class="plan-input">
                    <div class="plan-audience" role="group" aria-label="Choose who replies">
                        <span>"To"</span>
                        {move || members.get().into_iter().map(|m|{
                            let id=StoredValue::new(m.session_id);
                            let label=format!("{} · {}",agent_name(m.agent),m.options.model.as_deref().map(model_label).unwrap_or_else(||"Default".into()));
                            let included=move ||excluded.with(|off|!off.contains(&id.get_value()));
                            view!{
                                <button type="button" title=label aria-pressed=move ||included().to_string()
                                    on:click=move |_|excluded.update(|set|{
                                        if !set.remove(&id.get_value()) {set.insert(id.get_value());}
                                    })>
                                    <AgentMark agent=m.agent/><span>{m.name}</span>
                                    <Show when=included><Icon glyph=Glyph::Check/></Show>
                                </button>
                            }
                        }).collect_view()}
                    </div>
                    <textarea rows="2" node_ref=field aria-label="Message the clusters"
                        placeholder="Ask your clusters to plan together…" maxlength="8000" prop:value=move ||draft.get()
                        readonly=room.busy
                        on:input=move |e|write(event_target_value(&e))
                        on:keydown=move |ev|{
                            if ev.key()=="Enter" && !ev.shift_key() && !ev.is_composing() && !dom::media("(pointer: coarse)") {
                                ev.prevent_default();
                                send();
                            }
                        }></textarea>
                    <div class="plan-send">
                        <button type="button" class="button draft-cards" disabled=move ||busy() || selected.with(Vec::is_empty) || !draft.with(String::is_empty) title="Ask the first cluster to turn the plan into cards for the board" on:click=draft_cards><Icon glyph=Glyph::Columns/>"Make cards"</button>
                        <span>{move || if room.pending(){
                            "Waiting for replies…".to_owned()
                        }else{match selected.with(Vec::len){
                            0 => "Choose who replies".to_owned(),
                            1 => "Plans only".to_owned(),
                            n => format!("{n} replies · Plans only"),
                        }}}</span>
                        <button type="button" class="button is-primary" aria-label="Send" disabled=disabled on:click=move |_|send()>
                            <Icon glyph=Glyph::Send/>
                        </button>
                    </div>
                </div>
            </div>
        </Show>
    }
}

#[component]
pub(super) fn Message(room: Room, message: PlanMessage) -> impl IntoView {
    let user = message.session_id.is_none();
    let source = StoredValue::new(message.session_id);
    let lead = Memo::new(move |_| {
        room.task.with(|t| {
            t.as_ref()?
                .members
                .iter()
                .find(|m| Some(&m.session_id) == source.get_value().as_ref())
                .cloned()
        })
    });
    // Asked once more while the page of a deleted task goes away.
    let has_lead = move || lead.try_with(Option::is_some).unwrap_or_default();
    let open = move |_| {
        if let (Some(member), Some(task)) = (lead.get_untracked(), room.task.get_untracked()) {
            room.cockpit.navigate(
                member.folder.unwrap_or(task.folder),
                Some(member.session_id),
                false,
            );
        }
    };
    let waiting = move || {
        room.cockpit.brain.agents.with(|r| {
            r.value
                .iter()
                .flatten()
                .any(|a| Some(&a.session_id) == source.get_value().as_ref() && a.waiting)
        })
    };
    let at = message.at_ms as u64;
    let text = StoredValue::new(message.text);
    let message_id = message.id.clone();
    let name = message.author;
    let failed = message.state == PlanState::Failed;
    // The board of a finished task takes no cards.
    let is_over = room
        .task
        .with_untracked(|t| t.as_ref().is_none_or(|t| t.done));
    let save = move |_| {
        room.scope.set("project".into());
        room.note_id.set(None);
        room.kind.set(protocol::PlanNoteKind::Decision);
        room.note.set(text.get_value());
        room.source.set(Some(message.id.clone()));
        room.editing.set(true);
        room.show_memory(true);
    };
    view! {
        <article class="plan-message" class:from-user=user class:failed=failed>
            <div class="plan-by">
                {if user {
                    view!{<b>"You"</b><span>{format!("to {}",message.recipients.join(", "))}</span>}.into_any()
                } else {
                    view!{<button type="button" title="Open this chat" disabled=move ||lead.with(Option::is_none) on:click=open>
                        {move ||lead.get().map(|m|view!{ <AgentMark agent=m.agent/> })}
                        <b>{name}</b>
                        <Show when=has_lead><Icon glyph=Glyph::Chevron/></Show>
                    </button>}.into_any()
                }}
                <time title=dom::local_minute(at)>{dom::local_clock(at)}</time>
            </div>
            {match message.state{
                PlanState::Pending=>view!{
                    <button type="button" class="plan-wait" on:click=open>
                        <i></i>{move||if waiting(){"Waiting for your answer"}else if room.task.with(|t|t.as_ref().is_some_and(|t|t.done)){"Writing its summary…"}else{"Planning…"}}
                        <span>"Open chat"</span>
                    </button>
                }.into_any(),
                _ if user || failed=>view!{ <p>{text.get_value()}</p> }.into_any(),
                _=>view!{ <div class="markdown" inner_html=markdown::to_html(&text.get_value())></div> }.into_any(),
            }}
            {(!user && message.state==PlanState::Done && !is_over).then(||view!{
                <button class="plan-keep" type="button" disabled=room.busy on:click=move |_|super::board::import_message(room,message_id.clone())>
                    <Icon glyph=Glyph::Rows/>"Add to board"
                </button>
            })}
            {(!user && message.state==PlanState::Done).then(||view!{
                <button class="plan-keep" type="button" on:click=save disabled=move || room.editing.get() || room.busy.get()>
                    <Icon glyph=Glyph::Pin/>"Save to project memory"
                </button>
            })}
        </article>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selection_uses_session_ids_and_ignores_removed_leads() {
        let lead = |id: &str| BrainMember {
            name: "Design".into(),
            agent: protocol::Agent::Codex,
            session_id: id.into(),
            folder: None,
            helper: None,
            max_subagents: None,
            max_depth: None,
            roles: vec![],
            options: Default::default(),
        };
        let members = [lead("one"), lead("two")];
        let mut off = HashSet::from(["gone".into()]);
        assert_eq!(recipients(&members, &off), ["one", "two"]);
        off.insert("one".into());
        assert_eq!(recipients(&members, &off), ["two"]);
        assert!(recipients(&members[..1], &off).is_empty());
    }
}
