//! The latest task tree survives the run and its sockets. It holds no transcripts,
//! question bodies or commands. Keep it separate from the live list used for Stop.
use super::{Run, Runner, Session};
use crate::{
    state::{lock, now_ms},
    transcript::{short, title_from_prompt},
};
use protocol::{AgentChild, AgentSnapshot, ChatEvent, TaskInfo, TaskKind, TaskState};
use std::{collections::HashMap, sync::Mutex};
use tokio::sync::watch;
use uuid::Uuid;

const RECENT: usize = 256;

#[derive(Default)]
pub(super) struct Registry {
    entries: Mutex<HashMap<Uuid, Tree>>,
    pub(super) changes: watch::Sender<()>,
}

struct Tree {
    folder: String,
    run: u64,
    snapshot: AgentSnapshot,
    /// Claude's task ids are needed for reading a nested transcript after the run.
    ids: HashMap<String, String>,
    prompt: Option<String>,
}

impl Runner {
    pub fn agent_changes(&self) -> watch::Receiver<()> {
        self.registry.changes.subscribe()
    }

    pub fn agents(&self, open: &[crate::opened::Folder]) -> Vec<AgentSnapshot> {
        let mut rows: Vec<_> = lock(&self.registry.entries)
            .values()
            .filter(|tree| open.iter().any(|f| f.name == tree.folder))
            .map(|tree| tree.snapshot.clone())
            .collect();
        rows.sort_unstable_by(|a, b| a.session_id.cmp(&b.session_id));
        rows
    }
}

impl Session {
    pub fn child_id(&self, key: &str) -> Option<String> {
        lock(&self.registry.entries)
            .get(&self.id)?
            .ids
            .get(key)
            .cloned()
    }

    pub(crate) fn begin_agents(
        &self,
        run: u64,
        folder: &str,
        model: Option<String>,
        prompt: Option<String>,
    ) {
        let mut entries = lock(&self.registry.entries);
        if entries.len() >= RECENT
            && !entries.contains_key(&self.id)
            && let Some((&old, _)) = entries
                .iter()
                .filter(|(_, tree)| tree.snapshot.state != TaskState::Running)
                .min_by_key(|(_, tree)| tree.run)
        {
            entries.remove(&old);
        }
        let tree = entries.entry(self.id).or_insert_with(|| Tree {
            folder: folder.to_owned(),
            run,
            ids: HashMap::new(),
            prompt: None,
            snapshot: AgentSnapshot {
                session_id: self.id.to_string(),
                model: None,
                activity: None,
                state: TaskState::Running,
                waiting: false,
                children: Vec::new(),
            },
        });
        tree.run = run;
        tree.prompt = prompt.clone();
        tree.snapshot.activity = prompt;
        tree.snapshot.model = model;
        tree.snapshot.state = TaskState::Running;
        drop(entries);
        self.registry.changes.send_replace(());
    }

    fn update_tree(&self, update: impl FnOnce(&mut Tree)) {
        if let Some(tree) = lock(&self.registry.entries).get_mut(&self.id) {
            update(tree);
        }
        self.registry.changes.send_replace(());
    }

    pub(super) fn questions_changed(&self, questions: &[protocol::Question]) {
        self.update_tree(|tree| {
            tree.snapshot.waiting = !questions.is_empty();
            for child in &mut tree.snapshot.children {
                child.waiting = questions.iter().any(|q| {
                    q.agent.as_ref().and_then(|a| a.key.as_ref()) == Some(&child.task.key)
                });
            }
        });
    }

    pub(crate) fn record_child(
        &self,
        task: &TaskInfo,
        parent: Option<&str>,
        claude_id: Option<&str>,
    ) {
        self.update_tree(|tree| {
            if let Some(id) = claude_id {
                tree.ids.insert(task.key.clone(), id.to_owned());
            }
            let children = &mut tree.snapshot.children;
            if let Some(child) = children.iter_mut().find(|c| c.task.key == task.key) {
                child.task.clone_from(task);
                if child.parent.is_none() {
                    child.parent = parent.map(str::to_owned);
                }
            } else {
                children.push(AgentChild {
                    task: task.clone(),
                    parent: parent.map(str::to_owned),
                    waiting: false,
                });
            }
        });
    }

    pub(super) fn end_agents(&self, aborted: bool, failed: bool) {
        self.update_tree(|tree| {
            let row = &mut tree.snapshot;
            row.state = if aborted {
                TaskState::Stopped
            } else if failed {
                TaskState::Failed
            } else {
                TaskState::Completed
            };
            row.waiting = false;
            row.activity = None;
            tree.prompt = None;
            for child in &mut row.children {
                child.waiting = false;
                if child.task.state == TaskState::Running {
                    child.task.state = if aborted {
                        TaskState::Stopped
                    } else {
                        TaskState::Unknown
                    };
                    child.task.ended_at_ms = Some(now_ms());
                    child.task.activity = None;
                }
            }
            // Keep recent completions across prompts without growing for the life of the daemon.
            let remove = row.children.len().saturating_sub(RECENT);
            for child in row.children.drain(..remove) {
                tree.ids.remove(&child.task.key);
            }
        });
    }
}

impl Run {
    pub(super) fn observe(&self, event: &ChatEvent) {
        match event {
            ChatEvent::Model { model } => self.session.update_tree(|tree| {
                tree.snapshot.model = Some(model.clone());
            }),
            ChatEvent::LiveMessage { message } if message.to.is_none() => {
                self.session.update_tree(|tree| {
                    tree.prompt = title_from_prompt(&message.text);
                    tree.snapshot.activity.clone_from(&tree.prompt);
                })
            }
            ChatEvent::ToolUse {
                name,
                parent_tool_use_id: None,
                ..
            } => self.session.update_tree(|tree| {
                tree.snapshot.activity = Some(match name.as_str() {
                    "subAgentActivity" | "collabAgentToolCall" | "Agent" => {
                        "Working with subagents".into()
                    }
                    "Bash" => "Running a command".into(),
                    "FileChange" | "Edit" | "Write" => "Editing files".into(),
                    "Read" => "Reading files".into(),
                    "webSearch" | "WebSearch" => "Searching the web".into(),
                    "mcpToolCall" | "dynamicToolCall" => "Using a tool".into(),
                    _ => short(name),
                });
            }),
            ChatEvent::ToolResult {
                parent_tool_use_id: None,
                ..
            } => self
                .session
                .update_tree(|tree| tree.snapshot.activity.clone_from(&tree.prompt)),
            ChatEvent::Task { task } if task.kind == TaskKind::Agent => {
                // Codex's chat event is only a history link. Its lifecycle comes separately.
                if let Some((id, parent)) = self.translator.tasks().ancestry(&task.key) {
                    self.session.record_child(task, parent, Some(id));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn closed_projects_are_hidden_and_completed_children_outlive_the_socket() {
        let open =
            [serde_json::from_value(json!({"name":"app","path":"app","open":true})).unwrap()];
        let runner = Runner::new();
        let changes = runner.agent_changes();
        let id = Uuid::new_v4();
        let session = runner.session(id);
        session.begin_agents(1, "app", None, Some("Build".into()));
        let mut tasks = crate::tasks::Tasks::default();
        let mut start = |key: &str, id: &str, parent: Option<&str>| {
            let report = serde_json::from_value(json!({"subtype":"task_started", "task_id":id,
                "task_type":"local_agent","tool_use_id":key,"parent_task_id":parent}))
            .unwrap();
            let events = tasks.report(report, now_ms(), tokio::time::Instant::now());
            let ChatEvent::Task { task } = &events[0] else {
                panic!()
            };
            let (child, parent) = tasks.ancestry(key).unwrap();
            session.record_child(task, parent, Some(child));
        };
        start("t0", "lead", None);
        start("t1", "worker", Some("lead"));
        assert!(changes.has_changed().unwrap());
        session.end_agents(true, false);
        drop(session);
        // Visiting another session releases unused Session instances.
        runner.session(Uuid::new_v4());
        assert_eq!(runner.session(id).child_id("t1").as_deref(), Some("worker"));
        assert!(runner.agents(&[]).is_empty());
        let rows = runner.agents(&open);
        let child = &rows[0].children[1];
        assert_eq!(rows[0].state, TaskState::Stopped);
        assert_eq!(child.parent.as_deref(), Some("t0"));
        assert_eq!(child.task.state, TaskState::Stopped);
        assert!(child.task.ended_at_ms.is_some());
        assert!(rows[0].activity.is_none());
    }
}
