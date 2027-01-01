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
pub(crate) use record::parse_timestamp;
pub use record::{
    Block, Content, IMAGE_TITLE, MIN_THOUGHT_MS, Usage, is_real_model, tag_body, trim_input,
    trim_input_to, trim_output,
};
pub(crate) use subagent::child_page;
pub use subagent::{Meta, Started, Step, last_step};
pub use summary::{Summary, TranscriptCache, title_from_prompt};
pub use task::{ToolUseResult, end_state, short};
pub use turn::{End, Turn, TurnScan, has_running_agents};

/// Walk once from the start. Only the Markdown and one record at a time stay in memory.
pub(crate) fn export(
    path: &std::path::Path,
    doc: &mut crate::markdown::Markdown,
) -> std::io::Result<()> {
    let file = std::fs::File::open(path)?;
    lines::for_each(
        &file,
        0,
        file.metadata()?.len(),
        |class| class != lines::LineClass::Bookkeeping,
        |line| {
            if let Ok(record) = parse::<record::Record>(line) {
                for item in record.items(0, false) {
                    doc.push(item.body);
                }
            }
            true
        },
    )?;
    Ok(())
}
