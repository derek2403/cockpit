//! Whether a tool call that waited for the user has gone on.

use std::{
    collections::HashSet,
    fs::File,
    io,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::Value;

use super::{
    lines::{self, LineClass},
    parse,
    record::{Block, Content},
};

/// The call can be in the transcript shortly before the question about it is heard of.
const LOOK_BACK: u64 = 256 << 10;

/// Looks for the result of one call in a transcript. Without knowing the id of the call, it
/// goes by the tool and its input.
pub struct CallTrace {
    path: PathBuf,
    start: u64,
    name: String,
    input: Value,
    /// Equal calls that were over before.
    earlier: HashSet<String>,
    read_to: u64,
}

#[derive(Deserialize)]
struct Line {
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    content: Option<Content>,
}

impl CallTrace {
    /// Blocking, like all of this. The transcript need not exist yet.
    pub fn new(path: PathBuf, name: String, input: Value) -> Self {
        let mut trace = Self {
            start: len(&path).saturating_sub(LOOK_BACK),
            path,
            name,
            input,
            earlier: HashSet::new(),
            read_to: 0,
        };
        trace.earlier = trace.finished().unwrap_or_default();
        trace
    }

    pub fn has_result(&mut self) -> bool {
        if len(&self.path) == self.read_to {
            return false;
        }
        self.finished()
            .is_ok_and(|ids| ids.iter().any(|id| !self.earlier.contains(id)))
    }

    /// The ids of all such calls that have a result.
    fn finished(&mut self) -> io::Result<HashSet<String>> {
        let file = File::open(&self.path)?;
        let end = file.metadata()?.len();
        let (mut calls, mut finished) = (HashSet::new(), HashSet::new());
        let wanted = |class| matches!(class, LineClass::ToolResult | LineClass::Candidate);
        // The first line may be cut, and is then skipped as unreadable.
        lines::for_each(&file, self.start.min(end), end, wanted, |line| {
            for block in blocks(line) {
                let same = block.kind == "tool_use"
                    && block.name.as_ref() == Some(&self.name)
                    && block.input.as_ref() == Some(&self.input);
                if let Some(id) = block.id.filter(|_| same) {
                    calls.insert(id);
                }
                if let Some(id) = block.tool_use_id.filter(|id| calls.contains(id)) {
                    finished.insert(id);
                }
            }
            true
        })?;
        self.read_to = end;
        Ok(finished)
    }
}

fn blocks(line: &[u8]) -> Vec<Block> {
    let content = parse::<Line>(line).ok().and_then(|line| line.message);
    match content.and_then(|message| message.content) {
        Some(Content::Blocks(blocks)) => blocks,
        _ => Vec::new(),
    }
}

fn len(path: &Path) -> u64 {
    path.metadata().map_or(0, |meta| meta.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn only_the_result_of_this_very_call_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let add = |line: Value| {
            let mut options = std::fs::OpenOptions::new();
            let mut file = options.append(true).create(true).open(&path).unwrap();
            writeln!(file, "{line}").unwrap();
        };
        let call = |id: &str, command: &str| {
            add(json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","id":id,"name":"Bash","input":{"command":command}}]}}));
        };
        let result = |id: &str| {
            add(json!({"type":"user","message":{"content":[
                {"tool_use_id":id,"type":"tool_result","content":"ok"}]}}));
        };
        let trace = || CallTrace::new(path.clone(), "Bash".into(), json!({"command":"ls"}));
        let mut early = trace();
        assert!(!early.has_result());
        call("a", "ls");
        result("a");
        assert!(early.has_result());

        // The same command as before, asked about again.
        let mut again = trace();
        assert!(!again.has_result());
        call("b", "pwd");
        result("b");
        assert!(!again.has_result());
        call("c", "ls");
        assert!(!again.has_result());
        // Already in the transcript when the question arrives.
        let mut late = trace();
        assert!(!late.has_result());
        result("c");
        assert!(again.has_result() && late.has_result());
    }
}
