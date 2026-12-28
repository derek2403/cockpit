//! One row per native chat or agent. Opening a descendant goes through the
//! normal chat socket and uses the existing child view for delivery and Stop.
use crate::{
    agent::{AgentMark, agent_name},
    api,
    format::{model_label, plural},
    icons::{Glyph, Icon},
    state::use_cockpit,
};
use leptos::{html, prelude::*};
use protocol::{
    AgentChild, AgentSnapshot, BrainAction, BrainMember, BrainTask, Changes, NewSession, TaskInfo,
    TaskState, WorktreeAction, WorktreeRequest,
};
use std::collections::{HashMap, HashSet};
use wasm_bindgen_futures::spawn_local;

/// Put children below their parent even if the CLI reported them out of order.
/// If a parent is missing (e.g. evicted), keep the remaining branch reachable.
pub(crate) fn order(children: &[AgentChild]) -> Vec<(usize, usize)> {
    let mut branches = HashMap::<&str, Vec<usize>>::new();
    let keys: HashSet<_> = children.iter().map(|c| c.task.key.as_str()).collect();
    let mut roots = vec![];
    for (i, child) in children.iter().enumerate() {
        if let Some(parent) = child.parent.as_deref().filter(|k| keys.contains(k)) {
            branches.entry(parent).or_default().push(i);
        } else {
            roots.push(i);
        }
    }
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for root in roots.into_iter().chain(0..children.len()) {
        if seen.contains(&root) {
            continue;
        }
        let mut stack = vec![(root, 0)];
        while let Some((at, depth)) = stack.pop() {
            if seen.insert(at) {
                rows.push((at, depth));
                if let Some(next) = branches.get(children[at].task.key.as_str()) {
                    stack.extend(next.iter().rev().map(|&i| (i, depth + 1)));
                }
            }
        }
    }
    rows
}

fn status(state: TaskState, waiting: bool) -> (&'static str, &'static str) {
    if waiting {
        return ("waiting", "Waiting for you");
    }
    match state {
        TaskState::Running => ("running", "Running"),
        TaskState::Completed => ("done", "Done"),
        TaskState::Failed => ("failed", "Failed"),
        TaskState::Stopped => ("idle", "Stopped"),
        TaskState::Unknown => ("idle", "Idle"),
    }
}

fn detail(
    state: TaskState,
    waiting: bool,
    model: Option<&str>,
    activity: Option<&str>,
) -> impl IntoView + use<> {
    let (class, label) = status(state, waiting);
    let summary = activity
        .filter(|s| !s.is_empty() && !waiting && state == TaskState::Running)
        .unwrap_or(label)
        .to_owned();
    let model = model.map(model_label);
    view! {
        <span class="tree-detail" title=summary.clone()>{summary.clone()}</span>
        {model.map(|m|view!{<small class="tree-model" title=m.clone()>{m.clone()}</small>})}
        <i class=format!("tree-light {class}") title=label><span class="visually-hidden">{label}</span></i>
    }
}

#[component]
pub fn AgentTree(task: BrainTask, configure: Callback<BrainMember>) -> impl IntoView {
    let cockpit = use_cockpit();
    let count = task.members.len();
    let task_for_members = task.clone();
    view! {
        <div class="brain-counts"><h3>"Clusters"</h3><span>{count}</span></div>
        {move||cockpit.brain.agents.with(|a|a.error.clone()).map(|error|view!{<p class="error-box" role="alert">{error}</p>})}
        <ul class="brain-tree">
            {task.members.into_iter().enumerate().map(|(index,member)|{
                view!{<Member member=member task=task_for_members.clone() folder=task.folder.clone() configure=configure editor={index==0}/>}
            }).collect_view()}
        </ul>
    }
}

#[component]
fn Member(
    member: BrainMember,
    task: BrainTask,
    folder: String,
    editor: bool,
    configure: Callback<BrainMember>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let id = StoredValue::new(member.session_id.clone());
    let folder = StoredValue::new(member.folder.clone().unwrap_or(folder));
    let own_checkout = member.folder.is_some();
    let plans_first =
        member.agent == protocol::Agent::Claude && member.helper.is_none() && !member.options.plan;
    let can_edit = !member.options.plan && (editor || own_checkout);
    let base_folder = task.folder.clone();
    let show_checkout = member.folder.is_none();
    let member_for_configure = member.clone();
    let snapshot = Memo::new(move |_| {
        cockpit.brain.agents.with(|a| {
            a.value
                .as_ref()?
                .iter()
                .find(|s| id.with_value(|id| id == &s.session_id))
                .cloned()
        })
    });
    let current = move || {
        !cockpit.brain.planning.get()
            && cockpit
                .route
                .with(|r| r.session.as_ref() == Some(&id.get_value()))
    };
    let open = move |stack: Vec<TaskInfo>| {
        cockpit.brain.planning.set(false);
        cockpit.sidebar_open.set(false);
        cockpit.changes.close();
        cockpit.navigate(folder.get_value(), Some(id.get_value()), false);
        cockpit
            .brain
            .open_child
            .set((!stack.is_empty()).then(|| (id.get_value(), stack)));
    };
    let show = RwSignal::new(true);
    let name = member.name.clone();
    let model = member
        .options
        .model
        .clone()
        .or_else(|| Some("Default".into()));
    let branch = move || {
        cockpit.folders.with(|f| {
            f.value
                .iter()
                .flatten()
                .find(|f| f.name == folder.get_value())
                .and_then(|f| f.git_branch.clone())
        })
    };
    let info = move || {
        let active = cockpit.brain.active_cards.with(|cards| {
            cards
                .iter()
                .find(|(key, _)| key == &id.get_value())
                .map(|(_, text)| text.clone())
        });
        snapshot.with(|row| {
            let row = row.as_ref();
            detail(
                if active.is_some() {
                    TaskState::Running
                } else {
                    row.map_or(TaskState::Unknown, |s| s.state)
                },
                row.is_some_and(|s| s.waiting),
                row.and_then(|s| s.model.as_deref()).or(model.as_deref()),
                active
                    .as_deref()
                    .or_else(|| row.and_then(|s| s.activity.as_deref())),
            )
        })
    };
    let child_rows = move || {
        snapshot.with(|row|{
        let Some(AgentSnapshot{children,..})=row else{return ().into_any()};
        let mut stack=Vec::new();
        order(children).into_iter().map(|(i,depth)|{
            let child=&children[i];
            stack.truncate(depth);
            stack.push(child.task.clone());
            let stack=stack.clone();
            let task=&child.task;
            let title=task.title.clone();
            let info=detail(task.state,child.waiting,task.model.as_deref(),task.activity.as_deref());
            view!{
                <li style:margin-left=format!("{}px", 8+depth.min(5)*12)>
                    <button class="brain-node" type="button" title=title.clone() on:click=move |_|open(stack.clone())>
                        <span class="tree-name">{title.clone()}</span>{info}
                    </button>
                </li>
            }
        }).collect_view().into_any()
    })
    };
    let label = format!("Configure {name}");
    let toggle = format!("Toggle {name}");
    let direct = format!("Open {name} chat");
    let lead = member.agent;
    let subagents = move || snapshot.with(|row| row.as_ref().map_or(0, |s| s.children.len()));
    let role_count = member.roles.len();
    view! {
        <li class="brain-cluster">
            <div class="cluster-title">
                <button type="button" class="brain-toggle" aria-expanded=move ||show.get().to_string()
                    aria-label=toggle.clone() title=name.clone() on:click=move |_|show.update(|open|*open = !*open)>
                    <Icon glyph=Glyph::Chevron/><b>{name.clone()}</b>
                </button>
                <button class="icon-button" type="button" title=label.clone() aria-label=label.clone()
                    on:click=move |_|configure.run(member_for_configure.clone())><Icon glyph=Glyph::Settings/></button>
                {show_checkout.then(||view!{<CheckoutForMember task=task.clone() member=member.clone()/>})}
            </div>
            <div hidden=move || !show.get()>
                <button type="button" class="brain-node brain-lead" class:is-current=current
                    aria-label=direct.clone() title=direct.clone() on:click=move |_|open(vec![])>
                    <span class="tree-name"><AgentMark agent=lead/>{agent_name(lead)}</span>
                    {info}
                </button>
                <div class="cluster-stats">
                    <span>{if can_edit {"Can edit"}else if plans_first {"Plans first"}else{"Plan only"}}</span>
                    {move ||branch().map(|b|view!{<span title=folder.get_value()><Icon glyph=Glyph::Branch/>{b}</span>})}
                    {own_checkout.then(||view!{<span>{folder.get_value()}</span>})}
                    {own_checkout.then(||view!{<button type="button" class="button is-quiet" on:click=move |_|{
                        cockpit.navigate(base_folder.clone(),None,false);
                        crate::left::show(cockpit,crate::left::Page::Git);
                    }>{"Review merge preview"}</button>})}
                    {move ||match subagents(){
                        0 if role_count>0=>Some(plural(role_count as u32,"role")),
                        0=>None,
                        count=>Some(plural(count as u32,"subagent"))
                    }.map(|text|view!{<span>{text}</span>})}
                </div>
                <ul>{child_rows}</ul>
            </div>
        </li>
    }
}

#[component]
fn CheckoutForMember(task: BrainTask, member: BrainMember) -> impl IntoView {
    let cockpit = use_cockpit();
    let dialog = NodeRef::<html::Dialog>::new();
    let open = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(String::new());
    let branch = RwSignal::new(format!(
        "brain/{}",
        member.name.to_ascii_lowercase().replace(' ', "-")
    ));
    let checkout = RwSignal::new(None::<NewSession>);
    let trusted = RwSignal::new(false);
    Effect::new(move || {
        if open.get()
            && let Some(d) = dialog.get()
        {
            let _ = d.show_modal();
        }
    });
    let close = move || {
        open.set(false);
        if let Some(d) = dialog.get_untracked() {
            d.close();
        }
    };
    let create = Callback::new(move |_: leptos::ev::MouseEvent| {
        if busy.get_untracked() {
            return;
        }
        let headline = branch.get_untracked().trim().to_string();
        if headline.is_empty() {
            return;
        }
        let settings = cockpit.settings.get_value();
        let folder = task.folder.clone();
        let agent = member.agent;
        busy.set(true);
        error.set(String::new());
        spawn_local(async move {
            let encoded = crate::route::encode(&folder);
            let path = format!("/api/folders/{encoded}/changes");
            let result = api::exchange::<Changes>(&settings, "GET", &path, None, 60_000).await;
            let result = match result {
                Ok(changes) => match (changes.branch, changes.head) {
                    (Some(branch), Some(head)) => {
                        let request = WorktreeRequest {
                            branch,
                            head,
                            action: WorktreeAction::Create {
                                name: headline,
                                agent,
                            },
                        };
                        api::exchange::<Option<NewSession>>(
                            &settings,
                            "POST",
                            &format!("{path}/worktrees"),
                            serde_json::to_string(&request).ok(),
                            330_000,
                        )
                        .await
                    }
                    _ => Err(api::Failure::Refused(
                        "Switch to a branch with a commit before creating a checkout.".into(),
                    )),
                },
                Err(e) => Err(e),
            };
            busy.set(false);
            match result {
                Ok(Some(chat)) => {
                    checkout.set(Some(chat));
                    cockpit.refresh_folders();
                }
                Ok(None) => {
                    error.set("The worktree backend did not return a checkout chat.".into())
                }
                Err(e) => error.set(e.message()),
            }
        });
    });
    let trust = Callback::new(move |_: leptos::ev::MouseEvent| {
        let Some(chat) = checkout.get_untracked() else {
            return;
        };
        let settings = cockpit.settings.get_value();
        let folder = chat.folder.clone();
        busy.set(true);
        error.set(String::new());
        spawn_local(async move {
            match api::trust(&settings, &folder).await {
                Ok(info) => {
                    cockpit.folders.try_update(|folders| {
                        if let Some(row) = folders
                            .value
                            .iter_mut()
                            .flatten()
                            .find(|row| row.name == info.name)
                        {
                            *row = info;
                        }
                    });
                    cockpit.refresh_folders();
                    trusted.set(true);
                }
                Err(e) => error.set(e.message()),
            }
            busy.set(false);
        });
    });
    let assign = Callback::new(move |_: leptos::ev::MouseEvent| {
        let Some(chat) = checkout.get_untracked() else {
            return;
        };
        let wanted = BrainAction::AssignCheckout {
            id: task.id.clone(),
            session_id: member.session_id.clone(),
            checkout_session_id: chat.session_id,
            folder: chat.folder,
        };
        let settings = cockpit.settings.get_value();
        busy.set(true);
        error.set(String::new());
        spawn_local(async move {
            match api::exchange::<BrainTask>(
                &settings,
                "POST",
                "/api/brain",
                serde_json::to_string(&wanted).ok(),
                60_000,
            )
            .await
            {
                Ok(saved) => {
                    cockpit.brain.saved(saved);
                    busy.set(false);
                    close();
                }
                Err(e) => {
                    busy.set(false);
                    error.set(e.message());
                }
            }
        });
    });
    view! {
        <button type="button" class="icon-button" title=format!("Create a dedicated checkout for {}",member.name)
            aria-label=format!("Create a dedicated checkout for {}",member.name) on:click=move |_|{open.set(true);checkout.set(None);trusted.set(false);error.set(String::new());}>
            <Icon glyph=Glyph::Branch/>
        </button>
        <dialog class="dialog brain-dialog" node_ref=dialog aria-label="Dedicated checkout" on:close=move |_|open.set(false)>
            <div class="dialog-head"><h2>"Dedicated checkout for "{member.name}</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_|close()><Icon glyph=Glyph::Close/></button>
            </div>
            <div class="brain-fields">
                <Show when=move||checkout.with(Option::is_none)>
                    <p class="muted">"Create a managed worktree and chat for this lead. It starts from the current commit; uncommitted files stay in the project checkout."</p>
                    <label>"Branch name"<input bind:value=branch maxlength="80" /></label>
                    <button type="button" class="button is-primary" disabled=move||busy.get() on:click=move |event|create.run(event)>{move||if busy.get(){"Creating…"}else{"Create checkout"}}</button>
                </Show>
                {move||checkout.get().map(|chat|view!{
                    <p class="muted">"Checkout created: "{chat.folder}</p>
                    <Show when=move||!trusted.get()>
                        <p>"Trust this exact folder before assigning it. Cockpit never trusts a new checkout automatically."</p>
                        <button type="button" class="button is-primary" disabled=busy on:click=move |event|trust.run(event)>"Trust this checkout"</button>
                    </Show>
                    <Show when=move||trusted.get()>
                        <button type="button" class="button is-primary" disabled=busy on:click=move |event|assign.run(event)>"Assign checkout to this lead"</button>
                    </Show>
                })}
                <Show when=move||!error.with(String::is_empty)><p class="error-box" role="alert">{error}</p></Show>
                <button type="button" class="button" disabled=busy on:click=move |_|close()>"Close"</button>
            </div>
        </dialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn child(key: &str, parent: Option<&str>) -> AgentChild {
        AgentChild {
            parent: parent.map(str::to_owned),
            waiting: false,
            task: TaskInfo {
                key: key.into(),
                title: key.into(),
                kind: protocol::TaskKind::Agent,
                agent_type: None,
                model: None,
                state: TaskState::Running,
                background: false,
                activity: None,
                tool_count: 0,
                started_at_ms: None,
                ended_at_ms: None,
            },
        }
    }

    #[test]
    fn late_parents_and_missing_ancestors() {
        let rows = [
            child("reader", Some("scout")),
            child("scout", Some("lead")),
            child("lead", None),
            child("orphan", Some("gone")),
            child("review", Some("lead")),
        ];
        assert_eq!(order(&rows), [(2, 0), (1, 1), (0, 2), (4, 1), (3, 0)]);
        assert_eq!(
            order(&[child("a", Some("b")), child("b", Some("a"))]),
            [(0, 0), (1, 1)]
        );
        assert_eq!(status(TaskState::Running, true).1, "Waiting for you");
    }
}
