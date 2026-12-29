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
    #[serde(default)]
    pub behind: u64,
    #[serde(default)]
    pub ignored: bool,
    #[serde(default)]
    pub agent: Agent,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorktreeOverview {
    pub managed: Vec<Worktree>,
    pub other: Vec<LinkedCheckout>,
}

/// Reported by Git, without giving the client a path to act on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkedCheckout {
    pub branch: Option<String>,
    pub head: String,
    pub primary: bool,
    /// Navigation is available only for an already open folder.
    pub folder: Option<String>,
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
    Create {
        name: String,
        agent: Agent,
    },
    /// Check out an existing branch alongside the current folder.
    Checkout {
        name: String,
        agent: Agent,
        remote: Option<String>,
    },
    Open {
        folder: String,
    },
    Merge {
        tree: Worktree,
    },
    Remove {
        tree: Worktree,
    },
}
