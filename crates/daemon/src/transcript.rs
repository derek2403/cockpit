//! Reading Claude Code's `<uuid>.jsonl` transcripts, which can be huge.

mod appended;
mod calls;
mod history;
mod json;
mod lines;
mod open;
mod record;
mod subagent;
mod summary;
mod task;
mod turn;

pub use calls::CallTrace;
pub use history::{HistoryError, Page, page};
pub use json::{has_messages, parse};
pub use open::OpenTask;
pub use record::{
    Block, Content, IMAGE_TITLE, MIN_THOUGHT_MS, Usage, is_real_model, tag_body, trim_input,
    trim_input_to, trim_output,
};
pub use subagent::{Meta, Started, Step, last_step};
pub use summary::{Summary, TranscriptCache, title_from_prompt};
pub use task::{ToolUseResult, end_state, short};
pub use turn::{End, Turn, TurnScan, has_running_agents};
