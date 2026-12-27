//! What the CLI saves about subagents: the journal of a workflow, and for each agent a
//! description and a transcript. The latter can be huge, so only its end is read.

use std::{fs, fs::File, io, os::unix::fs::FileExt, path::Path};

use serde::Deserialize;
use serde_json::Value;

use super::{
    record::{Block, Content, Record},
    task::short,
};

/// How much of the end of an agent's transcript is looked at.
const TAIL: u64 = 128 << 10;

/// An agent that a workflow has started.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Started {
    pub agent_id: String,
    key: Option<String>,
    pub label: Option<String>,
    pub phase: Option<String>,
}

/// `journal.jsonl` of a workflow, which goes on when the workflow is resumed.
#[derive(Default)]
pub struct Journal(Vec<Started>);

impl Journal {
    /// Those without an end. An agent that failed for good may be among them.
    pub fn agents(&self) -> &[Started] {
        &self.0
    }

    pub fn line(&mut self, line: &[u8]) {
        #[derive(Deserialize)]
        struct Entry {
            #[serde(rename = "type")]
            kind: String,
            #[serde(flatten)]
            agent: Started,
        }
        let Ok(Entry { kind, agent }) = super::parse(line) else {
            return;
        };
        // The same key again is another attempt at the same work.
        self.0.retain(|known| {
            known.agent_id != agent.agent_id && (known.key.is_none() || known.key != agent.key)
        });
        if kind == "started" {
            self.0.push(agent);
        }
    }
}

/// `agent-<id>.meta.json`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Meta {
    pub description: Option<String>,
    pub agent_type: Option<String>,
    pub model: Option<String>,
    pub finished: Option<bool>,
}

impl Meta {
    pub fn read(path: &Path) -> Self {
        let text = fs::read(path).unwrap_or_default();
        serde_json::from_slice(&text).unwrap_or_default()
    }
}

/// How far an agent has come.
#[derive(Debug, Default, PartialEq)]
pub struct Step {
    /// Its latest tool call.
    pub activity: Option<String>,
    /// It was interrupted, or gave up after an API error.
    pub is_cut_off: bool,
}

/// Blocking.
pub fn last_step(transcript: &Path) -> io::Result<Step> {
    let file = File::open(transcript)?;
    let end = file.metadata()?.len();
    let start = end.saturating_sub(TAIL);
    let mut tail = vec![0; (end - start) as usize];
    file.read_exact_at(&mut tail, start)?;
    let mut lines = tail.split(|&b| b == b'\n');
    if start > 0 {
        // Most likely not a whole one.
        lines.next();
    }
    // What follows the last newline is still being written.
    lines.next_back();
    let mut is_last = true;
    let mut step = Step::default();
    for line in lines.rev() {
        let Ok(record) = super::parse::<Record>(line) else {
            is_last = false;
            continue;
        };
        if !matches!(record.kind.as_str(), "user" | "assistant") {
            continue;
        }
        let failed = record.is_api_error_message == Some(true);
        let content = record.message.and_then(|message| message.content);
        if std::mem::take(&mut is_last) {
            step.is_cut_off = failed || content.as_ref().is_some_and(is_interruption);
        }
        if let Some(Content::Blocks(blocks)) = content {
            step.activity = blocks.iter().rev().find_map(activity);
        }
        if step.activity.is_some() {
            break;
        }
    }
    Ok(step)
}

fn is_interruption(content: &Content) -> bool {
    let is_mark = |text: &str| text.starts_with("[Request interrupted by user");
    match content {
        Content::Text(text) => is_mark(text),
        Content::Blocks(blocks) => blocks
            .iter()
            .any(|b| b.kind == "text" && b.text.as_deref().is_some_and(is_mark)),
    }
}

/// `Run the tests`, or `Read src/main.rs`.
fn activity(block: &Block) -> Option<String> {
    let name = block.name.as_deref().filter(|_| block.kind == "tool_use")?;
    let input = block.input.as_ref();
    let field = |key: &str| {
        let text = input?.get(key).and_then(Value::as_str)?;
        Some(short(text)).filter(|text| !text.is_empty())
    };
    let detail = ["command", "file_path", "path", "pattern", "query", "url"];
    let detail = || Some(format!("{name} {}", detail.into_iter().find_map(field)?));
    field("description")
        .or_else(detail)
        .or_else(|| Some(name.to_owned()))
}

/// Link a completed tool call back to the CLI id in its result.
fn agent_id(parent: &Path, key: &str) -> Option<String> {
    let file = File::open(parent).ok()?;
    let mut lines = super::lines::Backward::new(&file, file.metadata().ok()?.len()).ok()?;
    while let Some((start, end)) = lines.next_range().ok()? {
        if end - start > super::lines::MAX_LINE as u64 {
            continue;
        }
        let line = lines.read(start, end).ok()?;
        if memchr::memmem::find(&line, key.as_bytes()).is_none() {
            continue;
        }
        let Ok(record) = super::parse::<Record>(&line) else {
            continue;
        };
        if let Some(result) = record.tool_use_result
            && let Some(Content::Blocks(blocks)) = record.message.and_then(|m| m.content)
            && blocks.iter().any(|b| b.tool_use_id.as_deref() == Some(key))
        {
            return result.id().map(str::to_owned).or(result.resumed_agent_id);
        }
    }
    None
}

pub(crate) fn child_page(
    parent: &Path,
    key: &str,
    active: Option<String>,
    before: Option<u64>,
) -> Option<super::Page> {
    let id = active.or_else(|| agent_id(parent, key))?;
    if !crate::working::is_file_name(&id) {
        return None;
    }
    let dir = parent.with_extension("");
    let path = dir.join("subagents").join(format!("agent-{id}.jsonl"));
    if dir.is_symlink() || path.parent()?.is_symlink() || path.is_symlink() {
        return None;
    }
    let end = path.metadata().ok()?.len();
    super::history::read_page(&path, end, before, 100, None, true).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn journals() {
        let mut journal = Journal::default();
        let mut line = |text: &str| {
            journal.line(text.as_bytes());
            let ids = journal.agents().iter().map(|a| a.agent_id.clone());
            ids.collect::<Vec<_>>().join(" ")
        };
        line(r#"{"type":"launched"}"#);
        line(r#"{"type":"started","agentId":"a","key":"1","label":"One","phase":"Build"}"#);
        line(r#"{"type":"started","agentId":"b","key":"2"}"#);
        assert_eq!(line(r#"{"type":"started","agentId":"c","#), "a b");
        assert_eq!(line("\0\0{}"), "a b");
        assert_eq!(
            line(r#"{"type":"result","agentId":"a","key":"1","result":{"label":1}}"#),
            "b"
        );
        assert_eq!(line(r#"{"type":"started","agentId":"d","key":"2"}"#), "d");
        assert_eq!(line(r#"{"type":"failed","agentId":"d","key":"2"}"#), "");
    }

    #[test]
    fn the_end_of_a_transcript_tells_the_latest_step() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-a.jsonl");
        let mut text = String::new();
        let mut step = |line: Value| {
            text += &format!("{line}\n");
            fs::write(&path, format!("{text}{{\"type\":\"assist")).unwrap();
            let step = last_step(&path).unwrap();
            (step.activity, step.is_cut_off)
        };
        let call = |name: &str, input: Value| {
            json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","id":"t","name":name,"input":input}]}})
        };
        let read = call("Read", json!({"file_path":"/a/b.rs"}));
        assert_eq!(step(read), (Some("Read /a/b.rs".into()), false));
        let result = json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"t","content":"z".repeat(100_000)}]}});
        assert_eq!(step(result.clone()), (Some("Read /a/b.rs".into()), false));
        assert_eq!(
            step(call(
                "Bash",
                json!({"command":"ls","description":"List it"})
            )),
            (Some("List it".into()), false)
        );
        let error = json!({"type":"assistant","isApiErrorMessage":true,
            "message":{"content":[{"type":"text","text":"API Error"}]}});
        assert_eq!(step(error), (Some("List it".into()), true));
        step(json!({"type":"progress"}));
        let stop = json!({"type":"user","message":{"content":[
            {"type":"text","text":"[Request interrupted by user]"}]}});
        assert_eq!(step(stop), (Some("List it".into()), true));
        assert_eq!(step(result.clone()), (Some("List it".into()), false));
        // Out of sight now.
        assert_eq!(step(result), (None, false));
    }
}
