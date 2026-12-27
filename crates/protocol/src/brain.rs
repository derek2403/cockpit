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
