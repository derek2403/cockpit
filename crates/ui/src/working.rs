//! What is at work in the chat right now. Whatever has ended is not in here.

use leptos::prelude::*;
use protocol::{TaskInfo, TaskKind, WorkingTask};

use crate::format::plural;
use crate::panel::use_side;
use crate::tasks::{TaskRow, TaskTime};

/// How many subagents are at work. A workflow counts as the agents in it.
fn agent_count(tasks: &[WorkingTask]) -> usize {
    let count = |at_work: &WorkingTask| match at_work.task.kind {
        TaskKind::Agent => 1,
        TaskKind::Workflow => at_work.agents.len(),
        TaskKind::Command | TaskKind::Other => 0,
    };
    tasks.iter().map(count).sum()
}

fn is_command(at_work: &WorkingTask) -> bool {
    matches!(at_work.task.kind, TaskKind::Command | TaskKind::Other)
}

/// `3 subagents running`, or `2 subagents, 1 command running`; empty without any.
pub fn headline(tasks: &[WorkingTask]) -> String {
    let commands = tasks.iter().filter(|task| is_command(task)).count();
    let counts = [(agent_count(tasks), "subagent"), (commands, "command")];
    let parts = counts.iter().filter(|(count, _)| *count > 0);
    let parts = parts.map(|(count, noun)| plural(*count as u32, noun));
    let parts = parts.collect::<Vec<_>>().join(", ");
    if parts.is_empty() {
        parts
    } else {
        parts + " running"
    }
}

/// The same for the heading of the list: `3 running`, or `1 running, 2 commands`.
pub fn at_work(tasks: &[WorkingTask]) -> String {
    let (agents, commands) = (
        agent_count(tasks),
        tasks.iter().filter(|task| is_command(task)).count(),
    );
    let commands = (commands > 0).then(|| plural(commands as u32, "command"));
    let agents = (agents > 0).then(|| format!("{agents} running"));
    let parts: Vec<_> = agents.into_iter().chain(commands).collect();
    if parts.is_empty() {
        "None working".into()
    } else {
        parts.join(", ")
    }
}

/// Codex leaves links in the transcript. Only Claude needs the earlier list.
pub fn show_section(codex: bool, active: &[WorkingTask], known: &[TaskInfo]) -> bool {
    !active.is_empty() || (!codex && known.iter().any(|t| t.kind == TaskKind::Agent))
}

#[component]
pub fn Working() -> impl IntoView {
    let side = use_side();
    let tasks = Memo::new(move |_| side.read(|chat| chat.working.try_get()).unwrap_or_default());
    let split = move |commands: bool| {
        Memo::new(move |_| {
            let mut tasks = tasks.get();
            tasks.retain(|task| is_command(task) == commands);
            tasks
        })
    };
    let (agents, commands) = (split(false), split(true));
    let earlier = move || {
        // Codex keeps a link on the conversation item itself.
        let mut known = side
            .read(|chat| {
                if chat.codex.try_get()? {
                    return None;
                }
                chat.tasks.try_get()
            })
            .unwrap_or_default();
        tasks.with(|open| {
            known.retain(|task| {
                task.kind == TaskKind::Agent && !open.iter().any(|t| t.task.key == task.key)
            })
        });
        (!known.is_empty()).then(|| {
            view! {
                <h3>"Earlier subagents"</h3>
                <ul class="tasks">
                {known.into_iter().map(|task|{
                    let title=task.title.clone();
                    view!{<li class="task"><span></span><span class="task-title">{title}</span>
                        <crate::child::OpenChild task=Signal::stored(task)/>
                    </li>}
                }).collect_view()}
                </ul>
            }
        })
    };
    view! {
        <Show when=move || agents.with(|agents| !agents.is_empty())>
            <Rows tasks=agents />
        </Show>
        <Show when=move || commands.with(|commands| !commands.is_empty())>
            <h3>"Commands"</h3>
            <Rows tasks=commands />
        </Show>
        {earlier}
    }
}

#[component]
fn Rows(#[prop(into)] tasks: Signal<Vec<WorkingTask>>) -> impl IntoView {
    let cockpit = crate::state::use_cockpit();
    let keys = move || {
        let session = cockpit.route.with(|r| r.session.clone());
        let children = tasks.with(|all| {
            cockpit.brain.agents.with(|a| {
                let tree = a
                    .value
                    .iter()
                    .flatten()
                    .find(|s| Some(&s.session_id) == session.as_ref());
                all.iter()
                    .map(|w| protocol::AgentChild {
                        task: w.task.clone(),
                        waiting: false,
                        parent: tree
                            .and_then(|t| t.children.iter().find(|c| c.task.key == w.task.key))
                            .and_then(|c| c.parent.clone()),
                    })
                    .collect::<Vec<_>>()
            })
        });
        crate::brain_tree::order(&children)
            .into_iter()
            .map(|(idx, depth)| (children[idx].task.key.clone(), depth))
            .collect::<Vec<_>>()
    };
    view! {
        <ul class="tasks">
            <For each=keys key=Clone::clone let:row>
                {
                    let (key,depth)=row;
                    // A row is still there for a moment when its task has gone.
                    let at_work = Memo::new(move |last: Option<&Option<WorkingTask>>| {
                        let found = tasks.with(|all| all.iter().find(|t| t.task.key == key).cloned());
                        found.or_else(|| last.cloned().flatten())
                    });
                    at_work.get_untracked().map(|first| {
                        let is_workflow = first.task.kind == TaskKind::Workflow;
                        let at_work = Signal::derive(move || at_work.get().unwrap_or_else(|| first.clone()));
                        let task = Signal::derive(move || at_work.with(|at_work| at_work.task.clone()));
                        if is_workflow {
                            view! { <Workflow task=task agents=Signal::derive(move || at_work.with(agents_of)) /> }.into_any()
                        } else {
                            view! { <TaskRow depth=depth task=task can_stop=Signal::derive(move || at_work.with(|work| work.can_stop)) /> }.into_any()
                        }
                    })
                }
            </For>
        </ul>
    }
}

fn agents_of(workflow: &WorkingTask) -> Vec<WorkingTask> {
    let agents = workflow.agents.iter().cloned();
    let alone = |task| WorkingTask {
        can_stop: false,
        task,
        agents: Vec::new(),
    };
    agents.map(alone).collect()
}

/// The title of a workflow, with the agents that are at work in it.
#[component]
fn Workflow(task: Signal<TaskInfo>, agents: Signal<Vec<WorkingTask>>) -> impl IntoView {
    let title = move || task.with(|task| task.title.clone());
    view! {
        <li class="workflow">
            <div class="workflow-head">
                <span class="workflow-title" title=title>{title}</span>
                <TaskTime task=task />
            </div>
            // Rows within rows: without a type of its own this view would contain itself.
            {view! { <Rows tasks=agents /> }.into_any()}
        </li>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::TaskState;

    fn task(kind: TaskKind, agents: usize) -> WorkingTask {
        let info = |kind| TaskInfo {
            key: String::new(),
            kind,
            title: String::new(),
            agent_type: None,
            model: None,
            state: TaskState::Running,
            background: true,
            activity: None,
            tool_count: 0,
            started_at_ms: None,
            ended_at_ms: None,
        };
        WorkingTask {
            can_stop: false,
            task: info(kind),
            agents: (0..agents).map(|_| info(TaskKind::Other)).collect(),
        }
    }

    #[test]
    fn codex_section_empties_even_when_history_keeps_the_agent() {
        let active = [task(TaskKind::Agent, 0)];
        let mut known = [active[0].task.clone()];
        assert!(!show_section(true, &[], &[]));
        assert!(show_section(true, &active, &[]));
        assert!(show_section(true, &active, &known));
        for state in [TaskState::Unknown, TaskState::Completed, TaskState::Stopped] {
            known[0].state = state;
            assert!(!show_section(true, &[], &known));
            assert!(show_section(false, &[], &known));
        }
    }

    #[test]
    fn workflows_count_as_their_agents() {
        let agent = task(TaskKind::Agent, 0);
        let command = task(TaskKind::Command, 0);
        assert_eq!(headline(&[]), "");
        assert_eq!(at_work(&[]), "None working");
        assert_eq!(at_work(&[task(TaskKind::Workflow, 2)]), "2 running");
        assert_eq!(
            at_work(&[task(TaskKind::Agent, 0), task(TaskKind::Command, 0)]),
            "1 running, 1 command"
        );
        assert_eq!(headline(&[task(TaskKind::Workflow, 0)]), "");
        assert_eq!(
            headline(&[
                task(TaskKind::Workflow, 2),
                task(TaskKind::Workflow, 1),
                agent.clone()
            ]),
            "4 subagents running"
        );
        assert_eq!(
            headline(&[agent, command.clone()]),
            "1 subagent, 1 command running"
        );
        assert_eq!(
            headline(&[command, task(TaskKind::Other, 0)]),
            "2 commands running"
        );
    }
}
