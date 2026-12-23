//! Reading Claude Code's `<uuid>.jsonl` transcripts, which can be huge.

mod history;
mod lines;
mod record;
mod summary;

pub use history::{HistoryError, page};
pub use record::{Block, Content, tag_body, trim_input, trim_output};
pub use summary::{Summary, TranscriptCache, title_from_prompt};
