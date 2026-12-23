//! Subagents, workflows and background commands, with how long they have been running.

use leptos::prelude::*;
use protocol::{TaskInfo, TaskKind, TaskState};

use crate::chat::Aim;
use crate::format::{elapsed, model_label, plural};
use crate::icons::{Glyph, Icon};
use crate::panel::use_side;
use crate::state::use_cockpit;

/// How long a task has been running, or how long it took.
pub fn run_time(task: &TaskInfo, now: impl FnOnce() -> u64) -> Option<u64> {
    let end = match task.ended_at_ms {
        Some(end) => end,
        None if task.state == TaskState::Running => now(),
        None => return None,
    };
    Some(end.saturating_sub(task.started_at_ms?))
}

/// Whether a task is listed. A command that Claude waits for is in the chat anyway.
fn is_listed(task: &TaskInfo) -> bool {
    task.kind != TaskKind::Command || task.background
}

pub fn is_running(task: &TaskInfo) -> bool {
    task.state == TaskState::Running && is_listed(task)
}

/// Whether Claude can pass a message on to it.
pub fn takes_messages(task: &TaskInfo) -> bool {
    // Until the task has reported, its card has no key.
    task.kind == TaskKind::Agent && task.state == TaskState::Running && !task.key.is_empty()
}

/// `3 subagents running`, or `2 subagents, 1 command running`; empty without any.
pub fn headline(tasks: &[TaskInfo]) -> String {
    let kinds = [
        (TaskKind::Agent, "subagent"),
        (TaskKind::Workflow, "workflow"),
        (TaskKind::Command, "command"),
        (TaskKind::Other, "task"),
    ];
    let parts = kinds.iter().filter_map(|(kind, noun)| {
        let of_kind = |task: &&TaskInfo| is_running(task) && task.kind == *kind;
        let count = tasks.iter().filter(of_kind).count();
        (count > 0).then(|| plural(count as u32, noun))
    });
    let parts = parts.collect::<Vec<_>>().join(", ");
    if parts.is_empty() {
        parts
    } else {
        parts + " running"
    }
}

/// What the panel lists: running ones in the order they started, then the latest others.
pub fn listed(tasks: &[TaskInfo]) -> (Vec<TaskInfo>, Vec<TaskInfo>) {
    let (running, mut ended): (Vec<_>, Vec<_>) = tasks
        .iter()
        .filter(|task| is_listed(task))
        .cloned()
        .partition(is_running);
    ended.reverse();
    (running, ended)
}

/// The facts below a title, such as `Explore · Opus 5.6 · 14 tools`.
pub fn facts(task: &TaskInfo) -> String {
    let kind = match task.kind {
        TaskKind::Workflow => Some("Workflow".to_owned()),
        TaskKind::Command => Some("Command".to_owned()),
        TaskKind::Agent | TaskKind::Other => task.agent_type.clone(),
    };
    let model = task.model.as_deref().map(model_label);
    let tools = (task.tool_count > 0).then(|| plural(task.tool_count, "tool"));
    let background =
        (task.background && task.kind != TaskKind::Command).then(|| "in the background".to_owned());
    [kind, model, tools, background]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" \u{b7} ")
}

/// The class of the dot, and the state in words.
pub fn mark(state: TaskState) -> (&'static str, &'static str) {
    match state {
        TaskState::Running => ("is-running", "running"),
        TaskState::Completed => ("is-ok", "done"),
        TaskState::Failed => ("is-error", "failed"),
        TaskState::Stopped => ("is-unknown", "stopped"),
        TaskState::Unknown => ("is-unknown", "no result"),
    }
}

/// How long a task has been running, ticking, or its total.
#[component]
pub fn TaskTime(#[prop(into)] task: Signal<TaskInfo>) -> impl IntoView {
    let cockpit = use_cockpit();
    view! {
        <span class="time">
            {move || task.with(|task| run_time(task, || cockpit.now.get()).map(elapsed))}
        </span>
    }
}

/// Turns the prompt box to a running subagent.
#[component]
pub fn MessageButton(#[prop(into)] task: Signal<TaskInfo>) -> impl IntoView {
    let side = use_side();
    let offered = Memo::new(move |_| {
        task.with(takes_messages)
            && side.read(|chat| Some(chat.running.try_get()? && !chat.elsewhere.try_get()?))
                == Some(true)
    });
    let aim = move |_| {
        let (key, title) = task.with_untracked(|task| (task.key.clone(), task.title.clone()));
        side.write_to(Aim { key, title });
    };
    view! {
        <Show when=move || offered.get()>
            <button
                type="button"
                class="more message"
                title="Write to this subagent. Claude passes it on at its next step."
                on:click=aim
            >
                <Icon glyph=Glyph::Send />
                "Message"
                <span class="visually-hidden">" " {move || task.with(|task| task.title.clone())}</span>
            </button>
        </Show>
    }
}

/// One task in the panel.
#[component]
pub fn TaskRow(#[prop(into)] task: Signal<TaskInfo>) -> impl IntoView {
    let state = move || mark(task.with(|task| task.state));
    let activity = move || {
        task.with(|task| {
            let activity = task.activity.clone();
            activity.filter(|_| task.state == TaskState::Running)
        })
    };
    view! {
        <li class="task">
            <i class=move || format!("dot {}", state().0) aria-hidden="true"></i>
            <span class="task-title" title=move || task.with(|task| task.title.clone())>
                {move || task.with(|task| task.title.clone())}
            </span>
            <TaskTime task=task />
            <span class="visually-hidden">{move || state().1}</span>
            <span class="task-facts">{move || task.with(facts)}</span>
            {move || activity().map(|text| view! { <span class="task-now" title=text.clone()>{text.clone()}</span> })}
            <MessageButton task=task />
        </li>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(key: &str, kind: TaskKind, state: TaskState, from: u64, to: Option<u64>) -> TaskInfo {
        TaskInfo {
            key: key.into(),
            kind,
            title: key.into(),
            agent_type: Some("Explore".into()),
            model: None,
            state,
            background: false,
            activity: None,
            tool_count: 2,
            started_at_ms: Some(from),
            ended_at_ms: to,
        }
    }

    #[test]
    fn times() {
        let running = task("a", TaskKind::Agent, TaskState::Running, 1_000, None);
        assert_eq!(run_time(&running, || 9_000), Some(8_000));
        // A device whose clock is behind the Mac's.
        assert_eq!(run_time(&running, || 500), Some(0));
        let ended = Some(4_000);
        let done = task("a", TaskKind::Agent, TaskState::Completed, 1_000, ended);
        assert_eq!(run_time(&done, || 9_000), Some(3_000));
        let lost = task("a", TaskKind::Agent, TaskState::Unknown, 1_000, None);
        assert_eq!(run_time(&lost, || 9_000), None);
    }

    #[test]
    fn running_ones_come_first_and_the_rest_latest_first() {
        let tasks = [
            task("old", TaskKind::Agent, TaskState::Completed, 0, Some(10)),
            task("a", TaskKind::Agent, TaskState::Running, 20, None),
            task("b", TaskKind::Agent, TaskState::Failed, 21, Some(30)),
            task("c", TaskKind::Workflow, TaskState::Running, 22, None),
            task("ls", TaskKind::Command, TaskState::Running, 31, None),
        ];
        let keys = |tasks: Vec<TaskInfo>| tasks.into_iter().map(|t| t.key).collect::<Vec<_>>();
        let (running, ended) = listed(&tasks);
        assert_eq!(keys(running), ["a", "c"]);
        assert_eq!(keys(ended), ["b", "old"]);
    }

    #[test]
    fn only_running_subagents_take_messages() {
        let mut agent = task("a", TaskKind::Agent, TaskState::Running, 0, None);
        assert!(takes_messages(&agent));
        agent.state = TaskState::Completed;
        assert!(!takes_messages(&agent));
        for (key, kind) in [("", TaskKind::Agent), ("w", TaskKind::Workflow)] {
            assert!(!takes_messages(&task(
                key,
                kind,
                TaskState::Running,
                0,
                None
            )));
        }
    }

    #[test]
    fn headlines() {
        let agent = task("a", TaskKind::Agent, TaskState::Running, 0, None);
        let mut command = task("c", TaskKind::Command, TaskState::Running, 0, None);
        assert_eq!(headline(&[]), "");
        assert_eq!(
            headline(&[agent.clone(), command.clone()]),
            "1 subagent running"
        );
        command.background = true;
        assert_eq!(
            headline(&[agent.clone(), command, agent]),
            "2 subagents, 1 command running"
        );
    }

    #[test]
    fn fact_line() {
        let agent = task("a", TaskKind::Agent, TaskState::Running, 0, None);
        assert_eq!(facts(&agent), "Explore \u{b7} 2 tools");
    }
}
