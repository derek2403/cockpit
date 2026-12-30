//! User-approved work for a single Brain task.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Board {
    pub revision: u64,
    pub cards: Vec<BoardCard>,
    pub commands: Vec<String>,
    /// Whether they run with all the rights of the user.
    #[serde(default)]
    pub unprotected: bool,
    pub max_parallel: u8,
}

/// `GET /api/brain/progress`: how far the steps of each task are. Tasks without steps are
/// left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrainProgress {
    pub id: String,
    pub total: u32,
    pub done: u32,
    /// Or about to.
    pub working: u32,
    /// Stopped, failed or finished, and nothing goes on without the user.
    pub for_you: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardCard {
    pub id: String,
    #[serde(flatten)]
    pub draft: CardDraft,
    pub state: CardState,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub result: String,
    #[serde(default)]
    pub check_result: String,
    #[serde(default)]
    pub error: String,
    pub attempts: u8,
    pub commit: Option<String>,
    #[serde(default)]
    pub started_ms: Option<u64>,
    #[serde(default)]
    pub ended_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardDraft {
    pub title: String,
    #[serde(default)]
    pub details: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// The user looks at the result before what comes after it starts.
    #[serde(default)]
    pub pause: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardState {
    Draft,
    Queued,
    Running,
    Checking,
    Review,
    Failed,
    Interrupted,
    Done,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardRequest {
    pub id: String,
    pub revision: u64,
    #[serde(flatten)]
    pub action: BoardAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BoardAction {
    Save {
        card: Option<String>,
        draft: CardDraft,
    },
    Delete {
        card: String,
    },
    /// Move unstarted cards together, without approving a run.
    Distribute {
        assignments: Vec<(String, String)>,
    },
    Start {
        cards: Vec<String>,
    },
    Stop {
        card: String,
    },
    StopAll,
    /// Takes off everything, unless something runs.
    Clear,
    Accept {
        card: String,
    },
    Revise {
        card: String,
        feedback: String,
    },
    Settings {
        commands: Vec<String>,
        #[serde(default)]
        unprotected: bool,
        max_parallel: u8,
    },
    Refresh,
}
