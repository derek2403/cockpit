//! Follows the subagents, workflows and background commands of a run.

use std::{collections::HashSet, time::Duration};

use protocol::{Asker, ChatEvent, TaskInfo, TaskKind, TaskState};
use serde::Deserialize;
use tokio::time::Instant;

use crate::transcript::{OpenTask, ToolUseResult, end_state, short};

/// Progress of a task is sent at most this often. Starts and ends go out at once.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);

/// A `system` line whose subtype starts with `task_`.
#[derive(Debug, Deserialize)]
pub struct Report {
    subtype: String,
    task_id: String,
    tool_use_id: Option<String>,
    task_type: Option<String>,
    /// The subagent that started this one.
    parent_task_id: Option<String>,
    /// So does a command of a subagent say it.
    owned_by_subagent: Option<bool>,
    description: Option<String>,
    workflow_name: Option<String>,
    subagent_type: Option<String>,
    is_backgrounded: Option<bool>,
    /// Housekeeping that the CLI asks not to show.
    skip_transcript: Option<bool>,
    ambient: Option<bool>,
    status: Option<String>,
    summary: Option<String>,
    usage: Option<Usage>,
    patch: Option<Patch>,
}

#[derive(Debug, Deserialize)]
struct Usage {
    tool_uses: Option<u32>,
    duration_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct Patch {
    status: Option<String>,
    description: Option<String>,
    end_time: Option<u64>,
    is_backgrounded: Option<bool>,
}

struct Task {
    id: String,
    info: TaskInfo,
    /// A subagent in the CLI itself, which can get messages.
    is_local_agent: bool,
    /// Started by another subagent.
    nested: bool,
    parent_id: Option<String>,
    /// Of a workflow, once known.
    run_id: Option<String>,
    /// A command that Claude waits for is just a tool call, until it moves to the
    /// background.
    hidden: bool,
    /// Tool calls seen in the stream; the CLI's own count may be ahead or missing.
    tools_seen: u32,
    sent: Option<(TaskInfo, Instant)>,
}

impl Task {
    fn is_running(&self) -> bool {
        self.info.state == TaskState::Running
    }

    fn end(&mut self, state: TaskState, at: u64) {
        if self.is_running() {
            self.info.state = state;
            self.info.activity = None;
            self.info.ended_at_ms = Some(at);
        }
    }

    /// When the current state may be sent; `None` if there is nothing new.
    fn due(&self) -> Option<Instant> {
        let (sent, at) = self.sent.as_ref()?;
        (!self.hidden && *sent != self.info).then(|| *at + PROGRESS_INTERVAL)
    }

    fn event(&mut self, now: Instant) -> Option<ChatEvent> {
        let known = self
            .sent
            .as_ref()
            .is_some_and(|(sent, _)| *sent == self.info);
        if self.hidden || known {
            return None;
        }
        self.sent = Some((self.info.clone(), now));
        Some(ChatEvent::Task {
            task: self.info.clone(),
        })
    }

    fn event_if_due(&mut self, now: Instant) -> Option<ChatEvent> {
        self.due().filter(|&due| due <= now)?;
        self.event(now)
    }
}

#[derive(Default)]
pub struct Tasks {
    tasks: Vec<Task>,
    /// Tool calls that watch something. The CLI runs them as shell commands.
    monitors: HashSet<String>,
    has_news: bool,
}

impl Tasks {
    /// `now_ms` is the wall clock and `now` the same moment for measuring intervals.
    pub fn report(&mut self, report: Report, now_ms: u64, now: Instant) -> Vec<ChatEvent> {
        if report.ambient == Some(true) || report.skip_transcript == Some(true) {
            return Vec::new();
        }
        self.has_news = true;
        if report.subtype == "task_started" {
            return self.started(report, now_ms, now).into_iter().collect();
        }
        let Some(at) = self.tasks.iter().position(|t| t.id == report.task_id) else {
            // Such as one that a previous process left behind.
            let ended = report.subtype == "task_notification";
            let text = report.summary.filter(|s| ended && !s.trim().is_empty());
            let notice = text.map(|text| ChatEvent::Notice { text: short(&text) });
            return notice.into_iter().collect();
        };
        let task = &mut self.tasks[at];
        let mut urgent = false;
        let mut notice = None;
        if let Some(usage) = &report.usage {
            let count = usage.tool_uses.unwrap_or(0);
            task.info.tool_count = task.info.tool_count.max(count);
        }
        match report.subtype.as_str() {
            "task_progress" if task.is_running() => {
                let news = |text: Option<String>| {
                    text.map(|t| short(&t))
                        .filter(|t| !t.is_empty() && *t != task.info.title)
                };
                let activity = news(report.description).or_else(|| news(report.summary));
                task.info.activity = activity.or(task.info.activity.take());
            }
            "task_updated" => {
                let Some(patch) = report.patch else {
                    return Vec::new();
                };
                if let Some(background) = patch.is_backgrounded {
                    urgent = task.info.background != background;
                    task.info.background = background;
                    task.hidden &= !background;
                }
                if let Some(title) = patch.description.filter(|d| !d.trim().is_empty()) {
                    task.info.title = short(&title);
                }
                if let Some(state) = patch.status.as_deref().and_then(end_state) {
                    task.end(state, patch.end_time.unwrap_or(now_ms));
                    urgent = true;
                }
            }
            "task_notification" => {
                let state = report.status.as_deref().and_then(end_state);
                task.end(state.unwrap_or(TaskState::Unknown), now_ms);
                urgent = true;
                if task.info.background && !task.hidden {
                    notice = Some(ended_notice(&task.info));
                }
            }
            _ => {}
        }
        let event = if urgent {
            task.event(now)
        } else {
            task.event_if_due(now)
        };
        if task.hidden && !task.is_running() {
            self.tasks.remove(at);
        }
        event.into_iter().chain(notice).collect()
    }

    fn started(&mut self, report: Report, now_ms: u64, now: Instant) -> Option<ChatEvent> {
        let kind = match report.task_type.as_deref() {
            Some("local_agent" | "remote_agent" | "in_process_teammate") => TaskKind::Agent,
            Some("local_workflow") => TaskKind::Workflow,
            Some("local_bash") => {
                let call = report.tool_use_id.as_ref();
                if call.is_some_and(|id| self.monitors.contains(id)) {
                    TaskKind::Other
                } else {
                    TaskKind::Command
                }
            }
            // Memory upkeep and the like.
            Some("dream" | "auto_mode_scan" | "local_memory_import") => return None,
            _ => TaskKind::Other,
        };
        let background = report.is_backgrounded.unwrap_or(kind != TaskKind::Agent);
        let title = [report.description, report.workflow_name]
            .into_iter()
            .flatten()
            .map(|text| short(&text))
            .find(|text| !text.is_empty());
        let duration = report.usage.and_then(|u| u.duration_ms).unwrap_or(0);
        // The same id again means that it was resumed.
        self.tasks.retain(|t| t.id != report.task_id);
        self.tasks.push(Task {
            info: TaskInfo {
                key: report.tool_use_id.unwrap_or_else(|| report.task_id.clone()),
                kind,
                title: title.unwrap_or_default(),
                agent_type: report.subagent_type,
                model: None,
                state: TaskState::Running,
                background,
                activity: None,
                tool_count: 0,
                started_at_ms: Some(now_ms.saturating_sub(duration)),
                ended_at_ms: None,
            },
            id: report.task_id,
            is_local_agent: report.task_type.as_deref() == Some("local_agent"),
            nested: report.parent_task_id.is_some() || report.owned_by_subagent == Some(true),
            parent_id: report.parent_task_id,
            run_id: None,
            hidden: kind == TaskKind::Command && !background,
            tools_seen: 0,
            sent: None,
        });
        self.tasks.last_mut()?.event(now)
    }

    fn of_call(&mut self, tool_use_id: &str) -> Option<&mut Task> {
        self.tasks.iter_mut().rfind(|t| t.info.key == tool_use_id)
    }

    /// Whether something runs that Claude hears from by itself once it is done: subagents,
    /// workflows, and commands in the background.
    pub fn may_wake(&self) -> bool {
        self.tasks.iter().any(|t| {
            let is_command = t.info.kind == TaskKind::Command && t.info.background;
            let is_agent = t.is_local_agent || t.info.kind == TaskKind::Workflow;
            t.is_running() && (is_agent || is_command)
        })
    }

    /// Whether one of these tool calls still runs.
    pub fn runs_any(&self, calls: &HashSet<String>) -> bool {
        let is_one = |t: &Task| t.is_running() && calls.contains(&t.info.key);
        self.tasks.iter().any(is_one)
    }

    /// Whether anything runs that the user gets to see as a task.
    pub fn has_any(&self) -> bool {
        self.tasks.iter().any(|t| t.is_running() && !t.hidden)
    }

    /// The id and title of the subagent `key`, if it runs and can get messages.
    pub fn running_agent(&self, key: &str) -> Option<(&str, &str)> {
        let task = self.tasks.iter().rfind(|t| t.info.key == key)?;
        (task.is_running() && task.is_local_agent)
            .then_some((task.id.as_str(), task.info.title.as_str()))
    }

    /// Claude identifies a parent by task id. The UI addresses it by tool call key.
    pub fn ancestry(&self, key: &str) -> Option<(&str, Option<&str>)> {
        let child = self.tasks.iter().rfind(|t| t.info.key == key)?;
        let parent = child.parent_id.as_deref().and_then(|id| {
            self.tasks
                .iter()
                .rfind(|t| t.id == id)
                .map(|t| t.info.key.as_str())
        });
        Some((&child.id, parent))
    }

    /// The subagent with this id, as far as known.
    pub fn agent(&self, id: &str) -> Asker {
        let task = self.tasks.iter().rfind(|t| t.id == id);
        Asker {
            key: task.map(|t| t.info.key.clone()),
            title: task.map(|t| t.info.title.clone()).unwrap_or_default(),
            agent_type: task.and_then(|t| t.info.agent_type.clone()),
        }
    }

    fn awaited(&self) -> impl Iterator<Item = &Task> {
        let awaited = |t: &&Task| t.is_running() && !t.nested && !t.info.background;
        self.tasks.iter().filter(awaited)
    }

    /// The tool calls of subagents that Claude itself waits for.
    pub fn awaited_agents(&self) -> impl Iterator<Item = &str> {
        let agents = self.awaited().filter(|t| t.is_local_agent);
        agents.map(|t| t.info.key.as_str())
    }

    /// Those and the commands that it waits for.
    pub fn awaited_calls(&self) -> impl Iterator<Item = &str> {
        self.awaited().map(|t| t.info.key.as_str())
    }

    /// Claude itself, or the subagent of the call `parent`, uses a tool.
    pub fn tool_used(&mut self, id: &str, name: &str, parent: Option<&str>) {
        if name == "Monitor" {
            self.monitors.insert(id.to_owned());
        }
        if let Some(task) = parent.and_then(|parent| self.of_call(parent)) {
            task.tools_seen += 1;
            task.info.tool_count = task.info.tool_count.max(task.tools_seen);
            self.has_news = true;
        }
    }

    /// The subagent of the call `parent` answered with this model.
    pub fn model_used(&mut self, parent: &str, model: &str) {
        if let Some(task) = self.of_call(parent)
            && task.info.model.as_deref() != Some(model)
        {
            task.info.model = Some(model.to_owned());
            self.has_news = true;
        }
    }

    /// What the result of the call that started a task adds to it.
    pub fn result(
        &mut self,
        tool_use_id: &str,
        result: ToolUseResult,
        now_ms: u64,
        now: Instant,
    ) -> Option<ChatEvent> {
        self.has_news = true;
        let task = self.of_call(tool_use_id)?;
        let count = result.total_tool_use_count.unwrap_or(0) as u32;
        task.info.tool_count = task.info.tool_count.max(count);
        if result.is_finished_agent() {
            task.end(TaskState::Completed, now_ms);
        }
        task.run_id = result.run_id.or(task.run_id.take());
        task.info.agent_type = task.info.agent_type.take().or(result.agent_type);
        task.info.model = result.resolved_model.or(task.info.model.take());
        task.event(now)
    }

    /// The tasks that are running, if that may have changed since the last call.
    pub fn changed(&mut self) -> Option<Vec<OpenTask>> {
        std::mem::take(&mut self.has_news).then(|| {
            let running = self.tasks.iter().filter(|t| t.is_running() && !t.hidden);
            running
                .map(|task| OpenTask {
                    info: task.info.clone(),
                    id: Some(task.id.clone()),
                    run_id: task.run_id.clone(),
                })
                .collect()
        })
    }

    /// When [`Self::due`] has something next.
    pub fn next_due(&self) -> Option<Instant> {
        self.tasks.iter().filter_map(Task::due).min()
    }

    /// Progress that was held back and may be sent now.
    pub fn due(&mut self, now: Instant) -> Vec<ChatEvent> {
        self.tasks
            .iter_mut()
            .filter_map(|task| task.event_if_due(now))
            .collect()
    }

    /// The process is gone, and with it whatever was still running.
    pub fn finish(&mut self, aborted: bool, now_ms: u64, now: Instant) -> Vec<ChatEvent> {
        let state = if aborted {
            TaskState::Stopped
        } else {
            TaskState::Unknown
        };
        self.tasks
            .iter_mut()
            .filter_map(|task| {
                task.end(state, now_ms);
                task.event(now)
            })
            .collect()
    }
}

/// Worded as in the message that Claude gets, which the history shows.
fn ended_notice(task: &TaskInfo) -> ChatEvent {
    let kind = match task.kind {
        TaskKind::Agent => "Agent",
        TaskKind::Workflow => "Dynamic workflow",
        TaskKind::Command => "Background command",
        TaskKind::Other => "Task",
    };
    let end = match task.state {
        TaskState::Completed => "completed",
        TaskState::Failed => "failed",
        TaskState::Stopped => "was stopped",
        TaskState::Running | TaskState::Unknown => "ended",
    };
    ChatEvent::Notice {
        text: format!("{kind} \"{}\" {end}", task.title),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    struct Clock {
        tasks: Tasks,
        start: Instant,
        ms: u64,
    }

    impl Clock {
        fn new() -> Self {
            Self {
                tasks: Tasks::default(),
                start: Instant::now(),
                ms: 0,
            }
        }

        fn now(&self) -> Instant {
            self.start + Duration::from_millis(self.ms)
        }

        fn report(&mut self, at: u64, subtype: &str, mut fields: Value) -> Vec<ChatEvent> {
            self.ms = at;
            fields["subtype"] = subtype.into();
            fields["task_id"] = "a".into();
            let report = serde_json::from_value(fields).unwrap();
            self.tasks.report(report, 1000 + at, self.now())
        }

        fn start(&mut self, at: u64, kind: &str, background: bool) -> Vec<ChatEvent> {
            let fields = json!({"tool_use_id":"t","description":"Look","task_type":kind,
                "subagent_type":"Explore","is_backgrounded":background});
            self.report(at, "task_started", fields)
        }
    }

    fn only(events: Vec<ChatEvent>) -> TaskInfo {
        match &events[..] {
            [ChatEvent::Task { task }] => task.clone(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn progress_is_limited_but_the_last_word_is_kept() {
        let mut c = Clock::new();
        let started = only(c.start(0, "local_agent", false));
        assert_eq!(
            (started.key.as_str(), started.title.as_str()),
            ("t", "Look")
        );
        assert_eq!(started.started_at_ms, Some(1000));
        let mut sent = 0;
        for i in 1..=100 {
            let fields = json!({"description":format!("Step {i}"),"usage":{"tool_uses":i}});
            sent += c.report(i * 10, "task_progress", fields).len();
        }
        assert_eq!(sent, 2);
        // Whoever shows what is at work reads the state itself, without the limit.
        let open = c.tasks.changed().unwrap();
        assert_eq!(open[0].info.tool_count, 100);
        assert_eq!(open[0].id.as_deref(), Some("a"));
        assert_eq!(c.tasks.changed(), None);
        assert_eq!(c.tasks.next_due(), None);
        c.report(1010, "task_progress", json!({"description":"Last"}));
        assert_eq!(
            c.tasks.next_due(),
            Some(c.start + Duration::from_millis(1500))
        );
        assert!(c.tasks.due(c.now()).is_empty());
        c.ms = 1500;
        let task = only(c.tasks.due(c.now()));
        assert_eq!(
            (task.activity.as_deref(), task.tool_count),
            (Some("Last"), 100)
        );

        // The end does not wait, and nothing is said twice.
        let patch = json!({"patch":{"status":"completed","end_time":2520}});
        let task = only(c.report(1501, "task_updated", patch));
        assert_eq!(
            (task.state, task.ended_at_ms),
            (TaskState::Completed, Some(2520))
        );
        assert_eq!(task.activity, None);
        assert_eq!(c.tasks.changed(), Some(Vec::new()));
        let told = json!({"status":"completed","summary":"The whole report"});
        assert!(c.report(1502, "task_notification", told).is_empty());
        assert!(
            c.report(1503, "task_progress", json!({"description":"Late"}))
                .is_empty()
        );
        assert!(c.tasks.finish(true, 9, c.now()).is_empty());
    }

    #[test]
    fn commands_count_only_in_the_background() {
        let mut c = Clock::new();
        assert!(c.start(0, "local_bash", false).is_empty());
        assert!(
            c.report(1, "task_progress", json!({"description":"x"}))
                .is_empty()
        );
        let task = only(c.report(2, "task_updated", json!({"patch":{"is_backgrounded":true}})));
        assert_eq!((task.kind, task.background), (TaskKind::Command, true));
        let ended = c.report(
            3,
            "task_notification",
            json!({"status":"failed","summary":"x"}),
        );
        assert!(matches!(&ended[..], [
            ChatEvent::Task { task },
            ChatEvent::Notice { text },
        ] if task.state == TaskState::Failed && text == "Background command \"Look\" failed"));

        let mut c = Clock::new();
        c.start(0, "local_bash", false);
        assert!(
            c.report(1, "task_updated", json!({"patch":{"status":"completed"}}))
                .is_empty()
        );
        assert!(c.tasks.tasks.is_empty());
        assert!(c.start(2, "dream", true).is_empty());
        let ambient = json!({"task_type":"local_agent","ambient":true});
        assert!(c.report(3, "task_started", ambient).is_empty());
        c.tasks.tool_used("t", "Monitor", None);
        assert_eq!(only(c.start(4, "local_bash", true)).kind, TaskKind::Other);
    }

    #[test]
    fn subagent_lines_and_the_exit_complete_the_picture() {
        for (aborted, state) in [(true, TaskState::Stopped), (false, TaskState::Unknown)] {
            let mut c = Clock::new();
            c.start(0, "local_agent", true);
            c.tasks.tool_used("x", "Read", Some("t"));
            c.tasks.tool_used("y", "Read", Some("t"));
            c.tasks.model_used("t", "m");
            let task = only(c.tasks.finish(aborted, 5000, c.now()));
            assert_eq!((task.state, task.tool_count), (state, 2));
            assert_eq!(
                (task.model.as_deref(), task.ended_at_ms),
                (Some("m"), Some(5000))
            );
        }
    }
}
