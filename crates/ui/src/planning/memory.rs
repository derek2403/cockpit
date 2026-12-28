use super::*;
use protocol::{PlanNote, PlanNoteKind};
use serde::Deserialize;

#[derive(Clone, Deserialize)]
struct ClaudeNoteCandidate {
    name: String,
    text: String,
    truncated: bool,
}

fn kind_name(kind: PlanNoteKind) -> &'static str {
    match kind {
        PlanNoteKind::Decision => "Decision",
        PlanNoteKind::Contract => "Contract",
        PlanNoteKind::Problem => "Problem",
        PlanNoteKind::Preference => "Preference",
        PlanNoteKind::Unfinished => "Unfinished",
    }
}

fn change_scope(room: Room, scope: &str) {
    if room.scope.get_untracked() != scope {
        room.scope.set(scope.to_owned());
        room.editing.set(false);
        room.note.set(String::new());
        room.note_id.set(None);
        room.source.set(None);
        room.kind.set(PlanNoteKind::Decision);
    }
}

#[component]
pub(super) fn Memory(room: Room) -> impl IntoView {
    let notes = Memo::new(move |_| {
        room.plan.with(|p| {
            p.as_ref()
                .map(|p| match room.scope.get().as_str() {
                    "task" => p.task_memory.clone(),
                    "rules" => p.rules.clone(),
                    _ => p.memory.clone(),
                })
                .unwrap_or_default()
        })
    });
    let deleted = Memo::new(move |_| {
        room.plan.with(|p| {
            p.as_ref()
                .map(|p| match room.scope.get().as_str() {
                    "task" => p.deleted_task_memory.clone(),
                    "rules" => p.deleted_rules.clone(),
                    _ => p.deleted_memory.clone(),
                })
                .unwrap_or_default()
        })
    });
    let editing = room.editing;
    let field = NodeRef::<html::Textarea>::new();
    let cancel = move || {
        editing.set(false);
        room.note.set(String::new());
        room.source.set(None);
        room.note_id.set(None);
    };
    let length = move || room.note.with(|t| t.trim().chars().count());
    let disabled = move || room.busy.get() || !(1..=1500).contains(&length());
    let save = move |_| {
        let id = room.id.get_value();
        let text = room.note.get_untracked();
        let scope = room.scope.get_untracked();
        let kind = room.kind.get_untracked();
        let action = if scope == "rules" && room.note_id.get_untracked().is_none() {
            PlanAction::Rule { id, text, kind }
        } else if let Some(note_id) = room.note_id.get_untracked() {
            PlanAction::Edit {
                id,
                scope,
                note_id,
                text,
                kind,
            }
        } else if let Some(message_id) = room.source.get_untracked() {
            PlanAction::Remember {
                id,
                text,
                message_id: Some(message_id),
            }
        } else {
            PlanAction::Add {
                id,
                scope,
                text,
                kind,
                source: String::new(),
            }
        };
        room.submit(action, cancel);
    };
    let scroll = NodeRef::<html::Div>::new();
    let imported = RwSignal::<Option<Vec<ClaudeNoteCandidate>>>::new(None);
    let importing = RwSignal::new(false);
    let load_claude_notes = move |_| {
        if imported.get_untracked().is_some() {
            imported.set(None);
            return;
        }
        if importing.get_untracked() {
            return;
        }
        importing.set(true);
        let settings = room.cockpit.settings.get_value();
        let path = format!(
            "/api/brain/claude-notes?id={}",
            encode(&room.id.get_value())
        );
        spawn_local(async move {
            let result = api::exchange::<Vec<ClaudeNoteCandidate>>(
                &settings,
                "GET",
                &path,
                None,
                api::REQUEST_TIMEOUT_MS,
            )
            .await;
            if importing.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(rows) => imported.set(Some(rows)),
                Err(error) => {
                    room.error.set(Some(error.message()));
                    room.cockpit.check(&error);
                }
            }
        });
    };
    Effect::new(move || {
        if editing.get()
            && let Some(el) = field.get()
        {
            if let Some(scroll) = scroll.get_untracked() {
                scroll.set_scroll_top(0);
            }
            let _ = el.focus();
        }
    });
    let toggle_push = move |_| {
        let blocked = room
            .plan
            .with(|p| p.as_ref().is_some_and(|p| !p.push_blocked));
        room.submit(
            PlanAction::PushBlocked {
                id: room.id.get_value(),
                blocked,
            },
            || {},
        );
    };
    view! {
        <aside class="plan-notes" aria-label="Memory and rules">
            <div class="plan-bar">
                <h2><Icon glyph=Glyph::Pin/>"Memory and rules"</h2>
                <button class="icon-button plan-return" aria-label="Close memory" title="Close memory" on:click=move |_|room.show_memory(false)><Icon glyph=Glyph::Close/></button>
            </div>
            <div class="plan-list" node_ref=scroll>
                <div class="plan-memory-tabs" role="group" aria-label="Memory scope">
                    <button class:active=move||room.scope.get()=="project" on:click=move |_|change_scope(room,"project")>"Project"</button>
                    <button class:active=move||room.scope.get()=="task" on:click=move |_|change_scope(room,"task")>"Task"</button>
                    <button class:active=move||room.scope.get()=="rules" on:click=move |_|change_scope(room,"rules")>"Rules"</button>
                </div>
                <p>{move||match room.scope.get().as_str(){
                    "rules"=>"Only you can set rules. They apply across all projects.",
                    "task"=>"Reference notes for agents in this task only.",
                    _=>"Reference notes shared across tasks in this project.",
                }}</p>
                <Show when=move||room.scope.get()=="rules">
                    <label class="plan-push-switch"><input type="checkbox" prop:checked=move||room.plan.with(|p|p.as_ref().is_some_and(|p|p.push_blocked)) disabled=room.busy on:change=toggle_push />
                        <span>"Ask before pushing in Cockpit"</span>
                    </label>
                    <p class="plan-enforced">"Cockpit checks its Push button. Terminal commands and other rules rely on agents following your instructions."</p>
                </Show>
                <Show when=move||editing.get() fallback=move||view!{
                    <button class="button" on:click=move |_|{cancel();room.kind.set(PlanNoteKind::Decision);room.editing.set(true)}><Icon glyph=Glyph::Plus/>{move||if room.scope.get()=="rules" {"Add rule"} else {"Add note"}}</button>
                }>
                    <div class="plan-editor">
                        <div class="plan-kind" hidden=move||room.scope.get()=="rules"||room.source.get().is_some() role="group" aria-label="Note kind">
                            {[PlanNoteKind::Decision,PlanNoteKind::Contract,PlanNoteKind::Problem,PlanNoteKind::Preference,PlanNoteKind::Unfinished].into_iter().map(move |kind| view!{
                                <button class:active=move||room.kind.get()==kind on:click=move |_|room.kind.set(kind)>{kind_name(kind)}</button>
                            }).collect_view()}
                        </div>
                        <textarea aria-label="Memory entry" placeholder="What should agents know?" rows="5" node_ref=field bind:value=room.note readonly=room.busy></textarea>
                        <span class:over=move||{ length() > 1500 }>{move || (length() > 1200).then(|| format!("{} / 1500", length()))}</span>
                        <button class="button is-quiet" disabled=room.busy on:click=move |_|cancel()>"Cancel"</button>
                        <button class="button is-primary" disabled=disabled on:click=save>{move ||match room.scope.get().as_str(){"project"=>"Save to project","task"=>"Save to task",_=>"Save rule"}}</button>
                    </div>
                </Show>
                <Show when=move||room.scope.get()=="project" && !editing.get()>
                    <button class="plan-review-import" disabled=importing on:click=load_claude_notes>{move||if importing.get() {"Loading…"} else if imported.with(Option::is_some) {"Close Claude’s notes"} else {"Add from Claude’s own notes"}}</button>
                    {move||imported.get().map(|rows|view!{
                        <div class="plan-import-list">
                            <p>{if rows.is_empty(){"No Claude notes to review."}else{"Check each note for sensitive information before sharing it."}}</p>
                            {rows.into_iter().map(|candidate|{
                                let name=candidate.name.clone();let preview=candidate.text.clone();
                                let approve=move |_|{
                                    let key=name.clone();
                                    room.submit(PlanAction::Add{id:room.id.get_value(),scope:"project".into(),text:candidate.text.clone(),source:format!("Claude Code · {name}"),kind:PlanNoteKind::Decision},
                                      move||imported.update(|rows|if let Some(rows)=rows{rows.retain(|r|r.name!=key)}));
                                };
                                view!{
                                    <article class="plan-import-note">
                                        <b>{candidate.name}</b>
                                        <p>{preview}</p>
                                        {candidate.truncated.then_some("Only the first 1500 characters will be shared.")}
                                        <button class="button" disabled=room.busy on:click=approve>"Add to project memory"</button>
                                    </article>
                                }
                            }).collect_view()}
                        </div>
                    })}
                </Show>
                <Show when=move||room.plan.with(Option::is_some) && notes.with(Vec::is_empty) && !editing.get()>
                    <p class="plan-none">{move||if room.scope.get()=="rules" {"No rules yet."} else {"No notes yet. Agents add what they decide, and “Save to project memory” under a reply keeps it here."}}</p>
                </Show>
                <For each=move||notes.get().into_iter().rev() key=|n|(n.id.clone(),n.at_ms,n.unread,n.history.len()) let:note>
                    <Note room=room note=note/>
                </For>
                {move||(!deleted.with(Vec::is_empty)).then(||view!{
                    <details class="plan-deleted">
                        <summary>{format!("Deleted ({})",deleted.with(Vec::len))}</summary>
                        {deleted.get().into_iter().rev().map(|note|view!{
                            <article class="plan-note"><p>{note.text}</p>
                                <button class="button" disabled=room.busy on:click=move |_|room.submit(PlanAction::Forget{
                                    id:room.id.get_value(),scope:room.scope.get_untracked(),note_id:note.id.clone(),deleted:false,
                                },||{})>"Restore"</button>
                            </article>
                        }).collect_view()}
                    </details>
                })}
            </div>
        </aside>
    }
}

#[component]
fn Note(room: Room, note: PlanNote) -> impl IntoView {
    let confirm = RwSignal::new(false);
    let key = StoredValue::new(note.id);
    let text = StoredValue::new(note.text);
    let remove = move |_| {
        room.submit(
            PlanAction::Forget {
                id: room.id.get_value(),
                scope: room.scope.get_untracked(),
                note_id: key.get_value(),
                deleted: true,
            },
            || {},
        )
    };
    let edit = move |_| {
        room.source.set(None);
        room.note.set(text.get_value());
        room.note_id.set(Some(key.get_value()));
        room.kind.set(note.kind);
        room.editing.set(true);
    };
    let seen = move |_| {
        room.submit(
            PlanAction::Seen {
                id: room.id.get_value(),
                note_id: key.get_value(),
            },
            || {},
        )
    };
    let history = (!note.history.is_empty()).then(||view!{
        <details class="plan-versions">
            <summary>"Version history"</summary>
            {note.history.into_iter().enumerate().rev().map(|(revision, old)| {
                let revert = move |_| room.submit(PlanAction::Revert { id: room.id.get_value(), scope:room.scope.get_untracked(), note_id:key.get_value(), revision }, || {});
                view! {
                    <p>{old.text}</p>
                    <small>{format!("{} · {}",old.author,dom::local_minute(old.at_ms as u64))}</small>
                    <button class="plan-revision" disabled=room.busy on:click=revert>"Restore this version"</button>
                }
            }).collect_view()}
        </details>
    });
    let source = if note.source.is_empty() || note.source == note.task {
        note.task
    } else {
        format!("{} · {}", note.task, note.source)
    };
    let disabled = move || room.busy.get() || room.editing.get();
    view! {
        <article class="plan-note" class:unread=note.unread>
            <header>
                <small>{if room.scope.get_untracked()=="rules"{"Global rule"}else{kind_name(note.kind)}}</small>
                {note.unread.then(||view!{<button class="plan-seen" title="Mark seen" disabled=room.busy on:click=seen>"New · Mark seen"</button>})}
            </header>
            <p>{text.get_value()}</p>
            <div><span title=note.author_session><b>{note.author}</b>" · "{dom::local_minute(note.at_ms as u64)}<br/>{source}</span>
                <button class="icon-button" aria-label="Edit memory entry" disabled=disabled on:click=edit><Icon glyph=Glyph::Pencil/></button>
                <button class="icon-button" aria-label="Delete memory entry" disabled=disabled on:click=move |_|confirm.set(true)><Icon glyph=Glyph::Trash/></button>
            </div>
            {history}
            <div class="plan-confirm" hidden=move||!confirm.get()>
                <span>"Move to deleted?"</span>
                <button class="button" disabled=room.busy on:click=move |_|confirm.set(false)>"Cancel"</button>
                <button class="button" disabled=room.busy on:click=remove>"Delete"</button>
            </div>
        </article>
    }
}
