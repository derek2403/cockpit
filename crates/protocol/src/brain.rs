//! Brain groups ordinary sessions. Live state is fetched separately from the saved roster.
use super::{Agent, RunOptions, TaskInfo, TaskState};
use serde::{Deserialize, Serialize};

mod branches;
pub use branches::*;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrainTask {
    pub id: String,
    pub folder: String,
    pub title: String,
    pub goal: String,
    pub done: bool,
    /// When it was marked done. Unknown for tasks from before this was kept.
    #[serde(default)]
    pub done_at_ms: Option<i64>,
    /// The first member may edit. All others run in plan mode.
    pub members: Vec<BrainMember>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrainMember {
    pub session_id: String,
    pub name: String,
    pub agent: Agent,
    pub options: RunOptions,
    /// Open folder used by this member; absent means the task's project folder.
    #[serde(default)]
    pub folder: Option<String>,
    /// A small task helper, started by the lead when it delegates.
    #[serde(default)]
    pub helper: Option<String>,
    #[serde(default)]
    pub max_subagents: Option<u32>,
    #[serde(default)]
    pub max_depth: Option<u32>,
    #[serde(default)]
    pub roles: Vec<BrainRole>,
}

/// Delegation preferences for one cluster, using the lead's provider.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BrainRole {
    pub name: String,
    pub instructions: String,
    /// coding, research, review, or testing. Used as guidance for CLI agents.
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub may_edit: bool,
    #[serde(default)]
    pub options: RunOptions,
}

/// POST /api/brain returns the updated task, as [`BrainSaved`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BrainAction {
    Create {
        folder: String,
        title: String,
        goal: String,
    },
    SetDone {
        id: String,
        done: bool,
    },
    Invite {
        id: String,
        name: String,
        agent: Agent,
        #[serde(default)]
        options: RunOptions,
        message: String,
    },
    /// Prepare a lead without spending a turn.
    Cluster {
        id: String,
        name: String,
        agent: Agent,
        #[serde(default)]
        options: RunOptions,
        #[serde(default)]
        roles: Vec<BrainRole>,
        #[serde(default)]
        helper: Option<String>,
        #[serde(default)]
        max_subagents: Option<u32>,
        #[serde(default)]
        max_depth: Option<u32>,
    },
    Configure {
        id: String,
        session_id: String,
        name: String,
        options: RunOptions,
        roles: Vec<BrainRole>,
        #[serde(default)]
        helper: Option<String>,
        #[serde(default)]
        max_subagents: Option<u32>,
        #[serde(default)]
        max_depth: Option<u32>,
    },
    Attach {
        #[serde(default)]
        copy_from: Option<String>,
        id: String,
        name: String,
        session_id: String,
        #[serde(default)]
        folder: Option<String>,
    },
    AssignCheckout {
        id: String,
        session_id: String,
        checkout_session_id: String,
        folder: String,
    },
    /// Give every cluster with steps to run a branch and a folder of its own, and trust
    /// those folders as the project is trusted.
    Separate {
        id: String,
    },
    /// Merge those branches into the one of the project.
    Combine {
        id: String,
    },
    Remove {
        id: String,
        session_id: String,
    },
    /// Mark the task done and ask every cluster for a last summary in the planning chat.
    /// The chat of each is deleted once its summary is saved.
    Close {
        id: String,
    },
    /// Of a task that is done: its members, and their chats with them.
    DeleteClusters {
        id: String,
    },
    /// Those and the task itself, with its planning chat and its board.
    Delete {
        id: String,
    },
}

/// GET /api/agents. One snapshot per known session, with descendants in a flat list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSnapshot {
    pub session_id: String,
    pub model: Option<String>,
    pub activity: Option<String>,
    pub state: TaskState,
    pub waiting: bool,
    pub children: Vec<AgentChild>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentChild {
    /// Parent task key, absent for a direct child of the member.
    pub parent: Option<String>,
    pub task: TaskInfo,
    pub waiting: bool,
}

/// One task conversation and the project notes visible to all tasks in its folder.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Planning {
    pub messages: Vec<PlanMessage>,
    /// Notes shared by tasks in this project (legacy `memory` field).
    pub memory: Vec<PlanNote>,
    #[serde(default)]
    pub task_memory: Vec<PlanNote>,
    #[serde(default)]
    pub rules: Vec<PlanNote>,
    #[serde(default)]
    pub deleted_memory: Vec<PlanNote>,
    #[serde(default)]
    pub deleted_task_memory: Vec<PlanNote>,
    #[serde(default)]
    pub deleted_rules: Vec<PlanNote>,
    #[serde(default)]
    pub push_blocked: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanMessage {
    pub id: String,
    pub session_id: Option<String>,
    pub author: String,
    pub text: String,
    pub at_ms: i64,
    pub state: PlanState,
    /// Names at the time of sending, even if a cluster is later renamed.
    #[serde(default)]
    pub recipients: Vec<String>,
    /// The summary that a cluster leaves when its task is done.
    #[serde(default)]
    pub closing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanState {
    Pending,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanNote {
    pub id: String,
    pub author: String,
    #[serde(default)]
    pub author_session: Option<String>,
    pub task: String,
    pub text: String,
    pub at_ms: i64,
    #[serde(default)]
    pub kind: PlanNoteKind,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub unread: bool,
    #[serde(default)]
    pub history: Vec<PlanRevision>,
    #[serde(default)]
    pub deleted: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanNoteKind {
    #[default]
    Decision,
    Contract,
    Problem,
    Preference,
    Unfinished,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanRevision {
    pub text: String,
    pub at_ms: i64,
    pub author: String,
    #[serde(default)]
    pub kind: PlanNoteKind,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub author_session: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlanAction {
    Send {
        id: String,
        text: String,
        sessions: Vec<String>,
    },
    /// One lead turns the plan into steps, which take the place of those that have not run.
    Layout {
        id: String,
        session_id: String,
    },
    Remember {
        id: String,
        text: String,
        message_id: Option<String>,
    },
    Add {
        id: String,
        scope: String,
        text: String,
        #[serde(default)]
        source: String,
        #[serde(default)]
        kind: PlanNoteKind,
    },
    Forget {
        id: String,
        #[serde(default = "default_project_scope")]
        scope: String,
        note_id: String,
        #[serde(default = "yes")]
        deleted: bool,
    },
    Edit {
        id: String,
        #[serde(default = "default_project_scope")]
        scope: String,
        note_id: String,
        text: String,
        #[serde(default)]
        kind: PlanNoteKind,
    },
    Revert {
        id: String,
        #[serde(default = "default_project_scope")]
        scope: String,
        note_id: String,
        revision: usize,
    },
    Seen {
        id: String,
        note_id: String,
    },
    Rule {
        id: String,
        text: String,
        #[serde(default)]
        kind: PlanNoteKind,
    },
    PushBlocked {
        id: String,
        blocked: bool,
    },
}

fn default_project_scope() -> String {
    "project".into()
}

fn yes() -> bool {
    true
}
