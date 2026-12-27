//! User-approved work for a single Brain task.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Board {
    pub revision: u64,
    pub cards: Vec<BoardCard>,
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
    #[serde(default)]
    pub check: BoardCheck,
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
    Done,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardCheck {
    #[default]
    Manual,
    CargoTest,
    CargoCheck,
    NpmTest,
    NpmBuild,
    Pytest,
}

impl BoardCheck {
    pub const ALL: [Self; 6] = [
        Self::Manual,
        Self::CargoTest,
        Self::CargoCheck,
        Self::NpmTest,
        Self::NpmBuild,
        Self::Pytest,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "Manual review",
            Self::CargoTest => "cargo test",
            Self::CargoCheck => "cargo check",
            Self::NpmTest => "npm test",
            Self::NpmBuild => "npm run build",
            Self::Pytest => "python3 -m pytest",
        }
    }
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
    Recheck {
        card: String,
    },
}
