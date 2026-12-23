//! The tasks that a whole transcript leaves without an end, however far back they started.

use std::collections::HashMap;

use protocol::{HistoryBody, TaskInfo, TaskKind, TaskState};

use super::{
    record::{Content, Record},
    task::{command_title, fill_in, notified, running},
};

/// A task that has started and not ended, with the names its files go by.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenTask {
    pub info: TaskInfo,
    /// The CLI's own id. The files of a subagent are named after it.
    pub id: Option<String>,
    /// Of a workflow; a resumed one keeps it.
    pub run_id: Option<String>,
}

#[derive(Default)]
pub struct Open {
    tasks: Vec<OpenTask>,
    /// Commands without a result, which may still move to the background: title and start.
    commands: HashMap<String, (String, Option<u64>)>,
}

impl Open {
    pub fn tasks(&self) -> &[OpenTask] {
        &self.tasks
    }

    /// Takes the next line of the transcript.
    pub fn line(&mut self, line: &[u8]) {
        let Ok(mut record) = super::parse::<Record>(line) else {
            return;
        };
        if record.kind == "queue-operation" {
            // The end of a task, which Claude hears about only after what it is doing.
            if let Some(Content::Text(text)) = &record.content
                && text.starts_with("<task-notification>")
                && let Some(task) = notified(text, None)
            {
                self.end(&task.key);
            }
            return;
        }
        let result = record.tool_use_result.as_mut();
        let (mut id, mut run_id, mut resumed) = (None, None, None);
        if let Some(result) = result.filter(|_| record.is_sidechain != Some(true)) {
            id = result.id().map(str::to_owned);
            run_id = result.run_id.take();
            resumed = result.resumed_agent_id.take();
            if let Some(stopped) = result.stopped_task_id.take() {
                self.end(&stopped);
            }
        }
        let mut command = None;
        for item in record.into_items(0) {
            match item.body {
                HistoryBody::ToolUse {
                    tool_use_id,
                    name,
                    input,
                } if name == "Bash" || name == "PowerShell" => {
                    let command = (command_title(&input), item.timestamp_ms);
                    self.commands.insert(tool_use_id, command);
                }
                HistoryBody::ToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } => {
                    command = self.commands.remove(&tool_use_id);
                    if let Some(agent) = resumed.take().filter(|_| !is_error) {
                        self.end(&agent);
                        let mut info = running(&tool_use_id, TaskKind::Agent, "");
                        info.background = true;
                        info.started_at_ms = item.timestamp_ms;
                        self.tasks.push(OpenTask {
                            info,
                            id: Some(agent),
                            run_id: None,
                        });
                        continue;
                    }
                    let known = self.tasks.iter_mut().find(|t| t.info.key == tool_use_id);
                    let Some(task) = known else { continue };
                    // Without an id, Claude has waited for the subagent.
                    if is_error || (task.info.kind == TaskKind::Agent && id.is_none()) {
                        self.end(&tool_use_id);
                        continue;
                    }
                    task.id = id.clone();
                    task.run_id.clone_from(&run_id);
                    if run_id.is_some() {
                        // The same workflow again, so its earlier process is gone.
                        self.tasks
                            .retain(|t| t.run_id != run_id || t.info.key == tool_use_id);
                    }
                }
                HistoryBody::Task { task } if task.state != TaskState::Running => {
                    self.end(&task.key);
                }
                HistoryBody::Task { task: mut info } => {
                    if let Some(known) = self.tasks.iter_mut().find(|t| t.info.key == info.key) {
                        fill_in(&mut info, &known.info);
                        known.info = info;
                        continue;
                    }
                    if let Some((title, at)) = command.take() {
                        (info.title, info.started_at_ms) = (title, at);
                    }
                    self.tasks.push(OpenTask {
                        info,
                        id: id.clone(),
                        run_id: run_id.clone(),
                    });
                }
                _ => {}
            }
        }
    }

    /// By the key of the task or the CLI's id.
    fn end(&mut self, name: &str) {
        self.tasks
            .retain(|t| t.info.key != name && t.id.as_deref() != Some(name));
    }
}

#[cfg(test)]
mod tests {
    use crate::transcript::TranscriptCache;
    use serde_json::{Value, json};
    use std::{fs, io::Write, path::Path};

    fn call(id: &str, name: &str, input: Value) -> Value {
        json!({"type":"assistant","timestamp":"2026-12-24T00:00:01.000Z","message":{"content":[
            {"type":"tool_use","id":id,"name":name,"input":input}]}})
    }

    fn result(id: &str, is_error: bool, result: Value) -> Value {
        json!({"type":"user","timestamp":"2026-12-24T00:00:02.000Z","message":{"content":[
            {"tool_use_id":id,"type":"tool_result","content":"x","is_error":is_error}]},
            "toolUseResult":result})
    }

    fn agent(id: &str, agent: &str) -> [Value; 2] {
        [
            call(
                id,
                "Agent",
                json!({"description":id,"run_in_background":true}),
            ),
            result(
                id,
                false,
                json!({"status":"async_launched","agentId":agent,"description":id}),
            ),
        ]
    }

    fn workflow(id: &str, task: &str, run: &str) -> [Value; 2] {
        [
            call(id, "Workflow", json!({"script":"x"})),
            result(
                id,
                false,
                json!({"status":"async_launched","taskType":"local_workflow",
                "taskId":task,"runId":run,"summary":"Check"}),
            ),
        ]
    }

    fn note(id: &str, status: &str) -> String {
        format!(
            "<task-notification>\n<task-id>x</task-id>\n<tool-use-id>{id}</tool-use-id>\n\
             <status>{status}</status>\n<summary>Agent \"x\" ended</summary>\n</task-notification>"
        )
    }

    fn append(path: &Path, lines: impl IntoIterator<Item = Value>) {
        let text: String = lines.into_iter().map(|l| format!("{l}\n")).collect();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    fn keys(cache: &TranscriptCache, path: &Path) -> Vec<String> {
        let tasks = cache.open_tasks(path).unwrap();
        tasks.into_iter().map(|t| t.info.key).collect()
    }

    #[test]
    fn tasks_are_open_until_any_kind_of_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let cache = TranscriptCache::default();
        append(&path, agent("a", "a1"));
        append(&path, agent("b", "b1"));
        append(&path, [call("c", "Agent", json!({"description":"wait"}))]);
        append(&path, [call("d", "Agent", json!({"description":"no"}))]);
        append(&path, workflow("w", "w1", "wf_1"));
        append(&path, workflow("v", "v1", "wf_2"));
        // Far more than a page of the history.
        let talk = json!({"type":"assistant","message":{"content":[{"type":"text","text":"x"}]}});
        append(&path, std::iter::repeat_n(talk, 500));
        assert_eq!(keys(&cache, &path), ["a", "b", "c", "d", "w", "v"]);
        let tasks = cache.open_tasks(&path).unwrap();
        assert_eq!(tasks[4].info.title, "Check");
        assert_eq!(tasks[4].run_id.as_deref(), Some("wf_1"));
        assert_eq!(tasks[0].id.as_deref(), Some("a1"));
        assert_eq!(tasks[0].info.started_at_ms, Some(1_798_070_401_000));

        // Queued while Claude is busy; told; stopped by Claude; answered; refused.
        append(
            &path,
            [
                json!({"type":"queue-operation","operation":"enqueue","content":note("a","completed")}),
            ],
        );
        assert_eq!(keys(&cache, &path), ["b", "c", "d", "w", "v"]);
        append(
            &path,
            [json!({"type":"user","message":{"content":note("b","failed")}})],
        );
        append(&path, [call("s", "TaskStop", json!({"task_id":"w1"}))]);
        let stopped = json!({"message":"x","task_id":"w1","task_type":"local_workflow"});
        append(&path, [result("s", false, stopped)]);
        let report = json!({"status":"completed","agentId":"c1","totalDurationMs":5});
        append(&path, [result("c", false, report)]);
        append(&path, [result("d", true, json!("Error"))]);
        assert_eq!(keys(&cache, &path), ["v"]);

        // A subagent that gets a message after its end works again.
        append(&path, [call("m", "SendMessage", json!({"to":"a1"}))]);
        let resumed = json!({"success":true,"message":"x","resumedAgentId":"a1"});
        append(&path, [result("m", false, resumed)]);
        assert_eq!(keys(&cache, &path), ["v", "m"]);
        append(
            &path,
            [json!({"type":"user","message":{"content":note("m","killed")}})],
        );
        assert_eq!(keys(&cache, &path), ["v"]);
    }

    #[test]
    fn a_resumed_workflow_replaces_its_earlier_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let cache = TranscriptCache::default();
        append(&path, workflow("w", "w1", "wf_1"));
        append(&path, workflow("v", "v1", "wf_2"));
        append(&path, workflow("again", "w2", "wf_1"));
        assert_eq!(keys(&cache, &path), ["v", "again"]);
    }

    #[test]
    fn commands_are_open_only_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let cache = TranscriptCache::default();
        append(&path, [call("a", "Bash", json!({"command":"ls"}))]);
        append(&path, [result("a", false, json!({"stdout":""}))]);
        append(&path, [call("b", "Bash", json!({"command":"make"}))]);
        assert!(keys(&cache, &path).is_empty());
        append(
            &path,
            [result("b", false, json!({"backgroundTaskId":"b1"}))],
        );
        let tasks = cache.open_tasks(&path).unwrap();
        assert_eq!(tasks[0].info.title, "make");
        assert_eq!(tasks[0].id.as_deref(), Some("b1"));
        let stopped = json!({"message":"x","task_id":"b1","task_type":"local_bash"});
        append(&path, [result("s", false, stopped)]);
        assert!(keys(&cache, &path).is_empty());
    }
}
