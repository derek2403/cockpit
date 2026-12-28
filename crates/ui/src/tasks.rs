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

/// Whether Claude can pass a message on to it.
pub fn takes_messages(task: &TaskInfo) -> bool {
    // Until the task has reported, its card has no key.
    task.kind == TaskKind::Agent && task.state == TaskState::Running && !task.key.is_empty()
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
            && side.read(|chat| {
                Some(
                    !chat.codex.try_get()?
                        && chat.running.try_get()?
                        && !chat.elsewhere.try_get()?,
                )
            }) == Some(true)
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

/// A refusal belongs beside the button that was pressed.
#[component]
pub fn StopTask(task: Signal<TaskInfo>) -> impl IntoView {
    use crate::api;
    use wasm_bindgen_futures::spawn_local;
    let cockpit = use_cockpit();
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let stop = move |_| {
        let Some(session) = cockpit.route.get_untracked().session else {
            return;
        };
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        let path = format!("/api/sessions/{session}/tasks/stop");
        let key = task.with_untracked(|t| t.key.clone());
        let settings = cockpit.settings.get_value();
        spawn_local(async move {
            let result = api::exchange::<()>(
                &settings,
                "POST",
                &path,
                serde_json::to_string(&key).ok(),
                api::REQUEST_TIMEOUT_MS,
            )
            .await;
            busy.try_set(false);
            if let Err(failure) = result {
                error.try_set(Some(failure.message()));
            }
        });
    };
    view! {
        <button type="button" class="more task-stop" disabled=busy on:click=stop>
            {move || if busy.get() { "Stopping…" } else { "Stop" }}
            <span class="visually-hidden">" " {move || task.with(|task| task.title.clone())}</span>
        </button>
        {move || error.get().map(|message| view! { <span role="alert">{message}</span> })}
    }
}

/// One task in the panel.
#[component]
pub fn TaskRow(
    depth: usize,
    #[prop(into)] task: Signal<TaskInfo>,
    can_stop: Signal<bool>,
) -> impl IntoView {
    let state = move || mark(task.with(|task| task.state));
    let activity = move || {
        task.with(|task| {
            let activity = task.activity.clone();
            activity.filter(|_| task.state == TaskState::Running)
        })
    };
    view! {
        <li class="task" class:nested=depth!=0 style:margin-left=format!("{}px",depth.min(4)*12)>
            <i class=move || format!("dot {}", state().0) aria-hidden="true"></i>
            <span class="task-title" title=move || task.with(|task| task.title.clone())>
                {move || task.with(|task| task.title.clone())}
            </span>
            <TaskTime task=task />
            <span class="visually-hidden">{move || state().1}</span>
            <span class="task-facts">{move || task.with(facts)}</span>
            {move || activity().map(|text| view! { <span class="task-now" title=text.clone()>{text.clone()}</span> })}
            <div class="task-actions">
                <crate::child::OpenChild task=task />
                <MessageButton task=task />
                <Show when=move || can_stop.get()>
                    <StopTask task=task />
                </Show>
            </div>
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
    fn fact_line() {
        let agent = task("a", TaskKind::Agent, TaskState::Running, 0, None);
        assert_eq!(facts(&agent), "Explore \u{b7} 2 tools");
    }
}
