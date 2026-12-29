//! The whole saved conversation, independent of the pages open on a device.
use axum::{
    extract::{Path, Query, State, rejection::QueryRejection},
    http::header,
    response::IntoResponse,
};
use protocol::{Agent, HistoryBody};
use serde::Deserialize;
use std::collections::HashSet;

use crate::{
    codex, folders,
    routes::{ApiFailure, bad_request, blocking, internal, not_open, parsed, resolve, session_id},
    state::Shared,
    transcript,
};

#[derive(Deserialize)]
pub struct Options {
    folder: String,
    #[serde(default)]
    commands: bool,
}

pub async fn export(
    State(state): State<Shared>,
    Path(id): Path<String>,
    query: Result<Query<Options>, QueryRejection>,
) -> Result<impl IntoResponse, ApiFailure> {
    let Options { folder, commands } = parsed(query)?;
    let id = session_id(&id)?;
    let chat = state.chats.get(id);
    if chat.as_ref().is_some_and(|chat| chat.folder != folder) {
        return Err(not_open());
    }
    let _slot = state.scan_slots.acquire().await.map_err(|_| internal())?;
    let cwd = resolve(&state, &folder).await?;
    let text = match chat {
        Some(chat) if chat.agent == Agent::Codex => {
            if !state.trust.is_trusted(&cwd) {
                return Err(bad_request("Trust this folder first"));
            }
            let thread = chat.thread.ok_or_else(empty)?;
            let mut doc = Markdown::new("Codex", commands);
            codex::export(&state, &thread, &mut doc).await?;
            doc.text
        }
        other => {
            let state = state.clone();
            blocking(move || {
                let file = folders::session_files(&state, &cwd)
                    .into_iter()
                    .find(|file| file.id == id)
                    .ok_or_else(|| if other.is_some() { empty() } else { not_open() })?;
                claude(&file.path, commands).map_err(|_| internal())
            })
            .await??
        }
    };
    if text.is_empty() {
        return Err(empty());
    }
    Ok((
        [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
        text,
    ))
}

pub(crate) fn claude(path: &std::path::Path, commands: bool) -> std::io::Result<String> {
    let mut doc = Markdown::new("Claude", commands);
    transcript::export(path, &mut doc)?;
    Ok(doc.text)
}

fn empty() -> ApiFailure {
    bad_request("There are no saved messages yet")
}

pub(crate) struct Markdown {
    agent: &'static str,
    commands: bool,
    pending: HashSet<String>,
    text: String,
}

impl Markdown {
    fn new(agent: &'static str, commands: bool) -> Self {
        Self {
            agent,
            commands,
            pending: HashSet::new(),
            text: String::new(),
        }
    }

    pub fn push(&mut self, body: HistoryBody) {
        match body {
            HistoryBody::User { text, .. } => self.message("You", &text),
            HistoryBody::LiveMessage { message } => self.message("You", &message.text),
            HistoryBody::Assistant { text } => self.message(self.agent, &text),
            HistoryBody::ToolUse {
                name,
                tool_use_id,
                input,
            } if self.commands && name == "Bash" => {
                if let Some(command) = input["command"].as_str() {
                    self.pending.insert(tool_use_id);
                    self.block("sh", command);
                }
            }
            HistoryBody::ToolResult {
                tool_use_id,
                content,
                ..
            } if self.pending.remove(&tool_use_id) && !content.is_empty() => {
                self.block("text", &content);
            }
            _ => {}
        }
    }

    fn message(&mut self, speaker: &str, text: &str) {
        self.text.push_str("## ");
        self.text.push_str(speaker);
        self.text.push_str("\n\n");
        self.text
            .push_str(if text.is_empty() { "[image]" } else { text });
        self.text.push_str("\n\n");
    }

    fn block(&mut self, lang: &str, code: &str) {
        let mut longest = 2;
        let mut n = 0;
        for b in code.bytes() {
            n = if b == b'`' { n + 1 } else { 0 };
            longest = longest.max(n);
        }
        let fence = "`".repeat(longest + 1);
        self.text.push_str(&fence);
        self.text.push_str(lang);
        self.text.push('\n');
        self.text.push_str(code);
        if !code.ends_with('\n') {
            self.text.push('\n');
        }
        self.text.push_str(&fence);
        self.text.push_str("\n\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn commands_are_optional_and_fences_cover_the_longest_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("example.jsonl");
        let output = format!("{}\n`````\n", "a".repeat(32 << 10));
        let lines = [
            json!({"type":"user","message":{"content":"Explain"}}),
            json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","name":"Bash","id":"a","input":{"command":"echo '```'"}},
                {"type":"tool_use","name":"Read","id":"b","input":{}}
            ]}}),
            json!({"type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":"b","content":"other"},
                {"type":"tool_result","tool_use_id":"a","content":output}
            ]}}),
            json!({"type":"assistant","message":{"content":"**Done**"}}),
        ];
        let file: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&path, file).unwrap();
        let render = |commands| {
            let mut doc = Markdown::new("Claude", commands);
            transcript::export(&path, &mut doc).unwrap();
            doc.text
        };
        assert_eq!(
            render(false),
            "## You\n\nExplain\n\n## Claude\n\n**Done**\n\n"
        );
        let full = render(true);
        assert!(full.contains("````sh\necho '```'\n````\n"));
        assert!(full.contains(&format!("``````text\n{output}``````\n")));
        assert!(!full.contains("other"));
    }
}
