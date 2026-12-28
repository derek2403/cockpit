//! The commands that the user has saved for a project, their runs, and the problems that were
//! read from the output.

use serde::{Deserialize, Serialize};

/// How many commands a project can have.
pub const MAX_COMMANDS: usize = 40;
pub const MAX_COMMAND_BYTES: usize = 4 << 10;
/// In characters.
pub const MAX_COMMAND_NAME: usize = 60;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunCommand {
    /// 0 for a new one, which then gets its id.
    pub id: u64,
    pub name: String,
    /// One line for the login shell.
    pub command: String,
    /// Within the project; empty for the project itself.
    #[serde(default)]
    pub folder: String,
}

/// The latest run of a command.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunResult {
    pub started_ms: u64,
    /// `None` while it runs.
    #[serde(default)]
    pub ended_ms: Option<u64>,
    /// `None` also if a signal has ended it.
    #[serde(default)]
    pub exit: Option<u32>,
    /// By the user, or as the daemon ended.
    #[serde(default)]
    pub stopped: bool,
    /// For `/ws/terminal?id=`, as long as the output is kept.
    #[serde(default)]
    pub terminal: Option<String>,
    /// Of a local address in the output, while it runs.
    #[serde(default)]
    pub port: Option<u16>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedCommand {
    #[serde(flatten)]
    pub command: RunCommand,
    #[serde(default)]
    pub last: Option<RunResult>,
}

/// A command found in the files of the project. It is only ever run once the user has added it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suggestion {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub folder: String,
    /// The file that it is from.
    pub source: String,
    /// What it does, as the file has it.
    #[serde(default)]
    pub about: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    #[default]
    Error,
    Warning,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    /// Tells it from the others of the same run.
    pub id: u32,
    /// The [`RunCommand`] whose output has it.
    pub command: u64,
    pub severity: Severity,
    /// Within the project, or as printed if `file` is missing.
    pub path: String,
    /// The whole path of a file in the project.
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub column: Option<u32>,
    pub message: String,
    /// Such as `E0308` or `no-unused-vars`.
    #[serde(default)]
    pub code: Option<String>,
}

/// `GET /api/folders/{name}/run`, and the answer to all changes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPage {
    /// Of the list of commands, for [`SaveCommands`].
    pub revision: u64,
    pub commands: Vec<SavedCommand>,
    #[serde(default)]
    pub suggestions: Vec<Suggestion>,
    /// Errors first.
    #[serde(default)]
    pub problems: Vec<Problem>,
}

/// `PUT /api/folders/{name}/run`. Refused if the list has changed since `revision`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveCommands {
    pub revision: u64,
    pub commands: Vec<RunCommand>,
}

/// `POST /api/folders/{name}/run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunAction {
    Start { id: u64 },
    Stop { id: u64 },
}

/// `POST /api/folders/{name}/run/fix`, for a prompt about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FixRequest {
    Command { id: u64 },
    Problem { command: u64, id: u32 },
    Problems,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixPrompt {
    pub text: String,
}
