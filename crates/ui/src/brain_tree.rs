//! One row per native chat or agent. Opening a descendant goes through the
//! normal chat socket and uses the existing child view for delivery and Stop.
use crate::{
    agent::{AgentMark, agent_name},
    format::{model_label, plural},
    icons::{Glyph, Icon},
    state::use_cockpit,
};
use leptos::prelude::*;
use protocol::{AgentChild, AgentSnapshot, BrainMember, BrainTask, TaskInfo, TaskState};
use std::collections::{HashMap, HashSet};

/// Put children below their parent even if the CLI reported them out of order.
/// If a parent is missing (e.g. evicted), keep the remaining branch reachable.
fn order(children: &[AgentChild]) -> Vec<(usize, usize)> {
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
    view! {
        <div class="brain-counts"><h3>"Clusters"</h3><span>{count}</span></div>
        {move||cockpit.brain.agents.with(|a|a.error.clone()).map(|error|view!{<p class="error-box" role="alert">{error}</p>})}
        <ul class="brain-tree">
            {task.members.into_iter().enumerate().map(|(index,member)|{
                view!{<Member member=member folder=task.folder.clone() configure=configure editor={index==0}/>}
            }).collect_view()}
        </ul>
    }
}

#[component]
fn Member(
    member: BrainMember,
    folder: String,
    editor: bool,
    configure: Callback<BrainMember>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let id = StoredValue::new(member.session_id.clone());
    let folder = StoredValue::new(folder);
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
    let model = member.options.model.clone();
    let info = move || {
        snapshot.with(|row| {
            let row = row.as_ref();
            detail(
                row.map_or(TaskState::Unknown, |s| s.state),
                row.is_some_and(|s| s.waiting),
                row.and_then(|s| s.model.as_deref()).or(model.as_deref()),
                row.and_then(|s| s.activity.as_deref()),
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
                    on:click=move |_|configure.run(member.clone())><Icon glyph=Glyph::Settings/></button>
            </div>
            <div hidden=move || !show.get()>
                <button type="button" class="brain-node brain-lead" class:is-current=current
                    aria-label=direct.clone() title=direct.clone() on:click=move |_|open(vec![])>
                    <span class="tree-name"><AgentMark agent=lead/>{agent_name(lead)}</span>
                    {info}
                </button>
                <div class="cluster-stats">
                    <span>{if editor {"Can edit"}else{"Plan only"}}</span>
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
