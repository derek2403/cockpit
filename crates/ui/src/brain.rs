//! A room belongs to the folder on screen. Its members are ordinary chats, so
//! drafts, settings, questions and sending all stay with their existing owners.
use leptos::{ev, html, prelude::*};
use protocol::{
    Agent, BrainAction, BrainMember, BrainProgress, BrainRole, BrainSaved, BrainTask, FolderInfo,
    LeftCopy, RunOptions, SessionSummary,
};
use wasm_bindgen_futures::spawn_local;

use crate::{
    agent::{AgentMark, agent_name},
    api,
    brain_tree::AgentTree,
    changes::folder_on_screen,
    dom::storage,
    format::plural,
    icons::{Glyph, Icon},
    left::{self, Page},
    panel::{Setup, use_side},
    state::{Cockpit, Tab, use_cockpit},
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

pub fn tasks(cockpit: Cockpit, folder: &str) -> Vec<BrainTask> {
    cockpit.brain.tasks.with(|remote| {
        remote
            .value
            .iter()
            .flatten()
            .filter(|task| {
                task.folder == folder
                    || task
                        .members
                        .iter()
                        .any(|m| m.folder.as_deref() == Some(folder))
            })
            .cloned()
            .collect()
    })
}

/// The open folders that are a cluster's copy of the project, which is open as well. They
/// are reached through their task and need no place among the folders.
pub fn copies(tasks: &[BrainTask], folders: &[FolderInfo]) -> Vec<String> {
    let is_open = |task: &&BrainTask| folders.iter().any(|f| f.name == task.folder);
    let own = tasks.iter().filter(is_open).flat_map(|task| {
        let folders = task.members.iter().filter_map(|m| m.folder.clone());
        folders.filter(|folder| *folder != task.folder)
    });
    own.collect()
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

pub fn active_task(cockpit: Cockpit) -> Option<BrainTask> {
    let folder = folder_on_screen(cockpit)?;
    preferred(
        &tasks(cockpit, &folder),
        cockpit.brain.selected.get().as_deref(),
        storage::get(&storage_key(&folder)).as_deref(),
    )
    .cloned()
}

/// What a task opens with: its summary once it is done, before that what it was left on.
pub fn first_tab(id: &str, done: bool) -> Tab {
    if done {
        Tab::Summary
    } else if storage::get(&format!("cockpit.board.{id}")).is_some() {
        Tab::Board
    } else {
        Tab::Chat
    }
}

pub fn remember_tab(id: &str, tab: Tab) {
    let value = match tab {
        Tab::Chat => "",
        Tab::Board => "board",
        Tab::Summary => return,
    };
    storage::set(&format!("cockpit.board.{id}"), value);
}

/// The latest first. Those from before the time was kept come last.
fn finished(list: &[BrainTask]) -> Vec<BrainTask> {
    let mut done: Vec<_> = list.iter().rev().filter(|t| t.done).cloned().collect();
    done.sort_by_key(|t| std::cmp::Reverse(t.done_at_ms));
    done
}

fn planning(cockpit: Cockpit) {
    left::show(cockpit, Page::Brain);
    cockpit.brain.open_child.set(None);
    cockpit.sidebar_open.set(false);
}

/// From the list of folders: the steps of a task if it has any, else its planning chat.
pub fn follow(cockpit: Cockpit, task: &BrainTask) {
    let has_steps = untrack(|| cockpit.brain.progress(&task.id)).is_some();
    if has_steps && !task.done {
        remember_tab(&task.id, Tab::Board);
        // The page of another task would take it for its own.
        if untrack(|| active_task(cockpit)).is_some_and(|active| active.id == task.id) {
            cockpit.brain.tab.set(Tab::Board);
        }
    }
    let is_here = |route: &crate::route::Route| route.folder.as_ref() == Some(&task.folder);
    if !cockpit.route.with_untracked(is_here) {
        cockpit.navigate(task.folder.clone(), None, false);
    }
    open(cockpit, task);
    // This is where their results are, so no flag has to stay up for them.
    cockpit.looked_at.update(|chats| chats.extend(ids(task)));
}

/// Such as "2 of 4 done".
pub fn steps_done(progress: &BrainProgress) -> String {
    format!("{} of {} done", progress.done, progress.total)
}

/// The planning chat of a task, from anywhere.
pub fn open(cockpit: Cockpit, task: &BrainTask) {
    select(cockpit, task);
    planning(cockpit);
}

#[component]
fn Room(folder: String) -> impl IntoView {
    let cockpit = use_cockpit();
    let folder = StoredValue::new(folder);
    let list = Memo::new(move |_| tasks(cockpit, &folder.get_value()));
    let active = Memo::new(move |_| active_task(cockpit));
    // Those that are done have a list of their own.
    let current = Memo::new(move |_| active.get().filter(|t| !t.done));
    let editing = RwSignal::new(None::<Edit>);
    let new_task = move |_| editing.set(Some(Edit::Create(folder.get_value())));
    let configure = Callback::new(move |member| {
        if let Some(task) = active.get_untracked() {
            editing.set(Some(Edit::Configure(task, member)));
        }
    });
    let listing = RwSignal::new(false);
    let ready = move || cockpit.brain.tasks.with(|r| r.value.is_some());
    let choose = move |task: &BrainTask| {
        listing.set(false);
        self::open(cockpit, task);
    };
    let open = move |edit: fn(BrainTask) -> Edit| editing.set(active.get_untracked().map(edit));
    let can_add = move || trusted(cockpit, &folder.get_value());
    let page = move |tab: Tab| {
        if let Some(task) = active.get_untracked() {
            remember_tab(&task.id, tab);
        }
        cockpit.brain.tab.set(tab);
        planning(cockpit);
    };
    let is_page = move |tab: Tab| {
        let is_on = cockpit.brain.planning.get() && cockpit.brain.tab.get() == tab;
        is_on.to_string()
    };
    // Which tasks the panel is about. It goes along when a task is done or opened again.
    let archive = RwSignal::new(false);
    let is_done = Memo::new(move |_| active.with(|t| t.as_ref().map(|t| (t.id.clone(), t.done))));
    Effect::new(move || archive.set(is_done.get().is_some_and(|(_, done)| done)));
    let show_open = move |_| {
        archive.set(false);
        let is_done = active.with_untracked(|t| t.as_ref().is_some_and(|t| t.done));
        if is_done && let Some(task) = list.get_untracked().into_iter().find(|t| !t.done) {
            select(cockpit, &task);
        }
    };
    let old = Memo::new(move |_| list.with(|list| finished(list)));
    // The page beside it has the same button, where there is room for both.
    let is_twin = move || cockpit.brain.planning.get() && cockpit.brain.tab.get() == Tab::Chat;
    view! {
        <Show when=move || old.with(|old| !old.is_empty())>
            <div class="cluster-provider brain-scope" role="group" aria-label="Tasks">
                <button type="button" aria-pressed=move || (!archive.get()).to_string() on:click=show_open>"Active"</button>
                <button type="button" aria-pressed=move || archive.get().to_string() on:click=move |_| {
                    listing.set(false);
                    archive.set(true);
                }>"Finished "<small>{move || old.with(Vec::len)}</small></button>
            </div>
        </Show>
        <Show when=move || archive.get()>
            <div class="brain-archive">
                {move || old.get().into_iter().map(|task| {
                    let id = StoredValue::new(task.id.clone());
                    let title = task.title.clone();
                    let day = task.done_at_ms.map_or_else(|| "Done".into(), |at| {
                        format!("Done {}", crate::format::age_words(crate::dom::now_ms(), at as u64))
                    });
                    let left = task.members.len() as u32;
                    let left = (left > 0).then(|| format!(" · {} left", plural(left, "chat")));
                    let is_shown = move || cockpit.brain.planning.get()
                        && active.with(|t| t.as_ref().is_some_and(|t| t.id == id.get_value()));
                    view! {
                        <button class="brain-link brain-item" aria-pressed=move || is_shown().to_string() on:click=move |_| choose(&task)>
                            <Icon glyph=Glyph::Check/>
                            <span><b>{title}</b><small>{day}{left}</small></span>
                        </button>
                    }
                }).collect_view()}
            </div>
        </Show>
        <div hidden=archive>
        <div class="brain-switch">
            <button type="button" title="All tasks" disabled=move || current.with(Option::is_none)
                aria-expanded=move ||listing.get().to_string() on:click=move |_|listing.update(|b|*b = !*b)>
                <span>
                    <small>{folder.get_value()}</small>
                    <b>{move || current.with(|t| t.as_ref().map_or_else(|| "Brain".into(), |t| t.title.clone()))}</b>
                </span>
                <Show when=move ||current.with(Option::is_some)><Icon glyph=Glyph::Chevron /></Show>
            </button>
            <button class="icon-button" title="New task" aria-label="New task" disabled=move || !ready() on:click=new_task>
                <Icon glyph=Glyph::Plus />
            </button>
        </div>
        <Show when=move ||listing.get()>
            <div class="brain-tasks">
                {move || list.get().into_iter().filter(|t| !t.done).map(move |task| {
                    let selected = active.with_untracked(|current| current.as_ref().is_some_and(|t| t.id == task.id));
                    let title = task.title.clone();
                    let count = plural(task.members.len() as u32, "cluster");
                    view! {
                        <button class="brain-link brain-item" aria-pressed=selected.to_string() on:click=move |_| choose(&task)>
                            <span><b>{title}</b><small>{count}</small></span>
                            {selected.then(||view!{<Icon glyph=Glyph::Check/>})}
                        </button>
                    }
                }).collect_view()}
            </div>
        </Show>
        {move || {
            let Some(task) = current.get() else {
                return view!{
                    <Show when=ready fallback=||view!{<p class="left-note">"Loading tasks…"</p>}>
                        <div class="brain-empty">
                            <p>"Start a task to plan with your agents and follow their work."</p>
                            <button type="button" class="button is-primary" class:is-twin=move || cockpit.brain.planning.get() && active.with(Option::is_none) on:click=new_task>"New task"</button>
                        </div>
                    </Show>
                }.into_any();
            };
            let has_clusters = !task.members.is_empty();
            let whole = RwSignal::new(false);
            let id = StoredValue::new(task.id.clone());
            view!{
                {(!task.goal.is_empty()).then(|| view!{
                    <button type="button" class="brain-about" title="Show all of the goal" aria-expanded=move || whole.get().to_string()
                        on:click=move |_| whole.update(|on| *on = !*on)>{task.goal.clone()}</button>
                })}
                <button class="brain-link brain-plan" aria-pressed=move || is_page(Tab::Chat) on:click=move |_| page(Tab::Chat)>
                    <Icon glyph=Glyph::Chats/>"Plan"
                </button>
                <button class="brain-link brain-plan" aria-pressed=move || is_page(Tab::Board) on:click=move |_| page(Tab::Board)>
                    <Icon glyph=Glyph::Play/>"Run"
                    {move || cockpit.brain.progress(&id.get_value()).map(|p| view!{ <small>{steps_done(&p)}</small> })}
                </button>
                <AgentTree task=task configure=configure />
                <div class="brain-actions">
                        <button class="button" class:is-twin=move || !has_clusters && is_twin() disabled=move || !can_add() on:click=move |_| open(Edit::Cluster)>
                            <Icon glyph=Glyph::Plus />"New cluster"
                        </button>
                        <button class="button is-quiet" disabled=move || !can_add() on:click=move |_| open(Edit::Attach)>
                            "Use existing chat"
                        </button>
                        <button class="button is-quiet" on:click=move |_| open(Edit::SetDone)>
                            <Icon glyph=Glyph::Check />"Mark task done"
                        </button>
                </div>
                <Show when=move || !can_add()>
                    <p class="left-note">"Trust this project in Chats before adding clusters."</p>
                </Show>
            }.into_any()
        }}
        </div>
        {move || editing.get().map(|edit| {
            listing.set(false);
            view! { <TaskDialog edit=edit editing=editing /> }
        })}
    }
}

#[component]
pub fn NewTask(folder: String) -> impl IntoView {
    let editing = RwSignal::new(None);
    view! {
        <button type="button" class="button is-primary" on:click=move |_|editing.set(Some(Edit::Create(folder.clone())))>
            <Icon glyph=Glyph::Plus/>"New task"
        </button>
        {move ||editing.get().map(|edit|view!{<TaskDialog edit=edit editing=editing/>})}
    }
}

#[component]
pub fn NewCluster(task: BrainTask) -> impl IntoView {
    let cockpit = use_cockpit();
    let editing = RwSignal::new(None);
    let folder = task.folder.clone();
    view! {
        <button type="button" class="button is-primary" disabled=move ||task.done||!trusted(cockpit,&folder)
            on:click=move |_|editing.set(Some(Edit::Cluster(task.clone())))>
            <Icon glyph=Glyph::Plus/>"New cluster"
        </button>
        {move ||editing.get().map(|edit|view!{<TaskDialog edit=edit editing=editing/>})}
    }
}

/// What can still be done with a task that is done.
#[component]
pub fn AfterTask(task: BrainTask, #[prop(into)] busy: Signal<bool>) -> impl IntoView {
    let editing = RwSignal::new(None);
    let has_chats = !task.members.is_empty();
    let task = StoredValue::new(task);
    let open = move |edit: fn(BrainTask) -> Edit| editing.set(Some(edit(task.get_value())));
    view! {
        <div class="brain-after">
            {has_chats.then(|| view!{
                <button type="button" class="button is-primary" disabled=busy on:click=move |_| open(Edit::DeleteClusters)>"Delete its chats"</button>
            })}
            <button type="button" class="button" on:click=move |_| open(Edit::SetDone)>"Reopen task"</button>
            <button type="button" class="button is-delete" disabled=busy on:click=move |_| open(Edit::Delete)>"Delete task"</button>
        </div>
        {move || editing.get().map(|edit| view!{ <TaskDialog edit=edit editing=editing /> })}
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
    Cluster(BrainTask),
    Configure(BrainTask, BrainMember),
    Attach(BrainTask),
    Remove(BrainTask, BrainMember),
    SetDone(BrainTask),
    DeleteClusters(BrainTask),
    Delete(BrainTask),
}

/// What becomes of the chats of a task, and of the copies of the project that they are in.
fn deleted_chats(task: &BrainTask) -> String {
    let has = |agent| task.members.iter().any(|m| m.agent == agent);
    let fate = match (has(Agent::Claude), has(Agent::Codex)) {
        (true, true) => format!(
            "Claude chats go to the Trash of {}, and Codex archives its own.",
            crate::host::current().name
        ),
        (_, true) => "Codex archives their chats.".into(),
        _ => format!(
            "Their chats go to the Trash of {}.",
            crate::host::current().name
        ),
    };
    let trees = if task.members.iter().any(|m| m.folder.is_some()) {
        " Copies of the project whose work is committed and merged are deleted with their branches, also the files in them that git ignores, such as .env. The others stay under Source control."
    } else {
        ""
    };
    format!("{fate} The files they changed stay as they are.{trees}")
}

fn ids(task: &BrainTask) -> Vec<String> {
    let members = task.members.iter();
    members.map(|m| m.session_id.clone()).collect()
}

fn clusters(task: &BrainTask) -> String {
    let names: Vec<_> = task.members.iter().map(|m| m.name.as_str()).collect();
    names.join(", ")
}

fn available(chat: &SessionSummary, tasks: &[BrainTask]) -> bool {
    !chat.running
        && !chat.open_elsewhere
        && !tasks
            .iter()
            .flat_map(|task| &task.members)
            .any(|member| member.session_id == chat.session_id)
}

#[derive(Clone, PartialEq)]
struct AvailableChat {
    folder: String,
    chat: SessionSummary,
    trusted: bool,
}

fn number(value: &str) -> Option<u32> {
    value.trim().parse().ok()
}

#[component]
fn TaskDialog(edit: Edit, editing: RwSignal<Option<Edit>>) -> impl IntoView {
    let cockpit = use_cockpit();
    let side = use_side();
    let (title, confirm, task) = match &edit {
        Edit::Create(_) => ("New task", "Create task", None),
        Edit::Cluster(task) => ("New cluster", "Create cluster", Some(task)),
        Edit::Configure(task, _) => ("Cluster settings", "Save changes", Some(task)),
        Edit::Attach(task) => ("Use existing chat", "Add cluster", Some(task)),
        Edit::Remove(task, _) => ("Remove cluster", "Remove", Some(task)),
        Edit::SetDone(task) if task.done => ("Reopen task", "Reopen", Some(task)),
        Edit::SetDone(task) => ("Mark task done", "Mark done", Some(task)),
        Edit::DeleteClusters(task) => ("Delete chats", "Delete", Some(task)),
        Edit::Delete(task) => ("Delete task", "Delete", Some(task)),
    };
    let before = cockpit.route.get_untracked();
    let task_id = RwSignal::new(task.map(|t| t.id.clone()).unwrap_or_default());
    let session = RwSignal::new(before.session.clone().unwrap_or_default());
    let folder = StoredValue::new(before.folder.clone().unwrap_or_default());
    let list = Memo::new(move |_| tasks(cockpit, &folder.get_value()));
    let all_chats = RwSignal::new(Vec::<AvailableChat>::new());
    if matches!(edit, Edit::Attach(_)) {
        let settings = cockpit.settings.get_value();
        let project = task
            .map(|t| t.folder.clone())
            .unwrap_or_else(|| folder.get_value());
        spawn_local(async move {
            let mut folders = vec![project.clone()];
            let path = format!(
                "/api/folders/{}/changes/worktrees/overview",
                crate::route::encode(&project)
            );
            if let Ok(trees) = api::exchange::<protocol::WorktreeOverview>(
                &settings,
                "GET",
                &path,
                None,
                api::REQUEST_TIMEOUT_MS,
            )
            .await
            {
                folders.extend(trees.managed.into_iter().map(|tree| tree.folder));
            }
            for folder in folders {
                if let Ok(chats) = api::sessions(&settings, &folder).await {
                    all_chats.update(|rows| {
                        rows.extend(chats.into_iter().map(|chat| AvailableChat {
                            folder: folder.clone(),
                            chat,
                            trusted: false,
                        }))
                    });
                }
            }
        });
    }
    let chats = Memo::new(move |_| {
        all_chats.with(|rows| {
            list.with(|tasks| {
                rows.iter()
                    .filter(|row| available(&row.chat, tasks))
                    .cloned()
                    .map(|mut row| {
                        row.trusted = trusted(cockpit, &row.folder);
                        row
                    })
                    .collect::<Vec<_>>()
            })
        })
    });
    let chosen_chat = Memo::new(move |_| {
        chats.with(|rows| {
            rows.iter()
                .find(|row| row.chat.session_id == session.get())
                .cloned()
        })
    });
    let member = match &edit {
        Edit::Configure(_, member) => Some(member),
        _ => None,
    };
    let name = RwSignal::new(member.map(|m| m.name.clone()).unwrap_or_default());
    let text = RwSignal::new(String::new());
    let agent = RwSignal::new(member.map_or_else(|| cockpit.last_agent(), |m| m.agent));
    let options = RwSignal::new(member.map(|m| m.options.clone()).unwrap_or_default());
    let helper = RwSignal::new(member.and_then(|m| m.helper.clone()).unwrap_or_default());
    let max_subagents = RwSignal::new(
        member
            .and_then(|m| m.max_subagents)
            .map(|n| n.to_string())
            .unwrap_or_default(),
    );
    let max_depth = RwSignal::new(
        member
            .and_then(|m| m.max_depth)
            .map(|n| n.to_string())
            .unwrap_or_default(),
    );
    let roles = RwSignal::new(
        member
            .iter()
            .flat_map(|m| m.roles.iter().cloned())
            .map(RoleDraft::new)
            .collect::<Vec<_>>(),
    );
    let read_roles = move || roles.get().into_iter().map(RoleDraft::read).collect();
    let busy = RwSignal::new(false);
    let with_summary = RwSignal::new(true);
    let keep = RwSignal::new(false);
    let is_deletion = matches!(edit, Edit::DeleteClusters(_) | Edit::Delete(_));
    let remove = member.map(|_| {
        let remove = edit.clone();
        view! {
            <button type="button" class="button is-quiet cluster-remove" disabled=busy on:click=move |_|{
                if let Edit::Configure(task,member)=remove.clone(){
                    editing.set(Some(Edit::Remove(task,member)));
                }
            }>"Remove cluster"</button>
        }
    });
    let error = RwSignal::new(String::new());
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        if let Some(d) = dialog.get() {
            crate::dom::show_modal(&d);
        }
    });
    let edited = StoredValue::new(edit.clone());
    let locked = move || {
        edited.with_value(|e| matches!(e, Edit::Configure(..)))
            && list.with(|tasks| {
                tasks
                    .iter()
                    .any(|task| task.id == task_id.get() && task.done)
            })
    };
    let valid = move || {
        let named = || name.with(|value| !value.trim().is_empty());
        edited.with_value(|edit| match edit {
            Edit::Create(_) => named() && text.with(|value| !value.trim().is_empty()),
            Edit::Cluster(_) | Edit::Configure(..) => {
                !locked()
                    && named()
                    && roles.with(|roles| {
                        roles
                            .iter()
                            .all(|role| role.name.with(|n| !n.trim().is_empty()))
                    })
            }
            Edit::Attach(_) => {
                named()
                    && chats.with(|chats| {
                        let id = session.get();
                        chats
                            .iter()
                            .any(|row| row.chat.session_id == id && row.trusted)
                    })
                    && list.with(|tasks| tasks.iter().any(|t| !t.done && t.id == task_id.get()))
            }
            Edit::SetDone(_) | Edit::Remove(..) | Edit::DeleteClusters(_) | Edit::Delete(_) => true,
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
            Edit::DeleteClusters(_) if with_summary.get() => BrainAction::Close { id },
            Edit::SetDone(task) if !task.done && !task.members.is_empty() && !keep.get() => {
                BrainAction::Close { id }
            }
            Edit::SetDone(task) => BrainAction::SetDone {
                id,
                done: !task.done,
            },
            Edit::DeleteClusters(_) => BrainAction::DeleteClusters { id },
            Edit::Delete(_) => BrainAction::Delete { id },
            Edit::Remove(_, member) => BrainAction::Remove {
                id,
                session_id: member.session_id,
            },
            Edit::Attach(_) => BrainAction::Attach {
                copy_from: None,
                id,
                name,
                session_id: session.get(),
                folder: chats.with(|rows| {
                    rows.iter()
                        .find(|row| row.chat.session_id == session.get())
                        .map(|row| row.folder.clone())
                }),
            },
            Edit::Cluster(_) => BrainAction::Cluster {
                id,
                name,
                agent: agent.get(),
                options: options.get(),
                roles: read_roles(),
                helper: Some(helper.get()).filter(|v| !v.is_empty()),
                max_subagents: number(&max_subagents.get()),
                max_depth: number(&max_depth.get()),
            },
            Edit::Configure(_, member) => BrainAction::Configure {
                id,
                session_id: member.session_id,
                name,
                options: options.get(),
                roles: read_roles(),
                helper: Some(helper.get()).filter(|v| !v.is_empty()),
                max_subagents: number(&max_subagents.get()),
                max_depth: number(&max_depth.get()),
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
        let is_closing = matches!(wanted, BrainAction::Close { .. });
        let gone: Vec<String> = edited.with_value(|edit| match edit {
            Edit::DeleteClusters(task) | Edit::Delete(task) => ids(task),
            Edit::SetDone(task) if is_closing => ids(task),
            _ => Vec::new(),
        });
        spawn_local(async move {
            let body = serde_json::to_string(&wanted).ok();
            // Removing the copies of several clusters takes git a while.
            let result =
                api::exchange::<BrainSaved>(&settings, "POST", "/api/brain", body, 120_000).await;
            // Said also if this dialog and its task are gone by now.
            if let Ok(saved) = &result
                && !saved.copies.is_empty()
            {
                cockpit.brain.copies.try_set(saved.copies.clone());
            }
            if busy.is_disposed() {
                return;
            }
            busy.set(false);
            match result.map(|saved| saved.task) {
                Ok(saved) => {
                    // The chat behind the planning page may be one of them.
                    let is_gone = |id: &String| gone.contains(id);
                    let route = cockpit.route.get_untracked();
                    if route.session.as_ref().is_some_and(is_gone)
                        && let Some(folder) = route.folder
                    {
                        cockpit.navigate(folder, None, true);
                        planning(cockpit);
                    }
                    if let BrainAction::Delete { id } = &wanted {
                        cockpit.brain.deleted(id);
                        cockpit.brain.selected.set(None);
                        planning(cockpit);
                    } else if cockpit.route.get_untracked() == before.get_value() {
                        select(cockpit, &saved);
                        cockpit.brain.saved(saved.clone());
                        if matches!(
                            wanted,
                            BrainAction::Create { .. }
                                | BrainAction::Cluster { .. }
                                | BrainAction::Attach { .. }
                                | BrainAction::Remove { .. }
                                | BrainAction::Close { .. }
                        ) {
                            side.close();
                            planning(cockpit);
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
              <div class="brain-fields">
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
                        {move||chats.get().into_iter().map(|row|view!{
                            <option value=row.chat.session_id.clone() selected=row.chat.session_id==session.get_untracked()>
                                {row.folder.clone()}" · "{agent_name(row.chat.agent)}" · "{row.chat.title}
                            </option>
                        }).collect_view()}
                    </select></label>
                    {move || chosen_chat.get().filter(|row|!row.trusted).map(|row| {
                        let folder=row.folder.clone();
                        view!{<button type="button" class="button" on:click=move |_|cockpit.trust_folder(folder.clone())>
                            "Trust "{row.folder}
                        </button>
                        <p class="muted">"This chat is in a separate copy of the project. Trust that folder before you add the chat."</p>}
                    })}
                })}
                {matches!(edit, Edit::Create(_)).then(||view!{
                    <label>"Title"<input required maxlength="120" bind:value=name /></label>
                    <label>"Goal"<textarea required rows="4" maxlength="8000" bind:value=text></textarea></label>
                })}
                {matches!(edit,Edit::Cluster(_) | Edit::Attach(_) | Edit::Configure(..)).then(||view!{
                    <label>"Cluster name"<input required maxlength="120" placeholder="e.g. Backend" bind:value=name /></label>
                })}
                {matches!(edit,Edit::Cluster(_) | Edit::Attach(_)).then(||view!{
                    <p class="muted">{move||list.with(|tasks| {
                        tasks.iter().find(|task|task.id == task_id.get()).map(|task| if task.members.is_empty(){
                            "The first cluster can edit the project. Those you add later plan, or work in their own copy.".to_string()
                        }else{format!("Shares the folder with {}. Claude edits once you approve its plan. Codex edits in its own copy, or in a step under Run.",task.members[0].name)})
                    })}</p>
                })}
                {matches!(edit,Edit::Cluster(_) | Edit::Configure(..)).then(||view!{
                    <ClusterOptions agent=agent options=options roles=roles creating=member.is_none()
                        helper=helper max_subagents=max_subagents max_depth=max_depth />
                })}
                {match edit.clone() {
                    Edit::SetDone(task) if !task.done && !task.members.is_empty() => Some(view!{
                        <p>{move || if keep.get() {
                            "No summaries are written, and all chats stay. You can delete them later."
                        } else {
                            "Each cluster writes a short summary, then its chat is deleted. You find the summaries under Finished."
                        }}</p>
                        <label class="brain-role-edit"><input type="checkbox" bind:checked=keep />"Keep the chats, without summaries"</label>
                        <p class="muted">{
                            let turns = plural(task.members.len() as u32, "prompt");
                            let fate = deleted_chats(&task);
                            move || (!keep.get()).then(|| format!("Uses {turns}. {fate} A chat stays if its summary fails."))
                        }</p>
                    }.into_any()),
                    Edit::DeleteClusters(task) => Some(view!{
                        <label class="brain-role-edit"><input type="checkbox" bind:checked=with_summary />
                            {format!("Ask for summaries first ({})",plural(task.members.len() as u32,"prompt"))}
                        </label>
                        <p class="muted">{move || if with_summary.get() {
                            "A chat stays if its summary fails."
                        } else {
                            "No summaries will be requested. Reopening the task will not restore deleted chats."
                        }}</p>
                    }.into_any()),
                    _ => None,
                }}
                {match edit {
                    Edit::DeleteClusters(task) => Some(format!("Delete {}? {}", clusters(&task), deleted_chats(&task))),
                    Edit::Delete(task) if task.members.is_empty() => Some("Its planning chat and board are gone for good. Project memory stays.".into()),
                    Edit::Delete(task) => Some(format!("Its planning chat and board are gone for good. Project memory stays. This also deletes {}. {}", clusters(&task), deleted_chats(&task))),
                    Edit::SetDone(task) => Some(if task.done {
                        "Agents can join again. Deleted chats do not come back.".into()
                    } else {
                        "You can reopen the task later.".into()
                    }),
                    Edit::Remove(task,member) => {
                        let next = task.members.first().filter(|m|m.session_id==member.session_id)
                            .and(task.members.get(1)).map(|m|format!(" {} can then edit files.",m.name)).unwrap_or_default();
                        Some(format!("Remove {} from this task? The chat stays in the project. Stop the chat first if it is running.{next}",member.name))
                    }
                    _ => None
                }}
              </div>
                <Show when=locked><p class="muted brain-locked">"Reopen the task to change this cluster."</p></Show>
                <Show when=move||!error.with(String::is_empty)><div role="alert" class="error-box">{error}</div></Show>
                <div class="brain-buttons">
                    {remove}
                    <button type="button" class="button" on:click=move |_|editing.set(None) disabled=busy>"Cancel"</button>
                    <button type="submit" class="button" class:is-primary=!is_deletion class:is-delete=is_deletion disabled=move ||busy.get()||!valid()>
                        {move||if busy.get(){if is_deletion {"Deleting…"} else {"Saving…"}}else{confirm}}
                    </button>
                </div>
            </form>
        </dialog>
    }
}

/// One line for a copy: what became of the folder, and of its branch.
fn copy_fate(copy: &LeftCopy) -> String {
    match (copy.removed, copy.why.is_empty()) {
        (true, true) => "Deleted with its branch. The project has all of its work.".into(),
        (true, false) => format!("Deleted. Its branch stays: {}.", copy.why),
        (false, _) => format!("Stays: {}.", copy.why),
    }
}

/// Tells what became of the copies of the project whose clusters were deleted just now.
#[component]
pub fn CopiesLeft() -> impl IntoView {
    let cockpit = use_cockpit();
    let copies = cockpit.brain.copies;
    move || {
        let list = copies.get();
        (!list.is_empty()).then(|| view! { <CopiesDialog list=list /> })
    }
}

#[component]
fn CopiesDialog(list: Vec<LeftCopy>) -> impl IntoView {
    let cockpit = use_cockpit();
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        if let Some(d) = dialog.get() {
            crate::dom::show_modal(&d);
        }
    });
    let close = move || cockpit.brain.copies.set(Vec::new());
    let stay = list.iter().any(|copy| !copy.removed);
    // Those that need a look come first.
    let (kept, gone): (Vec<_>, Vec<_>) = list.into_iter().partition(|copy| !copy.removed);
    view! {
        <dialog class="dialog brain-dialog" aria-label="Copies of the project" node_ref=dialog on:close=move |_| close()>
            <div class="dialog-head">
                <h2>"Copies of the project"</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| close()><Icon glyph=Glyph::Close /></button>
            </div>
            <div class="brain-fields">
                <p>{if stay {
                    "Not every copy of these clusters could be deleted with them. What stays is as it was."
                } else {
                    "The copies of these clusters are deleted with them."
                }}</p>
                <ul class="brain-copies">
                    {kept.into_iter().chain(gone).map(|copy| {
                        let fate = copy_fate(&copy);
                        let glyph = if copy.removed { Glyph::Check } else { Glyph::Alert };
                        view! {
                            <li class:is-kept=!copy.removed>
                                <Icon glyph=glyph />
                                <div>
                                    <b>{copy.name}</b>
                                    {(!copy.branch.is_empty()).then(|| view! { <small><Icon glyph=Glyph::Branch />{copy.branch}</small> })}
                                    <p>{fate}</p>
                                </div>
                            </li>
                        }
                    }).collect_view()}
                </ul>
                {stay.then(|| view! {
                    <p class="muted">"You find the copies that stay under Source control, Worktrees, in their project. Merge or remove them there."</p>
                })}
            </div>
            <div class="brain-buttons">
                <button type="button" class="button is-primary" on:click=move |_| close()>"OK"</button>
            </div>
        </dialog>
    }
}

#[derive(Clone, Copy)]
struct RoleDraft {
    name: RwSignal<String>,
    instructions: RwSignal<String>,
    preset: RwSignal<String>,
    may_edit: RwSignal<bool>,
    options: RwSignal<RunOptions>,
}

impl RoleDraft {
    fn new(role: BrainRole) -> Self {
        Self {
            name: RwSignal::new(role.name),
            instructions: RwSignal::new(role.instructions),
            preset: RwSignal::new(role.preset.unwrap_or_default()),
            may_edit: RwSignal::new(role.may_edit),
            options: RwSignal::new(role.options),
        }
    }

    fn read(self) -> BrainRole {
        let preset = self.preset.get();
        BrainRole {
            name: self.name.get().trim().to_owned(),
            instructions: self.instructions.get().trim().to_owned(),
            preset: (!preset.is_empty()).then_some(preset),
            may_edit: self.may_edit.get(),
            options: self.options.get(),
        }
    }
}

#[component]
fn ClusterOptions(
    agent: RwSignal<Agent>,
    options: RwSignal<RunOptions>,
    roles: RwSignal<Vec<RoleDraft>>,
    creating: bool,
    helper: RwSignal<String>,
    max_subagents: RwSignal<String>,
    max_depth: RwSignal<String>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let change = move |target| {
        if agent.get_untracked() != target {
            options.set(RunOptions::default());
            roles.with_untracked(|roles| {
                for role in roles {
                    role.options.set(RunOptions::default());
                }
            });
            agent.set(target);
        }
    };
    let owner = Owner::current().expect("cluster dialog owner");
    let add = move |_| {
        roles.update(|roles| {
            roles.push(owner.with(|| RoleDraft::new(BrainRole::default())));
        });
    };
    let lead = move || agent.get_untracked();
    let is_set = roles.with_untracked(|roles| !roles.is_empty())
        || [helper, max_subagents, max_depth]
            .iter()
            .any(|field| field.with_untracked(|text| !text.is_empty()));
    view! {
        <div class="cluster-section">
            <div class="cluster-heading">
                <h3>"Agent"</h3>
                <Show when=move ||creating && cockpit.has_codex() fallback=move||view!{
                    <b><AgentMark agent=lead()/>{agent_name(lead())}</b>
                }>
                    <div class="cluster-provider" role="group" aria-label="Agent">
                        {[Agent::Claude,Agent::Codex].into_iter().map(move |target|view!{
                            <button type="button" aria-pressed=move ||(target==agent.get()).to_string()
                                on:click=move |_|change(target)>
                                <AgentMark agent=target/>{agent_name(target)}
                            </button>
                        }).collect_view()}
                    </div>
                </Show>
            </div>
            <AgentOptions agent=agent options=options />
        </div>
        <details class="cluster-more" open=is_set>
            <summary><Icon glyph=Glyph::Chevron/>"Subagents and more"</summary>
        <div class="cluster-section">
            <label>"What it does"<select bind:value=helper>
                <option value="">"Plans and works"</option>
                <option value="reviewer">"Helps as a reviewer"</option>
                <option value="advisor">"Helps as an advisor"</option>
                <option value="researcher">"Helps as a researcher"</option>
            </select></label>
            <Show when=move||agent.get()==Agent::Codex>
                <div class="brain-options">
                    <label>"Most subagents at once"<input type="number" min="1" max="32" placeholder="Default" bind:value=max_subagents /></label>
                    <label>"Subagents within subagents"<input type="number" min="1" max="5" placeholder="Default" bind:value=max_depth /></label>
                </div>
            </Show>
        </div>
        <div class="cluster-section">
            <div class="cluster-heading">
                <h3>"Subagent roles"</h3>
                <button type="button" class="button" disabled=move||roles.with(|r| r.len()>=8) on:click=add>
                    <Icon glyph=Glyph::Plus/>"Add role"
                </button>
            </div>
            <p class="muted">{move ||match agent.get(){
                Agent::Claude=>"Subagents Claude can hand work to. It decides when.",
                Agent::Codex=>"Subagents Codex can hand work to. It decides when.",
            }}</p>
            <For each=move ||roles.get() key=|role| role.name let:role>
                <RoleForm role=role agent=agent roles=roles />
            </For>
        </div>
        </details>
    }
}

#[component]
fn RoleForm(
    role: RoleDraft,
    agent: RwSignal<Agent>,
    roles: RwSignal<Vec<RoleDraft>>,
) -> impl IntoView {
    let RoleDraft {
        name,
        instructions,
        preset,
        may_edit,
        options,
    } = role;
    let field = NodeRef::<html::Input>::new();
    let new = name.with_untracked(String::is_empty);
    if new {
        Effect::new(move || {
            if let Some(node) = field.get() {
                let _ = node.focus();
            }
        });
    }
    view! {
        <details class="cluster-role" open=new>
            <summary>
                <Icon glyph=Glyph::Chevron/>
                <b>{move ||name.with(|s| if s.trim().is_empty(){"New role".into()}else{s.clone()})}</b>
                <small>{move ||options.with(|o|o.model.as_deref().map(crate::format::model_label).unwrap_or_else(||"Default".into()))}</small>
            </summary>
            <div>
                <label>"Role name"<input required maxlength="60" placeholder="e.g. Code reviewer" bind:value=name node_ref=field /></label>
                <AgentOptions agent=agent options=options/>
                <label>"Work type"<select bind:value=preset>
                    <option value="">"Coding"</option>
                    <option value="research">"Research"</option>
                    <option value="review">"Review"</option>
                    <option value="testing">"Testing"</option>
                </select></label>
                <label class="brain-role-edit"><input type="checkbox" bind:checked=may_edit />"May edit files where supported"</label>
                <label>"Instructions"<textarea rows="2" maxlength="1000" placeholder="What should this subagent handle?" bind:value=instructions></textarea></label>
                <button type="button" class="button is-quiet" on:click=move |_|roles.update(|r|r.retain(|row|row.name!=name))>
                    <Icon glyph=Glyph::Trash/>"Remove role"
                </button>
            </div>
        </details>
    }
}

#[component]
fn AgentOptions(agent: RwSignal<Agent>, options: RwSignal<RunOptions>) -> impl IntoView {
    let cockpit = use_cockpit();
    let codex = Signal::derive(move || agent.get() == Agent::Codex);
    let setup = Setup::for_choice(cockpit, codex, options);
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
            done_at_ms: None,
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
    fn copies_leave_the_list_only_beside_their_project() {
        let folder = |name: &str| FolderInfo {
            name: name.into(),
            path: format!("/home/{name}"),
            session_count: 1,
            last_activity_ms: None,
            running: false,
            working: vec![],
            waiting: false,
            git_branch: None,
            trusted: true,
            missing: false,
            flag: None,
            pinned: false,
        };
        let member = |folder: Option<&str>| BrainMember {
            session_id: "chat".into(),
            name: "Web".into(),
            agent: Agent::Codex,
            options: RunOptions::default(),
            folder: folder.map(Into::into),
            helper: None,
            max_subagents: None,
            max_depth: None,
            roles: vec![],
        };
        let mut task = room("shop", false);
        task.members = vec![member(None), member(Some("app")), member(Some("copy"))];
        let all = [folder("app"), folder("copy"), folder("other")];
        assert_eq!(copies(&[task.clone()], &all), ["copy"]);
        assert!(copies(&[task], &all[1..]).is_empty());
    }

    #[test]
    fn a_copy_says_what_became_of_it_and_of_its_branch() {
        let copy = |removed, why: &str| LeftCopy {
            name: "Web".into(),
            branch: "brain/web".into(),
            removed,
            why: why.into(),
        };
        assert_eq!(
            copy_fate(&copy(false, "2 commits are not merged into main")),
            "Stays: 2 commits are not merged into main."
        );
        assert_eq!(
            copy_fate(&copy(true, "")),
            "Deleted with its branch. The project has all of its work."
        );
        assert_eq!(
            copy_fate(&copy(true, "it was there before the copy")),
            "Deleted. Its branch stays: it was there before the copy."
        );
    }

    #[test]
    fn finished_tasks_begin_with_the_latest() {
        let at = |id: &str, at| BrainTask {
            done_at_ms: at,
            ..room(id, true)
        };
        let list = [
            at("oldest", None),
            at("late", Some(9)),
            room("open", false),
            at("old", None),
            at("early", Some(2)),
        ];
        let ids: Vec<_> = finished(&list).into_iter().map(|t| t.id).collect();
        assert_eq!(ids, ["late", "early", "old", "oldest"]);
    }

    #[test]
    fn attach_lists_idle_chats_outside_other_tasks() {
        let mut task = room("checkout", true);
        task.members.push(BrainMember {
            session_id: "member".into(),
            name: "Developer".into(),
            agent: Agent::Codex,
            options: RunOptions::default(),
            folder: None,
            helper: None,
            max_subagents: None,
            max_depth: None,
            roles: vec![],
        });
        let tasks = [task];
        for agent in [Agent::Claude, Agent::Codex] {
            let mut chat = SessionSummary {
                session_id: "other".into(),
                agent,
                pinned: false,
                in_task: false,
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
