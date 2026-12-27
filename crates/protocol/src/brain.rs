//! Brain groups ordinary sessions. Live state is fetched separately from the saved roster.
use super::{Agent, RunOptions, TaskInfo, TaskState};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrainTask {
    pub id: String,
    pub folder: String,
    pub title: String,
    pub goal: String,
    pub done: bool,
    /// The first member may edit. All others run in plan mode.
    pub members: Vec<BrainMember>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrainMember {
    pub session_id: String,
    pub name: String,
    pub agent: Agent,
    pub options: RunOptions,
    #[serde(default)]
    pub roles: Vec<BrainRole>,
}

/// Delegation preferences for one cluster, using the lead's provider.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BrainRole {
    pub name: String,
    pub instructions: String,
    #[serde(default)]
    pub options: RunOptions,
}

/// POST /api/brain returns the updated task.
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
    },
    Configure {
        id: String,
        session_id: String,
        name: String,
        options: RunOptions,
        roles: Vec<BrainRole>,
    },
    Attach {
        id: String,
        name: String,
        session_id: String,
    },
    Remove {
        id: String,
        session_id: String,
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
    pub memory: Vec<PlanNote>,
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
    pub task: String,
    pub text: String,
    pub at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlanAction {
    Send {
        id: String,
        text: String,
        sessions: Vec<String>,
    },
    Remember {
        id: String,
        text: String,
        message_id: Option<String>,
    },
    Forget {
        id: String,
        note_id: String,
    },
}
