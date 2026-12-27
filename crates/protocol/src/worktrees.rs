//! Worktrees started from Source control. The client never chooses a filesystem path.
use super::Agent;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Worktree {
    pub folder: String,
    pub branch: String,
    pub head: String,
    pub clean: bool,
    pub ahead: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorktreeRequest {
    pub branch: String,
    pub head: String,
    #[serde(flatten)]
    pub action: WorktreeAction,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WorktreeAction {
    Create { name: String, agent: Agent },
    Open { folder: String },
    Merge { tree: Worktree },
    Remove { tree: Worktree },
}
