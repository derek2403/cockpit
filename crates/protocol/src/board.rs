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
    Import {
        message: String,
    },
    Delete {
        card: String,
    },
    Start {
        cards: Vec<String>,
    },
    Stop {
        card: String,
    },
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
