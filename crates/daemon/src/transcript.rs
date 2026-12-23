//! Reading Claude Code's `<uuid>.jsonl` transcripts, which can be huge.

mod history;
mod json;
mod lines;
mod record;
mod summary;

pub use history::{HistoryError, page};
pub use json::{has_messages, parse};
pub use record::{Block, Content, tag_body, trim_input, trim_output};
pub use summary::{Summary, TranscriptCache, title_from_prompt};
