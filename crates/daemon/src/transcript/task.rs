//! Subagents, workflows and background commands, as saved in a transcript.

use std::{collections::HashMap, fmt};

use protocol::{HistoryBody, HistoryItem, TaskInfo, TaskKind, TaskState};
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;

use super::record::tag_body;

const MAX_TITLE: usize = 200;
const INTERRUPTED: &str = "[Request interrupted by user";

/// What the CLI notes about a tool result besides its text. Its shape depends on the tool,
/// so only plain values under known names are taken, and nothing else is copied.
#[derive(Debug, Default)]
pub struct ToolUseResult {
    status: Option<String>,
    description: Option<String>,
    summary: Option<String>,
    task_type: Option<String>,
    background_task_id: Option<String>,
    task_id: Option<String>,
    agent_id: Option<String>,
    /// The run of a workflow.
    pub run_id: Option<String>,
    /// The task that this call has stopped.
    pub stopped_task_id: Option<String>,
    /// The subagent that this call has set to work again.
    pub resumed_agent_id: Option<String>,
    pub agent_type: Option<String>,
    pub resolved_model: Option<String>,
    pub total_duration_ms: Option<u64>,
    pub total_tool_use_count: Option<u64>,
}

impl ToolUseResult {
    /// The final report of a subagent that Claude waited for.
    pub fn is_finished_agent(&self) -> bool {
        self.status.as_deref() == Some("completed") && self.total_duration_ms.is_some()
    }

    /// The CLI's own id of the task that the call has started.
    pub fn id(&self) -> Option<&str> {
        let ids = [&self.task_id, &self.agent_id, &self.background_task_id];
        ids.into_iter().flatten().next().map(String::as_str)
    }
}

impl<'de> Deserialize<'de> for ToolUseResult {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct ResultVisitor;

        impl<'de> Visitor<'de> for ResultVisitor {
            type Value = ToolUseResult;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a tool result of any shape")
            }

            fn visit_unit<E>(self) -> Result<ToolUseResult, E> {
                Ok(ToolUseResult::default())
            }

            fn visit_bool<E>(self, _: bool) -> Result<ToolUseResult, E> {
                Ok(ToolUseResult::default())
            }

            fn visit_u64<E>(self, _: u64) -> Result<ToolUseResult, E> {
                Ok(ToolUseResult::default())
            }

            fn visit_i64<E>(self, _: i64) -> Result<ToolUseResult, E> {
                Ok(ToolUseResult::default())
            }

            fn visit_f64<E>(self, _: f64) -> Result<ToolUseResult, E> {
                Ok(ToolUseResult::default())
            }

            fn visit_str<E>(self, _: &str) -> Result<ToolUseResult, E> {
                Ok(ToolUseResult::default())
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<ToolUseResult, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(ToolUseResult::default())
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ToolUseResult, A::Error> {
                let mut out = ToolUseResult::default();
                while let Some(key) = map.next_key::<Key>()? {
                    match key {
                        Key::Status => out.status = map.next_value::<Plain>()?.text(),
                        Key::Description => out.description = map.next_value::<Plain>()?.text(),
                        Key::Summary => out.summary = map.next_value::<Plain>()?.text(),
                        Key::TaskType => out.task_type = map.next_value::<Plain>()?.text(),
                        Key::BackgroundTaskId => {
                            out.background_task_id = map.next_value::<Plain>()?.text();
                        }
                        Key::TaskId => out.task_id = map.next_value::<Plain>()?.text(),
                        Key::AgentId => out.agent_id = map.next_value::<Plain>()?.text(),
                        Key::RunId => out.run_id = map.next_value::<Plain>()?.text(),
                        Key::StoppedTaskId => {
                            out.stopped_task_id = map.next_value::<Plain>()?.text();
                        }
                        Key::ResumedAgentId => {
                            out.resumed_agent_id = map.next_value::<Plain>()?.text();
                        }
                        Key::AgentType => out.agent_type = map.next_value::<Plain>()?.text(),
                        Key::ResolvedModel => {
                            out.resolved_model = map.next_value::<Plain>()?.text();
                        }
                        Key::TotalDurationMs => {
                            out.total_duration_ms = map.next_value::<Plain>()?.number();
                        }
                        Key::TotalToolUseCount => {
                            out.total_tool_use_count = map.next_value::<Plain>()?.number();
                        }
                        Key::Other => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(out)
            }
        }

        de.deserialize_any(ResultVisitor)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Key {
    Status,
    Description,
    Summary,
    TaskType,
    BackgroundTaskId,
    TaskId,
    AgentId,
    RunId,
    #[serde(rename = "task_id")]
    StoppedTaskId,
    ResumedAgentId,
    AgentType,
    ResolvedModel,
    TotalDurationMs,
    TotalToolUseCount,
    #[serde(other)]
    Other,
}

/// A string or a number; anything else is read past.
enum Plain {
    Text(String),
    Number(u64),
    Other,
}

impl Plain {
    fn text(self) -> Option<String> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    fn number(self) -> Option<u64> {
        match self {
            Self::Number(number) => Some(number),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for Plain {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct PlainVisitor;

        impl<'de> Visitor<'de> for PlainVisitor {
            type Value = Plain;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any value")
            }

            fn visit_str<E>(self, v: &str) -> Result<Plain, E> {
                Ok(Plain::Text(v.to_owned()))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Plain, E> {
                Ok(Plain::Number(v))
            }

            fn visit_i64<E>(self, _: i64) -> Result<Plain, E> {
                Ok(Plain::Other)
            }

            fn visit_f64<E>(self, v: f64) -> Result<Plain, E> {
                Ok(Plain::Number(v as u64))
            }

            fn visit_bool<E>(self, _: bool) -> Result<Plain, E> {
                Ok(Plain::Other)
            }

            fn visit_unit<E>(self) -> Result<Plain, E> {
                Ok(Plain::Other)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Plain, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Plain::Other)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Plain, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Plain::Other)
            }
        }

        de.deserialize_any(PlainVisitor)
    }
}

pub fn running(key: &str, kind: TaskKind, title: &str) -> TaskInfo {
    TaskInfo {
        key: key.to_owned(),
        kind,
        title: short(title),
        agent_type: None,
        model: None,
        state: TaskState::Running,
        background: kind != TaskKind::Agent,
        activity: None,
        tool_count: 0,
        started_at_ms: None,
        ended_at_ms: None,
    }
}

/// The first line of a text, cut to what fits in a list.
pub fn short(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default().trim_end();
    if line.len() <= MAX_TITLE {
        return line.to_owned();
    }
    let cut = &line[..line.floor_char_boundary(MAX_TITLE)];
    format!("{}…", cut.trim_end())
}

/// The task that a tool call starts, if it does.
pub fn started(id: &str, name: &str, input: &Value, at: Option<u64>) -> Option<TaskInfo> {
    let field = |key: &str| input.get(key)?.as_str().filter(|s| !s.trim().is_empty());
    // Claude sometimes sends the flag as a string.
    let background = input
        .get("run_in_background")
        .is_some_and(|v| v == true || v == "true");
    let mut task = match name {
        "Agent" | "Task" => {
            let title = field("description").unwrap_or("Subagent");
            TaskInfo {
                agent_type: field("subagent_type").map(short),
                background,
                ..running(id, TaskKind::Agent, title)
            }
        }
        // The CLI finds the description in the script and puts it into the result.
        "Workflow" => running(id, TaskKind::Workflow, "Dynamic workflow"),
        "Bash" | "PowerShell" if background => {
            running(id, TaskKind::Command, &command_title(input))
        }
        "Monitor" => running(
            id,
            TaskKind::Other,
            field("description").unwrap_or("Monitor"),
        ),
        _ => return None,
    };
    task.started_at_ms = at;
    Some(task)
}

pub fn command_title(input: &Value) -> String {
    ["description", "command"]
        .iter()
        .filter_map(|key| input.get(key)?.as_str())
        .find(|text| !text.trim().is_empty())
        .map_or_else(|| "Background command".to_owned(), short)
}

/// The task that the result of tool call `id` reports on. Its title is empty where the
/// result does not tell.
pub fn reported(id: &str, result: &ToolUseResult, at: Option<u64>) -> Option<TaskInfo> {
    let title = |text: &Option<String>| text.clone().unwrap_or_default();
    if result.background_task_id.is_some() {
        return Some(running(id, TaskKind::Command, ""));
    }
    if result.is_finished_agent() {
        return Some(TaskInfo {
            agent_type: result.agent_type.clone(),
            model: result.resolved_model.clone(),
            state: TaskState::Completed,
            tool_count: result.total_tool_use_count.unwrap_or(0) as u32,
            started_at_ms: at
                .zip(result.total_duration_ms)
                .map(|(end, took)| end.saturating_sub(took)),
            ended_at_ms: at,
            ..running(id, TaskKind::Agent, "")
        });
    }
    if result.status.as_deref() != Some("async_launched") {
        return None;
    }
    if result.task_type.as_deref() == Some("local_workflow") {
        return Some(running(id, TaskKind::Workflow, &title(&result.summary)));
    }
    Some(TaskInfo {
        agent_type: result.agent_type.clone(),
        model: result.resolved_model.clone(),
        background: true,
        ..running(id, TaskKind::Agent, &title(&result.description))
    })
}

/// The end of a background task, from the `<task-notification>` that tells Claude about it.
/// `None` for one that only reports an event, such as the output of a monitor.
pub fn notified(text: &str, at: Option<u64>) -> Option<TaskInfo> {
    // The result, which may contain anything, comes after these and before the usage.
    let head = text.split_once("<result>").map_or(text, |(head, _)| head);
    let tag = |name| tag_body(head, name).map(str::trim);
    let state = end_state(tag("status")?)?;
    let key = tag("tool-use-id").or_else(|| tag("task-id"))?;
    let summary = tag("summary").unwrap_or_default();
    let kind = if summary.starts_with("Agent ") {
        TaskKind::Agent
    } else if summary.starts_with("Dynamic workflow ") {
        TaskKind::Workflow
    } else if summary.starts_with("Background command ") {
        TaskKind::Command
    } else {
        TaskKind::Other
    };
    let usage = text.rsplit_once("<usage>").map_or("", |(_, usage)| usage);
    let number = |name| tag_body(usage, name)?.trim().parse::<u64>().ok();
    Some(TaskInfo {
        state,
        background: true,
        tool_count: number("tool_uses").unwrap_or(0) as u32,
        started_at_ms: at
            .zip(number("duration_ms"))
            .map(|(end, took)| end.saturating_sub(took)),
        ended_at_ms: at,
        ..running(key, kind, &quoted(summary))
    })
}

/// How the CLI calls a task that is over.
pub fn end_state(status: &str) -> Option<TaskState> {
    match status {
        "completed" => Some(TaskState::Completed),
        "failed" => Some(TaskState::Failed),
        "stopped" | "killed" => Some(TaskState::Stopped),
        _ => None,
    }
}

/// The title in a summary such as `Agent "Review" completed`.
fn quoted(summary: &str) -> String {
    let Some((_, rest)) = summary.split_once('"') else {
        return String::new();
    };
    let end = ["completed", "failed", "was ", "stopped", "came "]
        .iter()
        .filter_map(|word| rest.find(&format!("\" {word}")))
        .min()
        .or_else(|| rest.rfind('"'));
    rest[..end.unwrap_or(rest.len())]
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

/// Completes the reports of a page, oldest first, with what earlier ones in it say, and
/// ends tasks whose tool call failed. A task without an end is over nevertheless, unless
/// it started after `alive_since`, when the process that has the session open did.
pub fn connect(items: &mut Vec<HistoryItem>, alive_since: Option<u64>) {
    // The latest report on each task.
    let mut latest: HashMap<String, usize> = HashMap::new();
    let mut at = 0;
    while at < items.len() {
        let (before, rest) = items.split_at_mut(at);
        let timestamp_ms = rest[0].timestamp_ms;
        let known = |key: &str| {
            latest.get(key).and_then(|&i| match &before[i].body {
                HistoryBody::Task { task } => Some(task),
                _ => None,
            })
        };
        let failure = match &mut rest[0].body {
            HistoryBody::Task { task } => {
                if let Some(earlier) = known(&task.key) {
                    fill_in(task, earlier);
                } else if task.title.is_empty() && task.kind == TaskKind::Command {
                    // Moved to the background only while it was running.
                    let call = before.iter().rev().find_map(|item| match &item.body {
                        HistoryBody::ToolUse {
                            tool_use_id, input, ..
                        } if *tool_use_id == task.key => Some((input, item.timestamp_ms)),
                        _ => None,
                    });
                    if let Some((input, at)) = call {
                        task.title = command_title(input);
                        task.started_at_ms = at;
                    }
                }
                latest.insert(task.key.clone(), at);
                None
            }
            HistoryBody::ToolResult {
                tool_use_id,
                content,
                is_error: true,
                ..
            } => known(tool_use_id)
                .filter(|task| task.state == TaskState::Running)
                .map(|task| TaskInfo {
                    state: if content.contains(INTERRUPTED) {
                        TaskState::Stopped
                    } else {
                        TaskState::Failed
                    },
                    ended_at_ms: timestamp_ms,
                    ..task.clone()
                }),
            _ => None,
        };
        if let Some(task) = failure {
            let item = HistoryItem {
                id: format!("{}:end", rest[0].id),
                timestamp_ms,
                body: HistoryBody::Task { task },
            };
            items.insert(at + 1, item);
        }
        at += 1;
    }
    for at in latest.into_values() {
        if let HistoryBody::Task { task } = &mut items[at].body {
            let may_run = alive_since
                .zip(task.started_at_ms)
                .is_some_and(|(alive, started)| started >= alive);
            if task.state == TaskState::Running && !may_run {
                task.state = TaskState::Unknown;
            }
        }
    }
}

pub fn fill_in(task: &mut TaskInfo, earlier: &TaskInfo) {
    if task.title.is_empty() {
        task.title.clone_from(&earlier.title);
    }
    if task.kind == TaskKind::Other {
        task.kind = earlier.kind;
    }
    task.agent_type = task.agent_type.take().or(earlier.agent_type.clone());
    task.model = task.model.take().or(earlier.model.clone());
    task.background |= earlier.background;
    task.tool_count = task.tool_count.max(earlier.tool_count);
    task.started_at_ms = match (task.started_at_ms, earlier.started_at_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn result(v: Value) -> ToolUseResult {
        serde_json::from_str(&v.to_string()).unwrap()
    }

    #[test]
    fn tool_results_of_any_shape_are_read() {
        for shape in [
            json!("Error: no"),
            json!([1, {"status": "completed"}]),
            json!(null),
            json!(-3),
            json!({"status": {"code": 1}, "summary": [1], "totalDurationMs": "5", "description": null}),
        ] {
            assert_eq!(reported("t", &result(shape), Some(1)), None);
        }
    }

    #[test]
    fn starts() {
        let start = |name, input| started("t", name, &input, Some(5));
        let agent = start(
            "Agent",
            json!({"description": "Look\nmore", "subagent_type": "Explore", "run_in_background": "true"}),
        )
        .unwrap();
        assert_eq!((agent.kind, agent.background), (TaskKind::Agent, true));
        assert_eq!(
            (agent.title.as_str(), agent.started_at_ms),
            ("Look", Some(5))
        );
        assert_eq!(agent.agent_type.as_deref(), Some("Explore"));
        assert_eq!(start("Bash", json!({"command": "ls"})), None);
        let command = start(
            "Bash",
            json!({"command": "make", "run_in_background": true}),
        );
        assert_eq!(command.unwrap().title, "make");
        assert_eq!(short(&"é".repeat(300)).len(), MAX_TITLE + "…".len());
    }

    #[test]
    fn notifications() {
        let text = "<task-notification>\n<task-id>a1</task-id>\n<tool-use-id>t</tool-use-id>\n\
            <status>completed</status>\n<summary>Agent \"Say &lt;\"hi\"&gt;\" completed</summary>\n\
            <result><status>failed</status><usage><tool_uses>99</tool_uses></usage></result>\n\
            <usage><subagent_tokens>5</subagent_tokens><tool_uses>3</tool_uses><duration_ms>400</duration_ms></usage>\n\
            </task-notification>";
        let task = notified(text, Some(1000)).unwrap();
        assert_eq!((task.key.as_str(), task.kind), ("t", TaskKind::Agent));
        assert_eq!(task.title, "Say <\"hi\">");
        assert_eq!((task.state, task.tool_count), (TaskState::Completed, 3));
        assert_eq!(
            (task.started_at_ms, task.ended_at_ms),
            (Some(600), Some(1000))
        );
        let event = "<task-id>a1</task-id><summary>Monitor event: \"x\"</summary><event>y</event>";
        assert_eq!(notified(event, None), None);
    }
}
