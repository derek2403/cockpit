//! Wire contract shared by the daemon and the web UI.
//!
//! All timestamps are Unix epoch **milliseconds**. Run ids and byte cursors stay
//! below 2^53, so they are safe as JSON numbers in a browser.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

mod board;
pub use board::*;
mod brain;
pub use brain::*;
mod changes;
pub use changes::*;
mod search;
pub use search::*;
mod source;
pub use source::*;
mod worktrees;
pub use worktrees::*;
mod text;
pub use text::*;
mod run;
pub use run::*;
mod storage;
pub use storage::*;
mod journal;
pub use journal::*;

/// Browsers cannot set headers on a WebSocket, so the UI offers two subprotocols:
/// [`WS_PROTOCOL`] and `bearer.<token>`. The daemon checks the second and echoes
/// only the first. Tokens never go in a URL, where they would reach logs.
pub const WS_PROTOCOL: &str = "cockpit.v1";
pub const WS_BEARER_PREFIX: &str = "bearer.";

// ---------------------------------------------------------------- REST

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostKind {
    #[default]
    Mac,
    Server,
}

/// `GET /api/health` (the only unauthenticated API route).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Health {
    #[serde(default)]
    pub host: HostKind,
    pub status: String,
    pub version: String,
    pub uptime_secs: u64,
}

/// Body of every non-2xx JSON response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

/// One entry of `GET /api/folders`, which has the folders that the user has opened, sorted
/// by `last_activity_ms` descending (folders without history last, then by name), after those
/// that are pinned, in the order in which they were. Also the
/// answer to `POST /api/folders`, which opens one. `DELETE /api/folders/{name}` closes it
/// and answers with the new list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FolderInfo {
    /// Distinct, and the same whenever this folder is open. Not always the last part of
    /// the path.
    pub name: String,
    pub path: String,
    pub session_count: u32,
    pub last_activity_ms: Option<u64>,
    /// A daemon run is active, or another live Claude process is busy here.
    pub running: bool,
    /// Which agents that are.
    #[serde(default)]
    pub working: Vec<Agent>,
    /// A chat in here waits for the answer to a [`Question`].
    #[serde(default)]
    pub waiting: bool,
    pub git_branch: Option<String>,
    /// Whether prompts may run here. If not, the daemon refuses them until the user has
    /// confirmed the folder with `POST /api/folders/{name}/trust` (no body; answers with
    /// the updated `FolderInfo`) or in Claude Code itself. Running Claude in a folder runs
    /// the hooks that folder brings along, so ask before posting.
    #[serde(default)]
    pub trusted: bool,
    /// It is no longer on the disk. All that can be done is to close it.
    #[serde(default)]
    pub missing: bool,
    /// The gravest of its chats' flags.
    #[serde(default)]
    pub flag: Option<RunFlag>,
    #[serde(default)]
    pub pinned: bool,
}

/// `PUT /api/folders/{name}/pin`. The answer is the new list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinFolder {
    pub pinned: bool,
}

/// `POST /api/clone`: clones into `WATCH_ROOT`, opens the folder and answers with its
/// `FolderInfo`. It goes on if the client goes away. Also takes `owner/name` for GitHub, and
/// a whole `git clone` command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneRepo {
    pub url: String,
}

/// Body of `POST /api/folders`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenFolder {
    /// An absolute path.
    Path(String),
    /// The name in a link to a folder that was open before, or one in `WATCH_ROOT`.
    Name(String),
}

/// `GET /api/browse?path=<absolute path>`: where to find a folder to open. Without a path
/// it starts in `WATCH_ROOT`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Listing {
    /// From the home directory, which cannot be opened itself, down to the folder listed.
    pub crumbs: Vec<Place>,
    /// Those that can be opened, by name.
    pub folders: Vec<Place>,
    /// Without a path: projects that were used last and are not open.
    pub recent: Vec<Place>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub name: String,
    pub path: String,
    pub is_open: bool,
}

/// `GET /api/files?path=<absolute path>&hidden=true`: what is in a folder. Without a path it
/// is the home folder, and nothing outside of that can be reached.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FolderListing {
    pub home: String,
    /// The real path of the folder listed.
    pub path: String,
    /// Folders first, then by name.
    pub entries: Vec<FileEntry>,
    /// Larger than the number of entries if there are too many to list.
    pub total: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub kind: FileKind,
    pub size: u64,
    pub modified_ms: u64,
    pub hidden: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Folder,
    File,
    /// A link that leads nowhere or out of the home folder, or a device.
    Other,
}

/// `GET /api/files/preview?path=`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePreview {
    pub size: u64,
    pub modified_ms: u64,
    pub content: FileContent,
}

/// By what is in the file, not by its name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FileContent {
    /// `cut` if this is only the beginning.
    Text {
        text: String,
        cut: bool,
    },
    Image,
    Video,
    Audio,
    Pdf,
    /// The beginning of each sheet of a workbook.
    Sheets {
        sheets: Vec<Sheet>,
    },
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sheet {
    pub name: String,
    /// As text. Empty rows are there, empty cells at their ends are not.
    pub rows: Vec<Vec<String>>,
    /// Whether there are more rows or columns.
    pub cut: bool,
}

/// `POST /api/files/ticket`: an address for one file that needs no token, for a few minutes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketRequest {
    pub path: String,
    /// To be saved instead of shown.
    #[serde(default)]
    pub download: bool,
    /// To be shown as the page that it is, in a frame that keeps it apart from the app.
    #[serde(default)]
    pub page: bool,
    /// The address from before, which goes on to work if it still does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renew: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTicket {
    /// A path on the daemon, such as `/files/<ticket>`.
    pub url: String,
    /// Whether it is sent as a page. Not everything can be, and older daemons never do.
    #[serde(default)]
    pub page: bool,
}

fn ends_with_one_of(name: &str, endings: &[&str]) -> bool {
    let ending = name.rsplit_once('.').map(|(_, ending)| ending);
    ending.is_some_and(|e| endings.iter().any(|known| e.eq_ignore_ascii_case(known)))
}

/// Whether a file with this name is a web page.
pub fn is_page(name: &str) -> bool {
    ends_with_one_of(name, &["html", "htm"])
}

/// Whether it is something that agents hand over to be read: a page, a table or a text. These
/// are looked for if a chat names one without its folder, also in temporary folders.
pub fn is_document(name: &str) -> bool {
    is_page(name) || ends_with_one_of(name, &["pdf", "md", "csv", "tsv", "xlsx", "xlsm"])
}

/// `POST /api/files/folder` makes the folder `name` in `path`, `POST /api/files/rename` gives
/// what is at `path` this name. Nothing is ever replaced: a name in use gets a 409.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileName {
    pub path: String,
    pub name: String,
}

/// `POST /api/files/trash`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashFile {
    pub path: String,
}

/// `POST /api/files/move` and `POST /api/files/copy`: what is at `path` goes `into` a folder.
/// Moving to a name in use gets a 409, and a copy gets a free name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceFile {
    pub path: String,
    pub into: String,
}

/// The answer to `POST /api/files/upload?path=<folder>&name=`, whose body is the file, and to
/// making a folder, renaming, moving and copying. A name in use becomes `name 2` for an upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredFile {
    pub name: String,
}

pub const MAX_FILE_UPLOAD: u64 = 2 << 30;

/// One entry of `GET /api/folders/{name}/files?q=<text>`: what `@` in a prompt can mean, the
/// best match first. Without a text, the files that changed last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMatch {
    /// Relative to the project. That of a folder ends with a slash.
    pub path: String,
    /// The characters of `path` that match the text, by their index.
    pub marks: Vec<u32>,
}

/// How the last run of a chat ended, until a device has shown that chat. There is none if
/// the user stopped the run or was looking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunFlag {
    Finished,
    Failed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Agent {
    #[default]
    Claude,
    Codex,
}

/// Available immediately, even while the agent is still listing project skills.
pub const CHAT_COMMANDS: &[(&str, &str)] = &[
    ("btw", "Ask a side question"),
    ("clear", "Start a new chat with this agent"),
    ("compact", "Summarize this conversation"),
];

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CreateSession {
    #[serde(default)]
    pub agent: Agent,
}

/// One entry of `GET /api/folders/{name}/sessions`, newest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    #[serde(default)]
    pub pinned: bool,
    /// A member of a Brain task, which is listed instead. The title is its name there.
    #[serde(default)]
    pub in_task: bool,
    #[serde(default)]
    pub agent: Agent,
    pub session_id: String,
    pub title: String,
    pub updated_at_ms: u64,
    /// Human prompts plus assistant text messages (not tool calls).
    pub message_count: u32,
    pub running: bool,
    /// It waits for the answer to a [`Question`].
    #[serde(default)]
    pub waiting: bool,
    /// Set when a Claude process *not* started by this daemon has the session open
    /// (IDE or terminal). Prompting it from here would interleave two writers.
    pub open_elsewhere: bool,
    #[serde(default)]
    pub flag: Option<RunFlag>,
}

/// `DELETE /api/sessions/{id}` moves a chat of an open folder to the Trash, unless it runs or is
/// open elsewhere, and answers with 204.
///
/// `PUT /api/sessions/{id}/title` gives a chat a name, as `/rename` of Claude Code does. 204.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameSession {
    /// Its white space is tidied, and what is too long is cut off.
    pub title: String,
}

/// Returned by `POST /api/folders/{name}/sessions` and
/// `POST /api/folders/{name}/sessions/{id}/review`. A review starts immediately
/// in a fresh chat with the other agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewSession {
    #[serde(default)]
    pub agent: Agent,
    pub session_id: String,
    pub folder: String,
}

/// `GET /api/sessions/{id}/history?limit=<n>&before=<cursor>`: one page of messages,
/// oldest first, ending at `before` (or at the end of the transcript).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryPage {
    #[serde(default)]
    pub agent: Agent,
    pub session_id: String,
    pub items: Vec<HistoryItem>,
    /// Pass as `before` to load the preceding page. `None` at the start.
    pub prev_cursor: Option<u64>,
    /// While a daemon run is active, its own output is left out of `items` and
    /// comes over the chat socket instead. Everything up to and including this run
    /// id *is* in `items`, so the UI drops chat frames with `run_id <=` this value.
    pub completed_run_id: Option<u64>,
    /// The model that wrote the last assistant message in this page.
    #[serde(default)]
    pub model: Option<String>,
    /// How full the context was after the last main-thread message in this page.
    #[serde(default)]
    pub context: Option<ContextUsage>,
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
        /// Images inside the message itself, which this API does not serve.
        image_count: u32,
        /// Ids of uploaded files or images. They may have expired since.
        #[serde(default)]
        images: Vec<String>,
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
        /// Raster image data URLs from tool output, never external addresses.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pictures: Vec<String>,
        is_error: bool,
        truncated: bool,
    },
    /// Claude thought for this long before what follows. The thoughts are not shown.
    Thought {
        duration_ms: u64,
    },
    /// The latest known state of a task that this record reported on. Replaces an
    /// earlier one with the same `key`.
    Task {
        task: TaskInfo,
    },
    /// Said during a run. The words that ask Claude to pass it on are not part of it.
    LiveMessage {
        message: LiveMessage,
    },
    /// Compaction boundaries, API errors and similar.
    Notice {
        text: String,
    },
}

/// One page of a child transcript. Only the parent owns the chat socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChildPage {
    pub items: Vec<HistoryItem>,
    pub before: Option<String>,
    pub can_send: bool,
}

/// A subagent, workflow or background command started by Claude.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskInfo {
    /// The id of the tool call that started it, or its own id if there was none.
    pub key: String,
    pub kind: TaskKind,
    /// Short description given by Claude.
    pub title: String,
    /// Such as `general-purpose` or `Explore`.
    pub agent_type: Option<String>,
    pub model: Option<String>,
    pub state: TaskState,
    /// Claude carries on without waiting for it.
    pub background: bool,
    /// What it is doing now, while running.
    pub activity: Option<String>,
    pub tool_count: u32,
    pub started_at_ms: Option<u64>,
    pub ended_at_ms: Option<u64>,
}

/// Something that is at work right now, see [`ChatEvent::Working`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkingTask {
    /// Only an active run of this daemon can stop an identified task.
    #[serde(default)]
    pub can_stop: bool,
    #[serde(flatten)]
    pub task: TaskInfo,
    /// The agents of a workflow that are at work. Their `agent_type` is the phase, if there
    /// is one, and their `kind` is `other`, as messages cannot reach them.
    #[serde(default)]
    pub agents: Vec<TaskInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Agent,
    Workflow,
    Command,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Running,
    Completed,
    Failed,
    Stopped,
    /// The transcript ends without a result, for example after a crash.
    Unknown,
}

/// How much of the model's context window a chat fills.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    /// Input, cached input and output tokens of the last main-thread request.
    pub used_tokens: u64,
    /// `None` until a run with this model has reported its size.
    pub window_tokens: Option<u64>,
}

// ---------------------------------------------------------------- run options

/// How to run a prompt. Omitted values use the agent's defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOptions {
    /// Only reduces authority. The daemon checks its current mode again at start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask_first: bool,
    /// An alias or model name for the selected agent.
    #[serde(default)]
    pub model: Option<String>,
    /// An effort offered for that model.
    #[serde(default)]
    pub effort: Option<String>,
    /// Plan only, without changing anything. There is deliberately no way to ask for
    /// more permissions than the daemon's own setting.
    #[serde(default)]
    pub plan: bool,
    /// Request Fast for this Codex prompt only, when the model supports it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
}

/// A review always runs in a fresh chat, even when the same agent is selected.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReviewRequest {
    pub agent: Agent,
    #[serde(default)]
    pub target: ReviewTarget,
    #[serde(default)]
    pub focus: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ReviewTarget {
    #[default]
    UncommittedChanges,
    BaseBranch {
        branch: String,
    },
    Commit {
        sha: String,
    },
}

/// `GET /api/options`: what the prompt box can offer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromptOptions {
    /// Whether this agent can be switched to manual approvals from the daemon default.
    #[serde(default)]
    pub claude_manual: bool,
    #[serde(default)]
    pub codex_manual: bool,
    #[serde(default)]
    pub codex: bool,
    pub models: Vec<ModelOption>,
    pub efforts: Vec<String>,
    /// From the user's Claude settings, if set there.
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelOption {
    /// For [`RunOptions::model`].
    pub value: String,
    pub label: String,
}

/// One entry of GET /api/codex/models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexModel {
    pub value: String,
    pub label: String,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    pub is_default: bool,
    #[serde(default)]
    pub fast: bool,
}

impl CodexModel {
    pub fn selected<'a>(models: &'a [Self], value: Option<&str>) -> Option<&'a Self> {
        match value {
            Some(value) => models.iter().find(|m| m.value == value),
            None => models
                .iter()
                .find(|m| m.is_default)
                .or_else(|| models.first()),
        }
    }
}

// ---------------------------------------------------------------- uploads

/// Largest body of `POST /api/uploads`, which is the attachment itself.
pub const MAX_UPLOAD_BYTES: usize = 10 << 20;
pub const MAX_PROMPT_IMAGES: usize = 10;

/// Answer to `POST /api/uploads`. `GET` and `DELETE /api/uploads/{id}` read and remove the
/// image. The daemon deletes it by itself after a week, or sooner if space runs out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Upload {
    pub id: String,
}

/// The image types that can be uploaded. The content decides, not what a client says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl ImageKind {
    pub const ALL: [Self; 4] = [Self::Png, Self::Jpeg, Self::Gif, Self::Webp];

    pub fn sniff(bytes: &[u8]) -> Option<Self> {
        match bytes {
            [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some(Self::Png),
            [0xff, 0xd8, 0xff, ..] => Some(Self::Jpeg),
            [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some(Self::Gif),
            [
                b'R',
                b'I',
                b'F',
                b'F',
                _,
                _,
                _,
                _,
                b'W',
                b'E',
                b'B',
                b'P',
                ..,
            ] => Some(Self::Webp),
            _ => None,
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Gif => "gif",
            Self::Webp => "webp",
        }
    }
}

/// The longest prompt that can be sent or saved.
pub const MAX_PROMPT_BYTES: usize = 1 << 20;

// ---------------------------------------------------------------- quick prompts

pub const MAX_SAVED_PROMPTS: usize = 5;
/// In characters.
pub const MAX_PROMPT_LABEL: usize = 60;

/// `GET /api/prompts`, also the answer to a `PUT`. Shared by all devices.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompts {
    /// Changes whenever `saved` does.
    pub revision: u64,
    pub saved: Vec<SavedPrompt>,
    /// Distinct prompts sent in any folder, the latest first; no slash commands.
    pub recent: Vec<RecentPrompt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPrompt {
    /// Given by the daemon; send 0 for a new prompt.
    #[serde(default)]
    pub id: u64,
    /// May be empty.
    #[serde(default)]
    pub label: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentPrompt {
    pub text: String,
    /// Only the start of a long prompt was kept.
    #[serde(default)]
    pub truncated: bool,
}

/// `PUT /api/prompts`: the whole new list, in order. Answered with 409 and no change
/// unless `revision` is the current one, so that no device overwrites what it has not seen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavePrompts {
    pub revision: u64,
    pub saved: Vec<SavedPrompt>,
}

// ---------------------------------------------------------------- schedule

/// How many scheduled prompts there can be, those already sent included.
pub const MAX_JOBS: usize = 50;

/// A prompt that the daemon sends by itself. `GET /api/jobs` lists them, as do the answers to
/// the other requests: `POST /api/jobs` adds one, or replaces the one with the same `id`;
/// `DELETE /api/jobs/{id}` removes one; `POST /api/jobs/{id}/run` sends one now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    /// Jobs saved before agent selection always run with Claude.
    #[serde(default)]
    pub agent: Agent,
    /// Given by the daemon; send 0 for a new one.
    #[serde(default)]
    pub id: u64,
    pub folder: String,
    /// The chat it goes to; `None` for a new chat each time.
    #[serde(default)]
    pub session_id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub options: RunOptions,
    pub when: When,
    #[serde(default)]
    pub paused: bool,
    /// Missed before takeover. Only an explicit decision advances this occurrence.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub overdue: bool,
    /// Decided by the daemon; `None` if it will not be sent by itself any more.
    #[serde(default)]
    pub next_ms: Option<u64>,
    /// Kept by the daemon.
    #[serde(default)]
    pub last: Option<JobRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum When {
    Once {
        at_ms: u64,
    },
    /// A line as in a crontab, such as `0 9 * * 1-5`, in the time zone of the Mac.
    Cron {
        line: String,
    },
}

/// The last time that a job was due.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRun {
    pub at_ms: u64,
    pub session_id: String,
    /// Why nothing was sent.
    #[serde(default)]
    pub error: Option<String>,
}

// ---------------------------------------------------------------- terminals

/// How many terminals can be open at a time, in all folders together.
pub const MAX_TERMINALS: usize = 8;

/// One entry of `GET /api/terminals`, oldest first. `DELETE /api/terminals/{id}` ends the
/// shell and what runs in it, and answers with the terminals that are left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalInfo {
    /// For `/ws/terminal?id=`.
    pub id: String,
    /// Where it was started; `None` for the directory that holds all folders.
    pub folder: Option<String>,
    pub opened_at_ms: u64,
    /// A client has it now.
    pub attached: bool,
    /// Tells the terminals of a folder apart, from 1, and is the same on all devices. 0 with
    /// a daemon that does not number them.
    #[serde(default)]
    pub number: u32,
    /// The program that the shell waits for, if any.
    #[serde(default)]
    pub program: Option<String>,
    /// The name of the saved command that it was opened for, if it is not a plain shell.
    #[serde(default)]
    pub command: Option<String>,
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
    Prompt {
        folder: String,
        text: String,
        #[serde(default)]
        options: RunOptions,
        /// Ids of uploaded images, at most [`MAX_PROMPT_IMAGES`]. The text may then be empty.
        #[serde(default)]
        images: Vec<String>,
    },
    /// Says something to Claude while it works; it reads that at its next step. If the run
    /// has ended meanwhile, the daemon answers with an error and the text stays unsent.
    Message {
        text: String,
        #[serde(default)]
        images: Vec<String>,
        /// The [`TaskInfo::key`] of a running subagent that Claude shall pass it on to.
        #[serde(default)]
        to: Option<String>,
    },
    /// Takes back a message that Claude has not read yet. Followed by
    /// [`ChatEvent::Withdrawn`], or by [`ChatEvent::LiveMessage`] if Claude was faster.
    Withdraw {
        id: String,
    },
    /// Has Claude read a waiting message now instead of after its present step. The message
    /// gets a new id by that, see [`LiveMessage::was`].
    SendNow {
        id: String,
    },
    /// Answers the open [`Question`] with this id. The first answer from any client counts;
    /// every later one gets [`ChatEvent::AnswerRefused`].
    Answer {
        id: String,
        answer: Answer,
    },
    Abort,
}

// ---------------------------------------------------------------- questions

/// Something that Claude goes on with only once the user has said so. A question stays open
/// until it is answered or withdrawn, however long that takes; silence never means yes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Question {
    /// The agent's proposed rule and where it would persist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_rule: Option<String>,
    /// Given by the daemon, unique over all sessions.
    pub id: String,
    pub session_id: String,
    pub folder: String,
    pub asked_at_ms: u64,
    /// The call it is about, if that is known.
    #[serde(default)]
    pub tool_use_id: Option<String>,
    /// The subagent that asks; none if it is Claude itself.
    #[serde(default)]
    pub agent: Option<Asker>,
    /// Set if the session is not one of the daemon's own runs.
    #[serde(default)]
    pub elsewhere: Option<Elsewhere>,
    pub about: About,
}

/// Where a session runs that somebody else has started. Claude Code still asks by itself
/// there, so an answer from here is not the only one that counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Elsewhere {
    pub place: Window,
    /// The question is open there at the same time, and the first answer counts.
    pub asks_too: bool,
    /// How long it stays open here. After that Claude Code goes on as it would without the
    /// daemon.
    pub limit_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Window {
    /// The panel of the extension for VS Code and its relatives.
    Editor,
    Terminal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asker {
    /// The [`TaskInfo::key`], if the subagent is known.
    #[serde(default)]
    pub key: Option<String>,
    /// May be empty.
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub agent_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum About {
    /// May Claude use this tool with this input?
    Tool {
        name: String,
        /// Only for display: what runs is the daemon's own copy.
        input: Value,
        /// `input` was too large and is not complete.
        #[serde(default)]
        is_cut: bool,
        /// What Claude says that it does.
        #[serde(default)]
        description: Option<String>,
        /// Why Claude Code asks.
        #[serde(default)]
        reason: Option<String>,
    },
    /// May Claude carry out this plan, in Markdown?
    Plan {
        plan: String,
        /// What a yes accepts besides, by its name, such as permissions that go with the plan.
        #[serde(default)]
        others: BTreeMap<String, String>,
    },
    /// Claude wants to know something.
    Choices { questions: Vec<Choice> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    #[serde(default)]
    pub mcp: bool,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub fixed: bool,
    /// Also the key of the answer in [`Answer::Allow`].
    pub question: String,
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub options: Vec<ChoiceOption>,
    #[serde(default, alias = "multiSelect")]
    pub multi_select: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChoiceOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
    /// What it would look like, as plain text.
    #[serde(default)]
    pub preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Answer {
    /// Only valid when a specific persistent rule was offered.
    AllowAlways,
    Allow {
        /// One for each question of [`About::Choices`], by its text. Several chosen labels
        /// are joined with `, `; the user may also write something else. Otherwise empty.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        answers: BTreeMap<String, String>,
    },
    Deny {
        /// What Claude shall do instead.
        #[serde(default)]
        message: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionOutcome {
    Allowed,
    Denied,
    /// No answer is wanted any more, for example because the run was stopped or somebody has
    /// answered where the session runs. Nothing was allowed from here.
    Withdrawn,
}

/// A turn that was still running when the previous daemon stopped.
/// These messages are for review only. They never enter the live queue on load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterruptedRun {
    pub run_id: u64,
    pub session_id: String,
    pub folder: String,
    pub title: Option<String>,
    pub started_ms: u64,
    pub messages: Vec<LiveMessage>,
}

/// Only the saved text can be sent, as a fresh prompt in its original chat.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Recovery {
    Send { message_id: String },
    Drop { message_id: String },
    Dismiss { run_id: u64, session_id: String },
}

/// Something the user said during a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveMessage {
    /// Given by the daemon, unique within the session.
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub images: Vec<String>,
    /// The key and title of the subagent it was for.
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub to_title: Option<String>,
    /// The id under which it was sent first, if Claude was to read it at once after all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was: Option<String>,
}

/// `POST /api/sessions/{id}/btw`: a side question about a chat, which leaves no trace in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideQuestion {
    pub folder: String,
    pub question: String,
    /// What was asked and answered on the side before, oldest first. The daemon keeps
    /// nothing of it, and uses only as much of the end as is sensible.
    #[serde(default)]
    pub earlier: Vec<SideExchange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideExchange {
    pub question: String,
    pub answer: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideAnswer {
    pub text: String,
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
        /// Ids of uploaded images.
        #[serde(default)]
        images: Vec<String>,
    },
    /// All messages that Claude has not read yet; replaces the earlier list. What is still
    /// on it when the run ends was never read.
    Waiting {
        messages: Vec<LiveMessage>,
        /// Whether the daemon knows [`ChatCommand::Withdraw`] and [`ChatCommand::SendNow`].
        #[serde(default)]
        can_change: bool,
    },
    /// The message with this id was taken back: Claude has not read it and never will. Comes
    /// before the list without it.
    Withdrawn {
        id: String,
    },
    /// Outside any run: the message with this id stays as it is, or is not there any more.
    ChangeRefused {
        id: String,
        message: String,
    },
    /// Claude has read this one, at this point of the run.
    LiveMessage {
        message: LiveMessage,
    },
    /// Claude waits for an answer. Several can be open at once.
    Question {
        question: Question,
    },
    /// The question with this id is not open any more. Unknown ids can be ignored.
    QuestionClosed {
        id: String,
        outcome: QuestionOutcome,
    },
    /// Only to the client that sent the [`ChatCommand::Answer`], outside any run: it did not
    /// count.
    AnswerRefused {
        id: String,
        message: String,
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
        /// Raster image data URLs from tool output, never external addresses.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pictures: Vec<String>,
        is_error: bool,
        truncated: bool,
        parent_tool_use_id: Option<String>,
    },
    /// The model answering this run, once the CLI has said so.
    Model {
        model: String,
    },
    Context {
        context: ContextUsage,
    },
    /// Claude finished thinking for this long.
    Thought {
        duration_ms: u64,
    },
    /// The full current state of a task; replaces an earlier one with the same `key`.
    Task {
        task: TaskInfo,
    },
    /// All that is at work in the session now, whether a run of ours or another Claude
    /// process has started it; replaces the earlier list. Sent soon after connecting and at
    /// every change, always outside a run.
    Working {
        tasks: Vec<WorkingTask>,
    },
    /// What Claude is doing now; replaces the earlier one. Within a run it is about the run.
    /// With `run_id == 0` it is about a Claude process outside this daemon that has the
    /// session open; it is then sent on connect too, unless that process is idle.
    Activity {
        activity: Activity,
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
pub struct Activity {
    pub state: ActivityState,
    /// When the present turn began, while Claude works on it. `None` if that is not known.
    #[serde(default)]
    pub since_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityState {
    Idle,
    Working,
    /// For an answer or a permission from the user.
    Waiting,
    /// The turn is over, and what Claude has started in the background goes on.
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Idle,
}

// ---------------------------------------------------------------- Web Push

/// `GET /api/push`: what a browser needs to subscribe.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PushKey {
    pub public_key: String,
}

/// `POST /api/push`: a browser's subscription, as its `toJSON` gives it. Posting it again
/// is fine. No body in the answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PushDevice {
    pub endpoint: String,
    pub keys: PushDeviceKeys,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PushDeviceKeys {
    pub p256dh: String,
    pub auth: String,
}

/// `DELETE /api/push` ends a subscription and `POST /api/push/test` tries it. No body in
/// the answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PushTarget {
    pub endpoint: String,
}

// ---------------------------------------------------------------- Devices

/// What the token of a device begins with, unlike the main one in the configuration.
pub const DEVICE_TOKEN_PREFIX: &str = "device-";

/// `POST /api/devices`, only with the main token: signs in a device.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct NewDevice {
    pub name: String,
    /// The token that the device would like: the prefix and 64 random hex digits. Asking again
    /// with the same one, as after a lost answer, makes no second entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// The answer to it, and the only time that the token is shown.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceToken {
    pub id: String,
    pub token: String,
}

/// One entry of `GET /api/devices`: the one that asks, then the others, last seen first.
/// `DELETE /api/devices/{id}` signs one out, `this` being the one that asks, and
/// `DELETE /api/devices` all others. Both answer with the devices that are left.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub created_ms: u64,
    pub seen_ms: u64,
    /// Heard from just now, as while its page is open.
    pub is_active: bool,
    pub is_this: bool,
}

// ---------------------------------------------------------------- WS /ws/events

/// What a client may send on the events socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DashboardCommand {
    /// The user has opened this chat, or uses it. Takes its flag down. None says nothing;
    /// older pages send it.
    Viewing { session_id: Option<String> },
    /// Visible on this connection. Independent of the unread flag.
    Watching { session_id: Option<String> },
}

/// Dashboard-wide pushes. After `Lagged` or a reconnect the client refetches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DashboardEvent {
    InterruptedChanged,
    BrainChanged,
    AgentsChanged,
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
    CodexUsageUpdate {
        usage: UsageSnapshot,
    },
    /// Sent exactly once per run, after it is over; never replayed.
    RunFinished {
        #[serde(default)]
        quiet: bool,
        folder: String,
        session_id: String,
        run_id: u64,
        is_error: bool,
        /// Stopped by the user or by the daemon shutting down.
        aborted: bool,
    },
    /// A chat waits for the user from now on. Sent once per question and never replayed; the
    /// chat socket has the question itself.
    QuestionAsked {
        folder: String,
        session_id: String,
        question_id: String,
        /// What the chat is about, if known.
        title: Option<String>,
        /// What it is about, in one short line.
        summary: String,
        /// A subagent asks, not Claude itself. Such a question makes no sound.
        #[serde(default)]
        by_subagent: bool,
    },
    /// Sent once for each [`Self::QuestionAsked`], when it is answered or withdrawn.
    QuestionClosed {
        folder: String,
        session_id: String,
        question_id: String,
        outcome: QuestionOutcome,
    },
    /// The saved or recent prompts have changed; fetch them again.
    PromptsChanged,
    /// The scheduled prompts have changed; fetch them again.
    JobsChanged,
    /// A terminal was opened, ended, gained or lost its client, or runs another program;
    /// fetch the list again.
    TerminalsChanged,
    /// Something in [`RunPage`] has changed; fetch it again.
    CommandsChanged {
        folder: String,
    },
    /// Whether the Mac is kept awake has changed; fetch it again.
    AwakeChanged,
    /// Something in [`WakeStatus`] has changed; fetch it again.
    WakeChanged,
    /// `GET /api/update` has news.
    UpdateChanged,
    /// `GET /api/storage` has news: a measurement is done, something was cleared, or the
    /// disk is nearly full or no longer.
    StorageChanged,
    Lagged,
}

// ---------------------------------------------------------------- Waking the Mac

/// `GET /api/wake`, which looks anew whether it is allowed, and the answer to a `PUT` of
/// [`SetWake`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WakeStatus {
    /// Whether the user has allowed the daemon to wake the Mac, with `command`.
    pub allowed: bool,
    /// The user's choice. It counts once it is allowed.
    pub on: bool,
    /// When the Mac wakes next for a scheduled prompt.
    #[serde(default)]
    pub next_ms: Option<u64>,
    /// Why the Mac may not wake in time.
    #[serde(default)]
    pub problem: Option<String>,
    /// To be run once in a terminal on the Mac.
    pub command: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStep {
    #[default]
    Idle,
    /// Chats go on meanwhile.
    Building,
    /// Built. It waits until nothing runs.
    Waiting,
    /// The daemon is about to be replaced.
    Installing,
}

/// What an update has to replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateKind {
    /// The daemon too. It waits until nothing runs, and cockpit restarts.
    #[default]
    Full,
    /// Only the page. Nothing waits and nothing is interrupted.
    Screen,
    /// Nothing that is installed, such as documentation. Only the commit is noted.
    Docs,
}

/// `GET /api/update`, and the answer to a `PUT` of [`SetUpdate`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UpdateStatus {
    /// `None` if cockpit was not installed from a Git checkout. Then it cannot update itself.
    pub installed: Option<InstalledVersion>,
    /// What `main` has and the installed version has not: the first lines of the newest
    /// commits.
    pub changes: Vec<String>,
    /// How many there are, also those that `changes` leaves out.
    pub count: usize,
    /// What these commits change. An older daemon knows only the full update.
    #[serde(default)]
    pub kind: UpdateKind,
    pub step: UpdateStep,
    /// What runs now, which an update lets finish.
    pub running: Vec<String>,
    /// Why the last update did not happen.
    pub problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct InstalledVersion {
    /// Short.
    pub commit: String,
    pub subject: String,
    pub date_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetUpdate {
    /// False cancels it, until it is being installed.
    pub on: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetWake {
    pub on: bool,
}

// ---------------------------------------------------------------- The Mac itself

/// The most text that goes through `/api/mac/clipboard` at once.
pub const MAX_CLIPBOARD_BYTES: usize = 1 << 20;
/// On battery below this, the Mac is no longer kept awake.
pub const LOW_BATTERY_PERCENT: u8 = 15;

/// How long the Mac is to stay awake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AwakeFor {
    #[default]
    Off,
    OneHour,
    FourHours,
    UntilOff,
}

/// Why the Mac is no longer kept awake, if neither the user nor the time ended it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AwakeEnd {
    LowBattery,
    /// macOS would not have it, or somebody ended the process that does it.
    Failed,
}

/// `GET /api/mac/awake`, and the answer to a `PUT` of [`SetAwake`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct KeepAwake {
    pub choice: AwakeFor,
    /// Only with a choice that ends by itself.
    pub until_ms: Option<u64>,
    pub ended: Option<AwakeEnd>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetAwake {
    pub choice: AwakeFor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Battery {
    pub percent: u8,
    pub on_power: bool,
    pub charging: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressure {
    Normal,
    High,
    Critical,
}

/// `GET /api/mac`. What cannot be found out is `None`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MacStatus {
    pub awake: KeepAwake,
    /// Also `None` on a Mac without one.
    pub battery: Option<Battery>,
    pub disk_free: Option<u64>,
    pub disk_total: Option<u64>,
    pub memory_pressure: Option<MemoryPressure>,
    /// How much of the memory can still be used.
    pub memory_free_percent: Option<u8>,
    pub memory_total: Option<u64>,
    /// Over the last minute. As many as there are cores means that all are busy.
    pub load: Option<f64>,
    pub cores: usize,
    /// `None` where the sensors cannot be read.
    #[serde(default)]
    pub temperature: Option<Temperature>,
    pub booted_ms: Option<u64>,
    /// The user's own that listen on a TCP port, by port.
    pub servers: Vec<MacProcess>,
    /// Others that need the most CPU or memory.
    pub busiest: Vec<MacProcess>,
}

/// In degrees Celsius.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Temperature {
    /// The average of the processor's cores. Without `hottest` it is a sensor near them.
    pub chip: f32,
    /// The hottest place of the cores.
    #[serde(default)]
    pub hottest: Option<f32>,
    pub disk: Option<f32>,
    pub battery: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MacProcess {
    pub pid: i32,
    /// Tells it from a later process with the same pid.
    pub started_ms: Option<u64>,
    /// Never its arguments, which may hold secrets.
    pub name: String,
    pub ports: Vec<u16>,
    /// The folder it runs in, with `~` for the home folder.
    pub folder: Option<String>,
    pub cpu_percent: f32,
    pub memory: u64,
    /// Why it cannot be stopped from here, if so.
    pub kept: Option<String>,
}

/// Body of `POST /api/mac/stop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopProcess {
    pub pid: i32,
    pub started_ms: u64,
    /// SIGKILL, for one that is still there after it was asked to end.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stopped {
    /// Otherwise it is still busy with ending, or ignores the request.
    pub gone: bool,
}

/// `GET` and `PUT /api/mac/clipboard`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardText {
    pub text: String,
}

/// `GET /api/screen`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenStatus {
    /// Whether Screen Sharing of macOS answers.
    pub is_on: bool,
}

// ---------------------------------------------------------------- WS /ws/screen
//
// Binary frames both ways are the bytes of a connection to Screen Sharing on the Mac (RFB).

/// Close code: Screen Sharing does not answer.
pub const SCREEN_OFF: u16 = 4001;
/// Close code: as many devices as can be look at the screen already.
pub const SCREEN_BUSY: u16 = 4002;

// ---------------------------------------------------------------- WS /ws/terminal
//
// `?folder=&cols=&rows=` starts a shell, `?id=&cols=&rows=` returns to one. Losing the
// socket leaves the shell running for a while; only `TerminalControl::Close` ends it.
// One client at a time: the latest to connect takes the terminal over, unless it gives a
// name of its own (`&client=`). Then it gets one that is in use under another name only with
// `&take=true`, and `TerminalEvent::InUse` without.

/// Text frames from the client. Keystrokes are **binary** frames of raw bytes, and
/// PTY output is always binary, so typed text can never be mistaken for control.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalControl {
    Resize {
        cols: u16,
        rows: u16,
    },
    /// Ends the shell and what runs in it.
    Close,
    /// Whether the user can see this terminal on this connection now. Until it says so,
    /// nobody does. What ends in a terminal that is seen needs no notification.
    Watching {
        on: bool,
    },
}

/// Text frames from the daemon. All but `Attached` are the last one on their socket. The
/// client then closes it, which confirms that it has handled the event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalEvent {
    /// The first frame of a socket that got a terminal. The next binary frame, which may
    /// be empty, holds the recent output for a **reset** screen; live output follows it.
    /// Both are sent again to a client that fell too far behind. The id is no secret
    /// substitute: every request needs the token as well.
    Attached {
        id: String,
    },
    /// The shell is gone. No code if it was killed or closed.
    Exit {
        code: Option<u32>,
    },
    /// No terminal has the requested id, or not any more.
    Unknown,
    /// Another client has taken the terminal over. Do not reconnect by yourself.
    Replaced,
    /// Another client has the terminal and keeps it, see `&take=`.
    InUse,
    Error {
        message: String,
    },
}

/// `GET /api/previews`: the dev sites that run on the Mac, shared ones first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Previews {
    pub sites: Vec<PreviewSite>,
    /// Why none can be shared now, and what to do about it.
    pub problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewSite {
    /// On the Mac's loopback interface.
    pub port: u16,
    /// Absent when nothing was found at the port of a shared site.
    pub program: Option<String>,
    /// Where the program was started.
    pub folder: Option<String>,
    pub share: Option<PreviewShare>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewShare {
    /// Admits one device, once. Every answer has a new one.
    pub link: String,
    pub until_ms: u64,
}

/// `POST /api/previews`. Answers, like `DELETE /api/previews/{port}`, with [`Previews`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharePreview {
    pub port: u16,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn health_defaults_to_mac_for_older_daemons() {
        let old = json!({"status": "ok", "version": "1", "uptime_secs": 0});
        let mut health: Health = serde_json::from_value(old).unwrap();
        assert_eq!(health.host, HostKind::Mac);
        assert_eq!(json!(health)["host"], "mac");
        health.host = HostKind::Server;
        assert_eq!(json!(health)["host"], "server");
        assert_eq!(
            serde_json::from_value::<Health>(json!(health)).unwrap(),
            health
        );
    }

    #[test]
    fn spec_wire_shapes() {
        let c: ChatCommand =
            serde_json::from_value(json!({"type":"prompt","folder":"agave","text":"hi"})).unwrap();
        assert_eq!(
            c,
            ChatCommand::Prompt {
                folder: "agave".into(),
                text: "hi".into(),
                options: RunOptions::default(),
                images: vec![],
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
    fn question_wire_shapes() {
        for (shape, answer) in [
            (
                json!({"decision":"allow"}),
                Answer::Allow {
                    answers: BTreeMap::new(),
                },
            ),
            (
                json!({"decision":"allow","answers":{"Which?":"A, B"}}),
                Answer::Allow {
                    answers: [("Which?".to_owned(), "A, B".to_owned())].into(),
                },
            ),
            (
                json!({"decision":"deny","message":"Use mv"}),
                Answer::Deny {
                    message: Some("Use mv".into()),
                },
            ),
        ] {
            let command = json!({"type":"answer","id":"q","answer":shape});
            let parsed: ChatCommand = serde_json::from_value(command.clone()).unwrap();
            assert_eq!(serde_json::to_value(&parsed).unwrap(), command);
            let id = "q".into();
            assert_eq!(parsed, ChatCommand::Answer { id, answer });
        }
        // Whatever is not clearly an answer is none.
        for shape in [json!({}), json!("allow"), json!({"decision":"Allow"})] {
            let command = json!({"type":"answer","id":"q","answer":shape});
            assert!(serde_json::from_value::<ChatCommand>(command).is_err());
        }
        // As the CLI writes it.
        let choice: Choice = serde_json::from_value(json!({"question":"Which?","header":"H",
            "options":[{"label":"A","description":"a"}],"multiSelect":true}))
        .unwrap();
        assert!(choice.multi_select);
        assert_eq!(serde_json::to_value(&choice).unwrap()["multi_select"], true);
    }

    #[test]
    fn queue_wire_shapes() {
        let id = || "m".to_owned();
        for (command, shape) in [
            (
                ChatCommand::Withdraw { id: id() },
                json!({"type":"withdraw","id":"m"}),
            ),
            (
                ChatCommand::SendNow { id: id() },
                json!({"type":"send_now","id":"m"}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&command).unwrap(), shape);
            assert_eq!(
                serde_json::from_value::<ChatCommand>(shape).unwrap(),
                command
            );
        }
        // As a daemon from before sends it.
        let old = json!({"type":"waiting","messages":[{"id":"m","text":"a"}]});
        let ChatEvent::Waiting {
            messages,
            can_change,
        } = serde_json::from_value(old).unwrap()
        else {
            panic!()
        };
        assert!(!can_change && messages[0].was.is_none());
        let message = serde_json::to_value(&messages[0]).unwrap();
        assert!(message.get("was").is_none());
    }

    #[test]
    fn image_kinds() {
        for (bytes, kind) in [
            (&b"\x89PNG\r\n\x1a\nrest"[..], Some(ImageKind::Png)),
            (b"\xff\xd8\xff\xe0", Some(ImageKind::Jpeg)),
            (b"GIF89a", Some(ImageKind::Gif)),
            (b"GIF87a..", Some(ImageKind::Gif)),
            (b"RIFF\x01\x02\x03\x04WEBPVP8 ", Some(ImageKind::Webp)),
            (b"RIFF\x01\x02\x03\x04WAVE", None),
            (b"<svg xmlns='http://www.w3.org/2000/svg'/>", None),
            (b"\x89PNG", None),
            (b"", None),
        ] {
            assert_eq!(ImageKind::sniff(bytes), kind, "{bytes:?}");
        }
    }

    #[test]
    fn terminal_wire_shapes() {
        let close: TerminalControl = serde_json::from_value(json!({"type":"close"})).unwrap();
        assert_eq!(close, TerminalControl::Close);
        let seen: TerminalControl =
            serde_json::from_value(json!({"type":"watching","on":true})).unwrap();
        assert_eq!(seen, TerminalControl::Watching { on: true });
        for (event, shape) in [
            (
                TerminalEvent::Attached { id: "x".into() },
                json!({"type":"attached","id":"x"}),
            ),
            (TerminalEvent::Unknown, json!({"type":"unknown"})),
            (TerminalEvent::Replaced, json!({"type":"replaced"})),
            (TerminalEvent::InUse, json!({"type":"in_use"})),
        ] {
            assert_eq!(serde_json::to_value(event).unwrap(), shape);
        }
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

/// PUT /api/sessions/{id}/mark
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatMark {
    Pin,
    Unpin,
    Archive,
    Restore,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatHit {
    pub item: String,
    pub excerpt: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatHits {
    pub hits: Vec<ChatHit>,
    pub before: Option<u64>,
}

/// A skill or plugin.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentItem {
    pub id: String,
    pub name: String,
    pub about: String,
    /// None if it cannot be switched from here.
    pub on: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentItemKind {
    Skill,
    Plugin,
}

/// POST /api/folders/{name}/agents
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SwitchAgentItem {
    pub agent: Agent,
    pub kind: AgentItemKind,
    pub id: String,
    pub on: bool,
}

/// Project capabilities, without command bodies, server URLs or credentials.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentInventory {
    pub skills: Vec<AgentItem>,
    pub servers: BTreeMap<String, String>,
    pub plugins: Vec<AgentItem>,
    pub hooks: Vec<String>,
    pub notes: Vec<String>,
    /// None for a file that cannot be safely edited. Empty for a new file.
    pub instructions: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectAgents {
    pub claude: AgentInventory,
    pub codex: Option<AgentInventory>,
}

#[derive(Serialize, Deserialize)]
pub struct EditInstructions {
    pub agent: Agent,
    pub original: String,
    pub text: String,
}

/// POST /api/sessions/{id}/rewind. The preview token binds a confirmation
/// to the history and file contents shown. A successful write returns an undo ID.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Rewind {
    pub count: usize,
    pub files: Vec<String>,
    pub token: String,
    pub session: Option<String>,
}

mod usage;
mod voice;
pub use usage::*;
pub use voice::*;
