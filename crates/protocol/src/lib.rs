//! Wire contract shared by the Mac daemon and the web UI.
//!
//! All timestamps are Unix epoch **milliseconds**. Run ids and byte cursors stay
//! below 2^53, so they are safe as JSON numbers in a browser.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Browsers cannot set headers on a WebSocket, so the UI offers two subprotocols:
/// [`WS_PROTOCOL`] and `bearer.<token>`. The daemon checks the second and echoes
/// only the first. Tokens never go in a URL, where they would reach logs.
pub const WS_PROTOCOL: &str = "claude-deck.v1";
pub const WS_BEARER_PREFIX: &str = "bearer.";

// ---------------------------------------------------------------- REST

/// `GET /api/health` (the only unauthenticated API route).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Health {
    pub status: String,
    pub version: String,
    pub uptime_secs: u64,
}

/// Body of every non-2xx JSON response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

/// One entry of `GET /api/folders`, sorted by `last_activity_ms` descending
/// (folders without history last, then by name).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FolderInfo {
    pub name: String,
    pub path: String,
    pub session_count: u32,
    pub last_activity_ms: Option<u64>,
    /// A daemon run is active, or another live Claude process is busy here.
    pub running: bool,
    pub git_branch: Option<String>,
    /// Whether prompts may run here. If not, the daemon refuses them until the user has
    /// confirmed the folder with `POST /api/folders/{name}/trust` (no body; answers with
    /// the updated `FolderInfo`) or in Claude Code itself. Running Claude in a folder runs
    /// the hooks that folder brings along, so ask before posting.
    #[serde(default)]
    pub trusted: bool,
}

/// One entry of `GET /api/folders/{name}/sessions`, newest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub title: String,
    pub updated_at_ms: u64,
    /// Human prompts plus assistant text messages (not tool calls).
    pub message_count: u32,
    pub running: bool,
    /// Set when a Claude process *not* started by this daemon has the session open
    /// (IDE or terminal). Prompting it from here would interleave two writers.
    pub open_elsewhere: bool,
}

/// `POST /api/folders/{name}/sessions`. Nothing is written to disk: the transcript
/// appears when the first prompt runs with `claude --session-id <session_id>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewSession {
    pub session_id: String,
    pub folder: String,
}

/// `GET /api/sessions/{id}/history?limit=<n>&before=<cursor>`: one page of messages,
/// oldest first, ending at `before` (or at the end of the transcript).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub session_id: String,
    pub items: Vec<HistoryItem>,
    /// Pass as `before` to load the preceding page. `None` at the start.
    pub prev_cursor: Option<u64>,
    /// While a daemon run is active, its own output is left out of `items` and
    /// comes over the chat socket instead. Everything up to and including this run
    /// id *is* in `items`, so the UI drops chat frames with `run_id <=` this value.
    pub completed_run_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryItem {
    /// Unique within the session and stable across reloads.
    pub id: String,
    pub timestamp_ms: Option<u64>,
    #[serde(flatten)]
    pub body: HistoryBody,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HistoryBody {
    User {
        text: String,
        image_count: u32,
    },
    Assistant {
        text: String,
    },
    ToolUse {
        tool_use_id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        is_error: bool,
        truncated: bool,
    },
    /// Compaction boundaries, API errors and similar.
    Notice {
        text: String,
    },
}

// ---------------------------------------------------------------- usage

/// `GET /api/usage`. Windows are `None` until the first turn has reported them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub five_hour: Option<UsageWindow>,
    pub seven_day: Option<UsageWindow>,
    /// When the CLI last reported limits.
    pub updated_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// 0.0 to 100.0 (the CLI reports a 0..1 fraction; the daemon converts).
    pub used_percent: f64,
    pub resets_at_ms: Option<u64>,
}

// ---------------------------------------------------------------- WS /ws/chat/{session_id}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatCommand {
    Prompt { folder: String, text: String },
    Abort,
}

/// Every server frame on the chat socket.
///
/// On connect the daemon replays all frames of the active run, if any, and then
/// follows live. `(run_id, seq)` strictly increases, across daemon restarts too, so
/// a reconnecting client skips anything not greater than the last pair it applied.
/// Frames outside a run (the idle status on connect, a rejected prompt) have
/// `run_id == 0`; they are never replayed and are always applied.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatFrame {
    pub run_id: u64,
    pub seq: u64,
    #[serde(flatten)]
    pub event: ChatEvent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatEvent {
    /// First frame of a run is `running`, followed by `user_message`.
    /// Last frame of a run is `idle`, straight after `done`.
    Status {
        state: RunState,
    },
    /// The prompt being answered, so other attached devices show it.
    UserMessage {
        text: String,
    },
    /// A new assistant text block begins.
    TextStart,
    TextDelta {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
        parent_tool_use_id: Option<String>,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        is_error: bool,
        truncated: bool,
        parent_tool_use_id: Option<String>,
    },
    UsageUpdate {
        usage: UsageSnapshot,
    },
    Notice {
        text: String,
    },
    Error {
        message: String,
    },
    /// Sent once per run, after the CLI process has exited.
    Done {
        is_error: bool,
        aborted: bool,
        duration_ms: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Idle,
}

// ---------------------------------------------------------------- WS /ws/events

/// Dashboard-wide pushes. After `Lagged` or a reconnect the client refetches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DashboardEvent {
    /// Sent on connect.
    Hello {
        version: String,
        usage: UsageSnapshot,
    },
    /// Folder list, counts, order or running flags may have changed (debounced).
    FoldersChanged,
    /// A transcript changed on disk (debounced per session).
    SessionChanged {
        folder: String,
        session_id: String,
    },
    UsageUpdate {
        usage: UsageSnapshot,
    },
    /// Sent exactly once per run, after it is over; never replayed.
    RunFinished {
        folder: String,
        session_id: String,
        run_id: u64,
        is_error: bool,
        /// Stopped by the user or by the daemon shutting down.
        aborted: bool,
    },
    Lagged,
}

// ---------------------------------------------------------------- WS /ws/terminal?folder=&cols=&rows=

/// Text frames from the client. Keystrokes are **binary** frames of raw bytes, and
/// PTY output is always binary, so typed text can never be mistaken for control.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalControl {
    Resize { cols: u16, rows: u16 },
}

/// Text frames from the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalEvent {
    Exit { code: Option<u32> },
    Error { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn spec_wire_shapes() {
        let c: ChatCommand =
            serde_json::from_value(json!({"type":"prompt","folder":"agave","text":"hi"})).unwrap();
        assert_eq!(
            c,
            ChatCommand::Prompt {
                folder: "agave".into(),
                text: "hi".into()
            }
        );
        let c: ChatCommand = serde_json::from_value(json!({"type":"abort"})).unwrap();
        assert_eq!(c, ChatCommand::Abort);
        let t: TerminalControl =
            serde_json::from_value(json!({"type":"resize","cols":120,"rows":32})).unwrap();
        assert_eq!(
            t,
            TerminalControl::Resize {
                cols: 120,
                rows: 32
            }
        );
    }

    #[test]
    fn frames_round_trip_flattened() {
        let f = ChatFrame {
            run_id: 7,
            seq: 2,
            event: ChatEvent::TextDelta { text: "x".into() },
        };
        let v = serde_json::to_value(&f).unwrap();
        assert_eq!(
            v,
            json!({"run_id":7,"seq":2,"type":"text_delta","text":"x"})
        );
        assert_eq!(serde_json::from_value::<ChatFrame>(v).unwrap(), f);
        let h = HistoryItem {
            id: "u:0".into(),
            timestamp_ms: None,
            body: HistoryBody::ToolUse {
                tool_use_id: "t".into(),
                name: "Bash".into(),
                input: json!({"a":1}),
            },
        };
        let v = serde_json::to_value(&h).unwrap();
        assert_eq!(v["kind"], "tool_use");
        assert_eq!(serde_json::from_value::<HistoryItem>(v).unwrap(), h);
    }
}
