//! Reading Claude Code's `<uuid>.jsonl` transcripts, which can be huge.

mod appended;
mod history;
mod json;
mod lines;
mod record;
mod summary;
mod task;

pub use history::{HistoryError, Page, page};
pub use json::{has_messages, parse};
pub use record::{
    Block, Content, IMAGE_TITLE, MIN_THOUGHT_MS, Usage, is_real_model, tag_body, trim_input,
    trim_output,
};
pub use summary::{Summary, TranscriptCache, title_from_prompt};
pub use task::{ToolUseResult, end_state, short};
