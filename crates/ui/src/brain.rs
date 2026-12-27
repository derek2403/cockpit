//! A room belongs to the folder on screen. Its members are ordinary chats, so
//! drafts, settings, questions and sending all stay with their existing owners.
use leptos::{ev, html, prelude::*};
use protocol::{Agent, BrainAction, BrainMember, BrainTask, RunOptions, SessionSummary};
use wasm_bindgen_futures::spawn_local;

use crate::{
    agent::agent_name,
    api,
    brain_tree::AgentTree,
    changes::folder_on_screen,
    dom::storage,
    format::plural,
    icons::{Glyph, Icon},
    left::{self, Page},
    panel::{Setup, use_side},
    state::{Cockpit, use_cockpit},
};

fn storage_key(folder: &str) -> String {
    format!("cockpit.brain.{folder}")
}

fn select(cockpit: Cockpit, task: &BrainTask) {
    storage::set(&storage_key(&task.folder), &task.id);
    cockpit.brain.selected.set(Some(task.id.clone()));
}

fn preferred<'a>(
    list: &'a [BrainTask],
    selected: Option<&str>,
    remembered: Option<&str>,
) -> Option<&'a BrainTask> {
    [selected, remembered]
        .into_iter()
        .flatten()
        .find_map(|id| list.iter().find(|task| task.id == id))
        .or_else(|| list.iter().find(|task| !task.done))
        .or_else(|| list.first())
}

fn tasks(cockpit: Cockpit, folder: &str) -> Vec<BrainTask> {
    cockpit.brain.tasks.with(|remote| {
        remote
            .value
            .iter()
            .flatten()
            .filter(|task| task.folder == folder)
            .cloned()
            .collect()
    })
}

fn trusted(cockpit: Cockpit, folder: &str) -> bool {
    cockpit.folders.with(|remote| {
        remote
            .value
            .iter()
            .flatten()
            .any(|f| f.name == folder && f.trusted)
    })
}

#[component]
pub fn BrainPage() -> impl IntoView {
    let cockpit = use_cockpit();
    let folder = Memo::new(move |_| folder_on_screen(cockpit));
    let error = move || cockpit.brain.tasks.with(|remote| remote.error.clone());
    view! {
        <section class="brain-page" aria-label="Brain">
            {move || error().map(|message| view!{
                <div class="error-box left-error" role="alert">{message}
                    <button class="button" on:click=move |_| cockpit.refresh_brain()>"Retry"</button>
                </div>
            })}
            {move || match folder.get() {
                Some(folder) => view! { <Room folder=folder /> }.into_any(),
                None => view! { <p class="left-note">"Open a folder under Chats to see its tasks here."</p> }.into_any(),
            }}
        </section>
    }
}

#[component]
fn Room(folder: String) -> impl IntoView {
    let cockpit = use_cockpit();
    let folder = StoredValue::new(folder);
    let list = Memo::new(move |_| tasks(cockpit, &folder.get_value()));
    let active = Memo::new(move |_| {
        let selected = cockpit.brain.selected.get();
        let key = storage_key(&folder.get_value());
        list.with(|tasks| {
            preferred(tasks, selected.as_deref(), storage::get(&key).as_deref()).cloned()
        })
    });
    let editing = RwSignal::new(None::<Edit>);
    let new_task = move |_| editing.set(Some(Edit::Create(folder.get_value())));
    let remove = Callback::new(move |member| {
        if let Some(task) = active.get_untracked() {
            editing.set(Some(Edit::Remove(task, member)));
        }
    });
    let listing = RwSignal::new(false);
    let ready = move || cockpit.brain.tasks.with(|r| r.value.is_some());
    let choose = move |task: &BrainTask| {
        select(cockpit, task);
        listing.set(false);
    };
    let open = move |edit: fn(BrainTask) -> Edit| editing.set(active.get_untracked().map(edit));
    let can_add = move || trusted(cockpit, &folder.get_value());
    view! {
        <div class="left-head">
            <h2>{move || if listing.get() { "All tasks".into() } else { active.with(|t| t.as_ref().map_or_else(|| "Brain".into(), |t| t.title.clone())) }}</h2>
            <button class="icon-button" title="New task" aria-label="New task" disabled=move || !ready() on:click=new_task>
                <Icon glyph=Glyph::Plus />
            </button>
        </div>
        {move || {
            if listing.get() {
                return view! {
                    <p class="brain-folder">{folder.get_value()}</p>
                    {list.get().into_iter().map(move |task| {
                        let selected = active.with_untracked(|current| current.as_ref().is_some_and(|t| t.id == task.id));
                        let title = task.title.clone();
                        let state = if task.done { "Done" } else { "Open" };
                        let count = plural(task.members.len() as u32, "agent");
                        view! {
                            <button class="brain-link brain-item" aria-pressed=selected.to_string() on:click=move |_| choose(&task)>
                                <b>{title}</b><small>{state}" · "{count}</small>
                            </button>
                        }
                    }).collect_view()}
                }.into_any()
            }
            let Some(task) = active.get() else {
                return view!{
                    <Show when=ready fallback=||view!{<p class="left-note">"Loading tasks…"</p>}>
                        <div class="brain-empty">
                            <b>"No tasks in "{folder.get_value()}</b>
                            <p>"Create a task to work with several agents and follow their progress."</p>
                            <button type="button" class="button is-primary" on:click=new_task>"Create task"</button>
                        </div>
                    </Show>
                }.into_any();
            };
            let done = task.done;
            let editor = task.members.first().map(|m|m.name.clone());
            view!{
                <details class="brain-goal">
                    <summary>"Task details"{if done {" · Done"} else {""}}</summary>
                    <b>{task.title.clone()}</b><p>{task.goal.clone()}</p>
                    <button class="button" on:click=move |_| open(Edit::SetDone)>
                        {if done {"Reopen task"}else{"Mark done"}}
                    </button>
                </details>
                <AgentTree task=task remove=remove />
                {(!done).then(move || view!{
                    <button class="brain-link" disabled=move || !can_add() on:click=move |_| open(Edit::Invite)>
                        <Icon glyph=Glyph::Plus />"Bring in an agent"
                    </button>
                    <button class="brain-link" disabled=move || !can_add() on:click=move |_| open(Edit::Attach)>
                        <Icon glyph=Glyph::Chats />"Add to a task"
                    </button>
                    <Show when=move || !can_add()>
                        <p class="left-note">"Confirm in the chat that you trust this project before adding agents."</p>
                    </Show>
                })}
                <p class="left-note brain-policy">{editor.map_or_else(
                    || "Only the first agent can edit files. Others run in plan mode.".to_string(),
                    |name| format!("Only {name} can edit files. Others run in plan mode.")
                )}</p>
                <button class="brain-link brain-all" on:click=move |_| listing.set(true)>
                    <Icon glyph=Glyph::Rows />"All tasks"<span class="spacer"></span>{move ||list.with(Vec::len)}
                </button>
            }.into_any()
        }}
        {move || editing.get().map(|edit| {
            listing.set(false);
            view! { <TaskDialog edit=edit editing=editing /> }
        })}
    }
}

/// A second way in from This chat, with the current session already selected.
#[component]
pub fn AddToTask() -> impl IntoView {
    let cockpit = use_cockpit();
    let side = use_side();
    let editing = RwSignal::new(None::<Edit>);
    let current = Memo::new(move |_| {
        let session = cockpit.route.with(|r| r.session.clone())?;
        cockpit.sessions.with(|r| {
            r.value
                .as_ref()?
                .iter()
                .find(|s| s.session_id == session)
                .cloned()
        })
    });
    let target = Memo::new(move |_| {
        let folder = folder_on_screen(cockpit)?;
        let session = current.get()?.session_id;
        tasks(cockpit, &folder)
            .into_iter()
            .find(|t| t.members.iter().any(|m| m.session_id == session))
    });
    let click = move |_| {
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        if let Some(task) = target.get_untracked() {
            select(cockpit, &task);
        } else if let Some(task) = untrack(|| tasks(cockpit, &folder))
            .into_iter()
            .find(|t| !t.done)
        {
            editing.set(Some(Edit::Attach(task)));
            return;
        }
        side.close();
        left::show(cockpit, Page::Brain);
    };
    view! {
        <Show when=move || current.with(Option::is_some)>
            <button type="button" class="button find-message" on:click=click>
                <Icon glyph=Glyph::Brain /> {move || if target.with(Option::is_some) {"Open task"} else {"Add to a task"}}
            </button>
        </Show>
        {move ||editing.get().map(|edit| view!{<TaskDialog edit=edit editing=editing />})}
    }
}

#[derive(Clone)]
enum Edit {
    Create(String),
    Invite(BrainTask),
    Attach(BrainTask),
    Remove(BrainTask, BrainMember),
    SetDone(BrainTask),
}

fn available(chat: &SessionSummary, tasks: &[BrainTask]) -> bool {
    !chat.running
        && !chat.open_elsewhere
        && !tasks
            .iter()
            .flat_map(|task| &task.members)
            .any(|member| member.session_id == chat.session_id)
}

#[component]
fn TaskDialog(edit: Edit, editing: RwSignal<Option<Edit>>) -> impl IntoView {
    let cockpit = use_cockpit();
    let side = use_side();
    let (title, confirm, task) = match &edit {
        Edit::Create(_) => ("New task", "Create task", None),
        Edit::Invite(task) => ("Bring in an agent", "Start chat", Some(task)),
        Edit::Attach(task) => ("Add to a task", "Add chat", Some(task)),
        Edit::Remove(task, _) => ("Remove agent", "Remove", Some(task)),
        Edit::SetDone(task) if task.done => ("Reopen task", "Reopen", Some(task)),
        Edit::SetDone(task) => ("Mark task done", "Mark done", Some(task)),
    };
    let before = cockpit.route.get_untracked();
    let task_id = RwSignal::new(task.map(|t| t.id.clone()).unwrap_or_default());
    let session = RwSignal::new(before.session.clone().unwrap_or_default());
    let folder = StoredValue::new(before.folder.clone().unwrap_or_default());
    let list = Memo::new(move |_| tasks(cockpit, &folder.get_value()));
    let chats = Memo::new(move |_| {
        cockpit.sessions.with(|r| {
            list.with(|tasks| {
                r.value
                    .iter()
                    .flatten()
                    .filter(|chat| available(chat, tasks))
                    .cloned()
                    .collect::<Vec<_>>()
            })
        })
    });
    let name = RwSignal::new(String::new());
    let text = RwSignal::new(String::new());
    let agent = RwSignal::new(cockpit.last_agent());
    let options = RwSignal::new(RunOptions::default());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(String::new());
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        if let Some(d) = dialog.get() {
            let _ = d.show_modal();
        }
    });
    let edited = StoredValue::new(edit.clone());
    let valid = move || {
        let named = || name.with(|value| !value.trim().is_empty());
        edited.with_value(|edit| match edit {
            Edit::Create(_) | Edit::Invite(_) => {
                named() && text.with(|value| !value.trim().is_empty())
            }
            Edit::Attach(_) => {
                named()
                    && chats.with(|chats| {
                        let id = session.get();
                        chats.iter().any(|chat| chat.session_id == id)
                    })
                    && list.with(|tasks| tasks.iter().any(|t| !t.done && t.id == task_id.get()))
            }
            Edit::SetDone(_) | Edit::Remove(..) => true,
        })
    };
    let action = move || {
        let name = name.get().trim().to_owned();
        let text = text.get();
        let id = task_id.get();
        match edited.get_value() {
            Edit::Create(folder) => BrainAction::Create {
                folder,
                title: name,
                goal: text,
            },
            Edit::SetDone(task) => BrainAction::SetDone {
                id,
                done: !task.done,
            },
            Edit::Remove(_, member) => BrainAction::Remove {
                id,
                session_id: member.session_id,
            },
            Edit::Attach(_) => BrainAction::Attach {
                id,
                name,
                session_id: session.get(),
            },
            Edit::Invite(_) => BrainAction::Invite {
                id,
                name,
                agent: agent.get(),
                options: options.get(),
                message: text,
            },
        }
    };
    let before = StoredValue::new(before);
    let submit = move |e: ev::SubmitEvent| {
        e.prevent_default();
        if busy.get_untracked() || !untrack(valid) {
            return;
        }
        let wanted = untrack(action);
        let settings = cockpit.settings.get_value();
        busy.set(true);
        error.set(String::new());
        spawn_local(async move {
            let result = api::exchange::<BrainTask>(
                &settings,
                "POST",
                "/api/brain",
                serde_json::to_string(&wanted).ok(),
                60_000,
            )
            .await;
            if busy.is_disposed() {
                return;
            }
            busy.set(false);
            match result {
                Ok(saved) => {
                    if cockpit.route.get_untracked() == before.get_value() {
                        select(cockpit, &saved);
                        cockpit.brain.saved(saved.clone());
                        if matches!(
                            wanted,
                            BrainAction::Invite { .. } | BrainAction::Attach { .. }
                        ) && let Some(last) = saved.members.last()
                        {
                            side.close();
                            left::show(cockpit, Page::Brain);
                            cockpit.sidebar_open.set(false);
                            cockpit.navigate(saved.folder, Some(last.session_id.clone()), false);
                        }
                    }
                    editing.try_set(None);
                }
                Err(failure) => {
                    cockpit.check(&failure);
                    error.try_set(failure.message());
                    cockpit.refresh_brain();
                }
            }
        });
    };
    let cancel = move |_| editing.set(None);
    view! {
        <dialog class="dialog brain-dialog" aria-label=title node_ref=dialog on:close=cancel
            on:cancel=move |e: ev::Event| if busy.get_untracked(){e.prevent_default()}>
            <div class="dialog-head">
                <h2>{title}</h2>
                <button class="icon-button" aria-label="Close" on:click=move |_|editing.set(None) disabled=busy>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <form on:submit=submit>
                <p class="brain-folder">{folder.get_value()}
                    {task.filter(|_| !matches!(edit, Edit::Attach(_))).map(|t|format!(" / {}",t.title))}
                </p>
                {matches!(edit,Edit::Attach(_)).then(||view!{
                    <label>"Task"<select on:change=move |ev|task_id.set(event_target_value(&ev))>
                        {move||list.get().into_iter().filter(|t|!t.done).map(|t|view!{
                            <option value=t.id.clone() selected=t.id==task_id.get_untracked()>{t.title}</option>
                        }).collect_view()}
                    </select></label>
                    <label>"Existing chat"<select on:change=move |ev|session.set(event_target_value(&ev))>
                        <option value="">"Choose a chat"</option>
                        {move||chats.get().into_iter().map(|chat|view!{
                            <option value=chat.session_id.clone() selected=chat.session_id==session.get_untracked()>
                                {agent_name(chat.agent)}" · "{chat.title}
                            </option>
                        }).collect_view()}
                    </select></label>
                    <p class="muted">"Choose an idle chat that is not already in a task."</p>
                })}
                {matches!(edit, Edit::Create(_)).then(||view!{
                    <label>"Title"<input required maxlength="120" bind:value=name /></label>
                    <label>"Goal"<textarea required rows="4" maxlength="8000" bind:value=text></textarea></label>
                })}
                {matches!(edit,Edit::Invite(_) | Edit::Attach(_)).then(||view!{
                    <label>"Name"<input required maxlength="120" bind:value=name /></label>
                    <p class="muted">{move||list.with(|tasks| {
                        tasks.iter().find(|task|task.id == task_id.get()).map(|task| if task.members.is_empty(){
                            "The first agent can edit files. Others run in plan mode."
                        }else{"This agent will run in plan mode. Only the first agent can edit files."})
                    })}</p>
                })}
                {matches!(edit, Edit::Invite(_)).then(||view!{
                    <AgentOptions agent=agent options=options />
                    <label>"First message"<textarea rows="4" required bind:value=text></textarea></label>
                    <p class="muted">"Only this message is sent. Include the parts of the goal this agent needs."</p>
                })}
                {match edit {
                    Edit::SetDone(task) => Some(if task.done {"Agents can join again.".into()}else{"Active chats will keep running. You can reopen this task later.".into()}),
                    Edit::Remove(task,member) => {
                        let next = task.members.first().filter(|m|m.session_id==member.session_id)
                            .and(task.members.get(1)).map(|m|format!(" {} can then edit files.",m.name)).unwrap_or_default();
                        Some(format!("Remove {} from this task? The chat stays in the project. Stop the chat first if it is running.{next}",member.name))
                    }
                    _ => None
                }}
                <Show when=move||!error.with(String::is_empty)><div role="alert" class="error-box">{error}</div></Show>
                <div class="brain-buttons">
                    <button type="button" class="button" on:click=move |_|editing.set(None) disabled=busy>"Cancel"</button>
                    <button type="submit" class="button is-primary" disabled=move ||busy.get()||!valid()>
                        {move||if busy.get(){"Saving…"}else{confirm}}
                    </button>
                </div>
            </form>
        </dialog>
    }
}

#[component]
fn AgentOptions(agent: RwSignal<Agent>, options: RwSignal<RunOptions>) -> impl IntoView {
    let cockpit = use_cockpit();
    let codex = Signal::derive(move || agent.get() == Agent::Codex);
    let setup = Setup::for_choice(cockpit, codex, options);
    let change = move |ev| {
        options.set(RunOptions::default());
        agent.set(if event_target_value(&ev) == "codex" {
            Agent::Codex
        } else {
            Agent::Claude
        });
    };
    let field = move |label: &'static str,
                      offers: Memo<Vec<(Option<String>, String)>>,
                      model: bool| {
        let choose = move |ev| {
            let value = Some(event_target_value(&ev)).filter(|v| !v.is_empty());
            options.update(move |o| {
                if model {
                    o.model = value;
                    o.effort = None;
                } else {
                    o.effort = value;
                }
            });
        };
        view! {
            <Show when=move||offers.with(|o|!o.is_empty())>
                <label>{label}<select on:change=choose>
                    {move || offers.get().into_iter().map(move |(value,label)|view!{
                        <option value=value.clone().unwrap_or_default() selected=move ||options.with(|o|if model{o.model==value}else{o.effort==value})>{label}</option>
                    }).collect_view()}
                </select></label>
            </Show>
        }
    };
    view! {
        <Show when=move ||cockpit.has_codex()>
            <label>"Agent"<select on:change=change>
                <option value="claude" selected=move|| !codex.get()>"Claude"</option>
                <option value="codex" selected=codex>"Codex"</option>
            </select></label>
        </Show>
        <div class="brain-options">{field("Model",setup.models,true)}{field("Effort",setup.efforts,false)}</div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(id: &str, done: bool) -> BrainTask {
        BrainTask {
            id: id.into(),
            folder: "app".into(),
            title: id.into(),
            goal: "Check the diff".into(),
            done,
            members: Vec::new(),
        }
    }

    #[test]
    fn selection_follows_the_project_then_prefers_an_open_task() {
        let list = [room("one", true), room("two", false), room("three", false)];
        assert_eq!(preferred(&list, Some("three"), Some("one")), Some(&list[2]));
        assert_eq!(
            preferred(&list, Some("other-folder"), Some("one")),
            Some(&list[0])
        );
        assert_eq!(preferred(&list, None, Some("old")), Some(&list[1]));
        assert_eq!(preferred(&list[..1], None, None), Some(&list[0]));
        assert_eq!(preferred(&[], None, None), None);
    }

    #[test]
    fn attach_lists_idle_chats_outside_other_tasks() {
        let mut task = room("checkout", true);
        task.members.push(BrainMember {
            session_id: "member".into(),
            name: "Developer".into(),
            agent: Agent::Codex,
            options: RunOptions::default(),
            roles: vec![],
        });
        let tasks = [task];
        for agent in [Agent::Claude, Agent::Codex] {
            let mut chat = SessionSummary {
                session_id: "other".into(),
                agent,
                pinned: false,
                title: "Code review".into(),
                updated_at_ms: 0,
                message_count: 1,
                running: false,
                waiting: false,
                open_elsewhere: false,
                flag: None,
            };
            assert!(available(&chat, &tasks));
            chat.running = true;
            assert!(!available(&chat, &tasks));
            chat.running = false;
            chat.open_elsewhere = true;
            assert!(!available(&chat, &tasks));
            chat.open_elsewhere = false;
            chat.session_id = "member".into();
            assert!(!available(&chat, &tasks));
        }
    }
}
