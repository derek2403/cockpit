//! Translates `claude --output-format stream-json` lines into chat events.

use std::collections::{HashMap, HashSet};

use protocol::ChatEvent;
use serde::Deserialize;
use tokio::time::Instant;

use crate::{
    messages::TakenBack,
    questions::Request,
    state::now_ms,
    tasks::Tasks,
    transcript::{
        self, Block, Content, MIN_THOUGHT_MS, OpenTask, ToolUseResult, Usage, is_real_model,
        tag_body, trim_input, trim_output,
    },
    usage::RateLimitInfo,
    windows::base_name,
};

#[derive(Debug)]
pub enum Output {
    /// More text for the current block; the caller may batch it.
    Text(String),
    Event(ChatEvent),
    /// Claude has read the message with this id.
    Read(String),
    /// Claude will not read the message with this id.
    Dropped(String),
    /// What became of the request to give a message back.
    TakenBack(TakenBack),
    Commands(Vec<String>, Vec<String>),
    Inventory(Box<protocol::AgentInventory>),
    /// Cumulative main-thread totals; they already include resumed turns and Claude children.
    Accounting(protocol::TokenCounts),
    /// A task notification's own reported total, kept informational because the main-thread
    /// aggregate already includes subagent tokens.
    ChildAccounting {
        child_id: String,
        total_tokens: u64,
    },
    Limits(RateLimitInfo),
    /// Claude waits for an answer to this.
    Ask(Request),
    /// It does not wait for the one to the request with this id any more.
    Withdrawn(String),
    /// How much of its window the main thread fills, after a request to this model.
    Context {
        model: Option<String>,
        used_tokens: u64,
    },
    /// Models and the size of their context windows. A later entry wins.
    Windows(Vec<(String, u64)>),
}

#[derive(Debug, Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: String,
    subtype: Option<String>,
    parent_tool_use_id: Option<String>,
    uuid: Option<String>,
    request_id: Option<String>,
    #[serde(rename = "isReplay")]
    is_replay: Option<bool>,
    event: Option<StreamEvent>,
    message: Option<Message>,
    rate_limit_info: Option<RateLimitInfo>,
    is_error: Option<bool>,
    result: Option<serde_json::Value>,
    errors: Option<Vec<serde_json::Value>>,
    #[serde(rename = "isApiErrorMessage")]
    is_api_error: Option<bool>,
    #[serde(rename = "modelUsage")]
    model_usage: Option<HashMap<String, ModelUsage>>,
    tool_use_result: Option<ToolUseResult>,
    thinking_duration_ms: Option<u64>,
    slash_commands: Option<Vec<String>>,
    terminal_slash_commands: Option<Vec<String>>,
    // `system` lines
    model: Option<String>,
    compact_metadata: Option<CompactMetadata>,
    content: Option<Content>,
    attempt: Option<u32>,
    max_retries: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelUsage {
    context_window: Option<u64>,
    canonical_model: Option<String>,
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct CompactMetadata {
    post_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct StreamEvent {
    #[serde(rename = "type", default)]
    kind: String,
    message: Option<Message>,
    content_block: Option<Block>,
    delta: Option<Delta>,
    /// Of `message_delta`, with the final counts.
    usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
struct Delta {
    #[serde(rename = "type", default)]
    kind: String,
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Message {
    id: Option<String>,
    model: Option<String>,
    content: Option<Content>,
    usage: Option<Usage>,
}

/// Which turn a `result` line is about.
#[derive(Debug, Deserialize)]
pub struct Turn {
    num_turns: Option<u64>,
    origin: Option<Origin>,
}

#[derive(Debug, Deserialize)]
struct Origin {
    kind: String,
}

impl Turn {
    /// When a chat was cut off with a subagent at work, the CLI first takes note of the end of
    /// that, with a result of its own, and only then turns to the prompt.
    pub fn is_only_a_note(&self) -> bool {
        self.num_turns == Some(0)
            && matches!(&self.origin, Some(origin) if origin.kind == "task-notification")
    }
}

/// What becomes of a message on the CLI's input.
#[derive(Debug, Deserialize)]
struct Lifecycle {
    command_uuid: String,
    state: String,
}

#[derive(Default)]
pub struct Translator {
    /// The last turn is over and no other has begun.
    idle: bool,
    /// The prompt has had its turn.
    answered: bool,
    current_message: Option<String>,
    /// Messages whose text went out as deltas, so their complete blocks are repeats.
    streamed: HashSet<String>,
    /// Same, for deltas that arrived without a message id.
    streamed_unnamed: bool,
    block_open: bool,
    text_since_result: bool,
    shown_error: Option<String>,
    failed: bool,
    model: Option<String>,
    /// The latest message that is streamed, whose usage arrives at its end.
    metered: Option<String>,
    used_tokens: Option<u64>,
    tasks: Tasks,
}

impl Translator {
    /// Whether the latest result was an error.
    pub fn failed(&self) -> bool {
        self.failed
    }

    pub fn is_idle(&self) -> bool {
        self.idle
    }

    pub fn has_answered(&self) -> bool {
        self.answered
    }

    pub fn tasks(&self) -> &Tasks {
        &self.tasks
    }

    /// The tasks that are running, if that may have changed since the last call.
    pub fn changed_tasks(&mut self) -> Option<Vec<OpenTask>> {
        self.tasks.changed()
    }

    /// When [`Self::due_tasks`] has something next.
    pub fn next_task_due(&self) -> Option<Instant> {
        self.tasks.next_due()
    }

    /// Task progress that was held back to limit its rate.
    pub fn due_tasks(&mut self) -> Vec<ChatEvent> {
        self.tasks.due(Instant::now())
    }

    /// The last word on tasks that the end of the process has cut off.
    pub fn finish_tasks(&mut self, aborted: bool) -> Vec<ChatEvent> {
        self.tasks.finish(aborted, now_ms(), Instant::now())
    }

    /// Lines that are not JSON, or of an unknown type, give nothing.
    pub fn line(&mut self, raw: &[u8]) -> Vec<Output> {
        let Ok(line) = transcript::parse::<Line>(raw) else {
            return Vec::new();
        };
        match line.kind.as_str() {
            "stream_event" if line.parent_tool_use_id.is_none() => {
                line.event.map(|e| self.stream_event(e)).unwrap_or_default()
            }
            "assistant" => self.assistant(line),
            // Repeats what is on the input, once Claude has got it.
            "user" if line.is_replay == Some(true) => {
                line.uuid.map(Output::Read).into_iter().collect()
            }
            "user" => self.tool_results(line),
            "result" => {
                self.answered |= !transcript::parse::<Turn>(raw).is_ok_and(|t| t.is_only_a_note());
                self.result(line)
            }
            "command_lifecycle" => self.lifecycle(raw).into_iter().collect(),
            "rate_limit_event" => line
                .rate_limit_info
                .map(Output::Limits)
                .into_iter()
                .collect(),
            "control_request" => {
                let request = transcript::parse(raw)
                    .inspect_err(|error| tracing::warn!("unreadable request of claude: {error}"))
                    .ok()
                    .or_else(|| line.request_id.map(Request::unreadable));
                request.map(Output::Ask).into_iter().collect()
            }
            "control_cancel_request" => {
                line.request_id.map(Output::Withdrawn).into_iter().collect()
            }
            "control_response" => TakenBack::read(raw)
                .map(Output::TakenBack)
                .into_iter()
                .collect(),
            "system" => {
                let mut out = self.system(line, raw);
                if let Some(child) = child_usage(raw) {
                    out.push(child);
                }
                out
            }
            _ => Vec::new(),
        }
    }

    fn lifecycle(&mut self, raw: &[u8]) -> Option<Output> {
        let report: Lifecycle = transcript::parse(raw).ok()?;
        match report.state.as_str() {
            "started" => {
                self.idle = false;
                Some(Output::Read(report.command_uuid))
            }
            "cancelled" | "discarded" => Some(Output::Dropped(report.command_uuid)),
            _ => None,
        }
    }

    fn stream_event(&mut self, event: StreamEvent) -> Vec<Output> {
        match event.kind.as_str() {
            "message_start" => {
                self.idle = false;
                self.block_open = false;
                let Some(message) = event.message else {
                    self.current_message = None;
                    return Vec::new();
                };
                self.metered.clone_from(&message.id);
                self.current_message = message.id;
                return self.answered_by(message.model).into_iter().collect();
            }
            "message_delta" => return self.context(event.usage).into_iter().collect(),
            "message_stop" => self.current_message = None,
            "content_block_start" => {
                self.block_open = false;
                let Some(block) = event.content_block.filter(|b| b.kind == "text") else {
                    return Vec::new();
                };
                return self.streamed_text(block.text.unwrap_or_default());
            }
            "content_block_delta" => {
                if let Some(Delta {
                    kind,
                    text: Some(text),
                }) = event.delta
                    && kind == "text_delta"
                {
                    return self.streamed_text(text);
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// `TextStart` waits for the first text, so an empty block leaves no trace.
    fn streamed_text(&mut self, text: String) -> Vec<Output> {
        if text.is_empty() {
            return Vec::new();
        }
        match &self.current_message {
            Some(id) => {
                if !self.streamed.contains(id) {
                    self.streamed.insert(id.clone());
                }
            }
            None => self.streamed_unnamed = true,
        }
        self.text_since_result = true;
        let mut out = Vec::with_capacity(2);
        if !std::mem::replace(&mut self.block_open, true) {
            out.push(Output::Event(ChatEvent::TextStart));
        }
        out.push(Output::Text(text));
        out
    }

    /// Notes the model of the main thread; an event if that is news.
    fn answered_by(&mut self, model: Option<String>) -> Option<Output> {
        let model = model.filter(|m| is_real_model(m))?;
        // Messages leave out the variant that the start of the run names.
        if self.model.as_deref().map(base_name) == Some(base_name(&model)) {
            return None;
        }
        self.model = Some(model.clone());
        Some(Output::Event(ChatEvent::Model { model }))
    }

    fn context(&mut self, usage: Option<Usage>) -> Option<Output> {
        self.uses(usage?.context()?)
    }

    fn uses(&mut self, used_tokens: u64) -> Option<Output> {
        if self.used_tokens.replace(used_tokens) == Some(used_tokens) {
            return None;
        }
        Some(Output::Context {
            model: self.model.clone(),
            used_tokens,
        })
    }

    fn assistant(&mut self, line: Line) -> Vec<Output> {
        let Some(message) = line.message else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(parent) = &line.parent_tool_use_id {
            if let Some(model) = message.model.filter(|m| is_real_model(m)) {
                self.tasks.model_used(parent, &model);
            }
        } else {
            out.extend(self.answered_by(message.model));
            // The counts here are early ones, so only messages without a stream use them.
            if message.id.is_none() || message.id != self.metered {
                out.extend(self.context(message.usage));
            }
        }
        let blocks = match message.content {
            Some(Content::Blocks(blocks)) => blocks,
            Some(Content::Text(_)) | None => return out,
        };
        let mut thought = line
            .thinking_duration_ms
            .filter(|&ms| ms >= MIN_THOUGHT_MS && line.parent_tool_use_id.is_none());
        let has_text = blocks.iter().any(|b| b.kind == "text");
        let already_streamed = message.id.is_some_and(|id| self.streamed.contains(&id))
            || (has_text && std::mem::take(&mut self.streamed_unnamed));
        for block in blocks {
            match block.kind.as_str() {
                "thinking" => {
                    out.extend(
                        thought
                            .take()
                            .map(|duration_ms| Output::Event(ChatEvent::Thought { duration_ms })),
                    );
                }
                "text" if line.parent_tool_use_id.is_none() && !already_streamed => {
                    let Some(text) = block.text.filter(|t| !t.trim().is_empty()) else {
                        continue;
                    };
                    self.block_open = false;
                    if line.is_api_error == Some(true) {
                        out.push(self.error(text));
                    } else {
                        self.text_since_result = true;
                        out.push(Output::Event(ChatEvent::TextStart));
                        out.push(Output::Text(text));
                    }
                }
                "tool_use" => {
                    let Some(id) = block.id else { continue };
                    let name = block.name.unwrap_or_default();
                    self.block_open &= line.parent_tool_use_id.is_some();
                    self.tasks
                        .tool_used(&id, &name, line.parent_tool_use_id.as_deref());
                    out.push(Output::Event(ChatEvent::ToolUse {
                        id,
                        name,
                        input: trim_input(block.input.unwrap_or_default()),
                        parent_tool_use_id: line.parent_tool_use_id.clone(),
                    }));
                }
                _ => {}
            }
        }
        out
    }

    fn result(&mut self, mut line: Line) -> Vec<Output> {
        self.idle = true;
        let mut out = Vec::new();
        if let Some(usage) = line.model_usage.as_ref() {
            let totals = usage
                .values()
                .fold(protocol::TokenCounts::default(), |sum, model| {
                    sum.saturating_add(protocol::TokenCounts {
                        input: model.input_tokens,
                        output: model.output_tokens,
                        cache_read: model.cache_read_input_tokens,
                        cache_write: model.cache_creation_input_tokens,
                        ..Default::default()
                    })
                });
            if totals.total() > 0 {
                out.push(Output::Accounting(totals));
            }
        }
        out.extend(self.windows(line.model_usage.take()));
        out.extend(self.outcome(line));
        out
    }

    fn windows(&self, usage: Option<HashMap<String, ModelUsage>>) -> Option<Output> {
        let mut usage: Vec<_> = usage?.into_iter().collect();
        // With two variants of one model, the one of the main thread counts.
        usage.sort_by_key(|(name, _)| (Some(name) == self.model.as_ref(), name.clone()));
        let windows: Vec<_> = usage
            .into_iter()
            .filter_map(|(name, usage)| {
                let tokens = usage.context_window.filter(|&tokens| tokens > 0)?;
                Some([Some(name), usage.canonical_model].map(|name| Some((name?, tokens))))
            })
            .flatten()
            .flatten()
            .collect();
        (!windows.is_empty()).then_some(Output::Windows(windows))
    }

    fn outcome(&mut self, line: Line) -> Vec<Output> {
        self.failed = line.is_error == Some(true);
        self.block_open = false;
        let had_text = std::mem::take(&mut self.text_since_result);
        let result = line
            .result
            .as_ref()
            .and_then(|r| r.as_str())
            .unwrap_or_default()
            .trim();
        if !self.failed {
            // A later failure is news again.
            self.shown_error = None;
            // Slash commands answer only here.
            if had_text || result.is_empty() {
                return Vec::new();
            }
            return vec![
                Output::Event(ChatEvent::TextStart),
                Output::Text(result.to_owned()),
            ];
        }
        let errors: Vec<&str> = line
            .errors
            .iter()
            .flatten()
            .filter_map(|e| e.as_str())
            .collect();
        // The CLI's word to its makers when a turn is interrupted. It says nothing to others.
        let is_noise = |error: &&str| error.starts_with("[ede_diagnostic]");
        if !errors.is_empty() && errors.iter().all(is_noise) {
            let text = "Stopped before Claude had finished.".to_owned();
            self.shown_error = Some(text.clone());
            return vec![Output::Event(ChatEvent::Notice { text })];
        }
        let errors: Vec<&str> = errors.into_iter().filter(|e| !is_noise(e)).collect();
        let message = if !errors.is_empty() {
            errors.join("\n")
        } else if !result.is_empty() {
            result.to_owned()
        } else {
            format!(
                "Claude stopped: {}",
                line.subtype.as_deref().unwrap_or("unknown error")
            )
        };
        if self.shown_error.as_deref() == Some(message.as_str()) {
            return Vec::new();
        }
        vec![self.error(message)]
    }

    fn error(&mut self, message: String) -> Output {
        self.shown_error = Some(message.clone());
        Output::Event(ChatEvent::Error { message })
    }

    fn tool_results(&mut self, line: Line) -> Vec<Output> {
        let Some(Content::Blocks(blocks)) = line.message.and_then(|m| m.content) else {
            return Vec::new();
        };
        let mut report = line.tool_use_result;
        let mut out = Vec::new();
        for block in blocks.into_iter().filter(|b| b.kind == "tool_result") {
            let Some(tool_use_id) = block.tool_use_id else {
                continue;
            };
            let (content, pictures) = Content::tool_output(block.content);
            let (content, truncated) = trim_output(content);
            let task = report.take().and_then(|report| {
                self.tasks
                    .result(&tool_use_id, report, now_ms(), Instant::now())
            });
            out.push(Output::Event(ChatEvent::ToolResult {
                pictures,
                tool_use_id,
                content,
                is_error: block.is_error == Some(true),
                truncated,
                parent_tool_use_id: line.parent_tool_use_id.clone(),
            }));
            out.extend(task.map(Output::Event));
        }
        out
    }

    fn system(&mut self, line: Line, raw: &[u8]) -> Vec<Output> {
        let subtype = line.subtype.as_deref().unwrap_or_default();
        if subtype.starts_with("task_") {
            let events = transcript::parse(raw)
                .map(|report| self.tasks.report(report, now_ms(), Instant::now()));
            return events
                .unwrap_or_default()
                .into_iter()
                .map(Output::Event)
                .collect();
        }
        if subtype == "init" {
            self.idle = false;
            let commands = line.slash_commands.map(|names| {
                Output::Commands(names, line.terminal_slash_commands.unwrap_or_default())
            });
            let inventory =
                crate::inventory::init(raw).map(|info| Output::Inventory(Box::new(info)));
            return commands
                .into_iter()
                .chain(inventory)
                .chain(self.answered_by(line.model))
                .collect();
        }
        let compacted = line.compact_metadata.as_ref().and_then(|c| c.post_tokens);
        let notice = system_notice(line).map(|text| Output::Event(ChatEvent::Notice { text }));
        let context = compacted.and_then(|tokens| self.uses(tokens));
        notice.into_iter().chain(context).collect()
    }

    /// Whether the user has been told about a failure.
    pub fn has_shown_error(&self) -> bool {
        self.shown_error.is_some()
    }
}

fn system_notice(line: Line) -> Option<String> {
    match line.subtype.as_deref()? {
        "compact_boundary" => Some("Conversation compacted".to_owned()),
        "api_retry" => Some(match (line.attempt, line.max_retries) {
            (Some(n), Some(max)) => format!("API error, retrying ({n} of {max})"),
            _ => "API error, retrying".to_owned(),
        }),
        "local_command_output" => {
            let text = line.content?.into_text();
            let text = tag_body(&text, "local-command-stdout")
                .unwrap_or(&text)
                .trim();
            (!text.is_empty()).then(|| trim_output(text.to_owned()).0)
        }
        _ => None,
    }
}

fn child_usage(raw: &[u8]) -> Option<Output> {
    let value: serde_json::Value = serde_json::from_slice(raw).ok()?;
    if !matches!(
        value["subtype"].as_str()?,
        "task_notification" | "task_progress"
    ) {
        return None;
    }
    let total_tokens = value["usage"]["total_tokens"].as_u64()?;
    let child_id = value["task_id"]
        .as_str()
        .or_else(|| value["tool_use_id"].as_str())
        .or_else(|| value["agent_id"].as_str())?;
    (!child_id.is_empty() && total_tokens > 0).then(|| Output::ChildAccounting {
        child_id: child_id.to_owned(),
        total_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// Renders outputs compactly: `|` starts a text block.
    fn run(lines: &[Value]) -> String {
        let mut t = Translator::default();
        let mut out = String::new();
        for line in lines {
            for output in t.line(line.to_string().as_bytes()) {
                match output {
                    Output::Text(text) => out += &text,
                    Output::Event(ChatEvent::TextStart) => out += "|",
                    Output::Event(ChatEvent::Error { message }) => out += &format!("<E {message}>"),
                    Output::Event(ChatEvent::ToolUse {
                        name,
                        parent_tool_use_id,
                        ..
                    }) => {
                        out += &format!(
                            "<T {name}{}>",
                            if parent_tool_use_id.is_some() {
                                "^"
                            } else {
                                ""
                            }
                        );
                    }
                    Output::Event(ChatEvent::ToolResult { content, .. }) => {
                        out += &format!("<R {content}>")
                    }
                    Output::Event(ChatEvent::Model { model }) => out += &format!("<M {model}>"),
                    Output::Event(ChatEvent::Task { task }) => {
                        out += &format!("<{} {:?} {}>", task.key, task.state, task.tool_count);
                    }
                    Output::Event(other) => out += &format!("<{other:?}>"),
                    Output::Read(id) => out += &format!("<read {id}>"),
                    Output::Dropped(id) => out += &format!("<dropped {id}>"),
                    Output::TakenBack(TakenBack { id, done }) => {
                        out += &format!("<taken back {id} {done:?}>");
                    }
                    Output::Commands(..) | Output::Inventory(..) => {}
                    Output::Accounting(counts) => out += &format!("<usage {}>", counts.total()),
                    Output::ChildAccounting {
                        child_id,
                        total_tokens,
                    } => {
                        out += &format!("<child usage {child_id} {total_tokens}>");
                    }
                    Output::Limits(_) => out += "<L>",
                    Output::Ask(request) => out += &format!("<ask {}>", request.request_id),
                    Output::Withdrawn(id) => out += &format!("<withdrawn {id}>"),
                    Output::Context { model, used_tokens } => {
                        out += &format!("<C {} {used_tokens}>", model.unwrap_or_default());
                    }
                    Output::Windows(windows) => out += &format!("<W {windows:?}>"),
                }
            }
        }
        out
    }

    #[test]
    fn result_accounting_reads_cumulative_claude_cache_and_child_totals() {
        // Invented fake CLI output matching Claude's result.modelUsage schema.
        let line = serde_json::json!({
            "type":"result",
            "is_error":false,
            "modelUsage":{
                "claude-sonnet":{
                    "contextWindow":200000,
                    "inputTokens":11,
                    "outputTokens":7,
                    "cacheReadInputTokens":83,
                    "cacheCreationInputTokens":5
                }
            }
        });
        let mut translator = Translator::default();
        let output = translator.line(line.to_string().as_bytes());
        assert!(output.iter().any(|o| matches!(o, Output::Accounting(counts)
            if *counts == (protocol::TokenCounts { input: 11, output: 7, cache_read: 83, cache_write: 5, ..Default::default() }))));
    }

    #[test]
    fn child_usage_uses_only_reported_totals_without_guessing_categories() {
        let line = json!({
            "type":"system","subtype":"task_notification","task_id":"task-x",
            "usage":{"total_tokens":91}
        });
        let mut translator = Translator::default();
        let output = translator.line(line.to_string().as_bytes());
        assert!(output.iter().any(
            |o| matches!(o, Output::ChildAccounting { child_id, total_tokens }
            if child_id == "task-x" && *total_tokens == 91)
        ));
    }

    #[test]
    fn success_clears_an_earlier_error() {
        let mut t = Translator::default();
        let failed = json!({"type":"result","is_error":true,"errors":["boom"]}).to_string();
        let fine = json!({"type":"result","is_error":false,"result":"ok"}).to_string();
        assert_eq!(t.line(failed.as_bytes()).len(), 1);
        assert_eq!(t.line(failed.as_bytes()).len(), 0);
        t.line(fine.as_bytes());
        assert!(!t.has_shown_error());
        assert_eq!(t.line(failed.as_bytes()).len(), 1);
    }

    fn event(e: Value) -> Value {
        json!({"type":"stream_event","event":e,"parent_tool_use_id":null})
    }

    fn delta(text: &str) -> Value {
        event(json!({"type":"content_block_delta","delta":{"type":"text_delta","text":text}}))
    }

    fn assistant(id: &str, block: Value, parent: Option<&str>) -> Value {
        json!({"type":"assistant","message":{"id":id,"content":[block]},"parent_tool_use_id":parent})
    }

    #[test]
    fn streamed_text_is_not_repeated() {
        let start =
            |id: &str| event(json!({"type":"message_start","message":{"id":id,"content":[]}}));
        let block =
            event(json!({"type":"content_block_start","content_block":{"type":"text","text":""}}));
        let text = |id, text: &str| assistant(id, json!({"type":"text","text":text}), None);
        assert_eq!(
            run(&[
                start("m1"),
                block.clone(),
                delta("he"),
                delta("llo"),
                text("m1", "hello"),
                block.clone(),
                delta("two"),
                text("m1", "two"),
                assistant(
                    "m1",
                    json!({"type":"tool_use","id":"t","name":"Bash","input":{}}),
                    None
                ),
                event(json!({"type":"message_stop"})),
                json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]}}),
                text("m2", "whole"),
                json!({"type":"result","is_error":false,"result":"whole"}),
            ]),
            "|hello|two<T Bash><R ok>|whole"
        );
        assert_eq!(run(&[delta("a"), text("x", "a"), text("y", "b")]), "|a|b");
    }

    #[test]
    fn subagents_only_show_tools() {
        let mut sub = delta("hidden");
        sub["parent_tool_use_id"] = json!("p");
        assert_eq!(
            run(&[
                sub,
                assistant("s", json!({"type":"text","text":"hidden"}), Some("p")),
                assistant(
                    "s",
                    json!({"type":"tool_use","id":"t","name":"Read","input":{}}),
                    Some("p")
                ),
            ]),
            "<T Read^>"
        );
    }

    #[test]
    fn model_and_context_of_the_main_thread() {
        let usage = |output: u64| {
            json!({"input_tokens":1,"cache_read_input_tokens":10,
                "cache_creation_input_tokens":100,"output_tokens":output})
        };
        let answer = |id: &str, model: &str, parent: Option<&str>| {
            let mut line = assistant(id, json!({"type":"thinking","signature":"x"}), parent);
            line["message"]["model"] = model.into();
            line["message"]["usage"] = usage(4);
            line["thinking_duration_ms"] = 1500.into();
            line
        };
        let mut short = answer("m1", "big", None);
        short["thinking_duration_ms"] = 999.into();
        assert_eq!(
            run(&[
                json!({"type":"system","subtype":"init","model":"big[1m]"}),
                event(
                    json!({"type":"message_start","message":{"id":"m1","model":"big","usage":usage(4)}})
                ),
                answer("m1", "big", None),
                short,
                answer("s1", "small", Some("p")),
                event(
                    json!({"type":"message_delta","delta":{"stop_reason":"x"},"usage":usage(1000)})
                ),
                event(json!({"type":"message_stop"})),
                answer("m1", "big", None),
                answer("m2", "other", None),
                answer("e", "<synthetic>", None),
                json!({"type":"system","subtype":"compact_boundary","compact_metadata":{"post_tokens":7}}),
                json!({"type":"result","is_error":false,"result":"","modelUsage":{
                    "other":{"contextWindow":200,"canonicalModel":"canon"},"none":{}}}),
            ]),
            "<M big[1m]><Thought { duration_ms: 1500 }><C big[1m] 1111>\
             <Thought { duration_ms: 1500 }><M other><C other 115><Thought { duration_ms: 1500 }>\
             <Thought { duration_ms: 1500 }><Notice { text: \"Conversation compacted\" }><C other 7>\
             <W [(\"other\", 200), (\"canon\", 200)]>"
        );
    }

    #[test]
    fn a_subagent_from_start_to_end() {
        let system = |subtype: &str, mut fields: Value| {
            fields["type"] = "system".into();
            fields["subtype"] = subtype.into();
            fields["task_id"] = "a".into();
            fields
        };
        assert_eq!(
            run(&[
                assistant(
                    "m",
                    json!({"type":"tool_use","id":"p","name":"Agent","input":{}}),
                    None
                ),
                system(
                    "task_started",
                    json!({"tool_use_id":"p","description":"Look",
                    "task_type":"local_agent","is_backgrounded":false})
                ),
                assistant(
                    "s",
                    json!({"type":"tool_use","id":"t","name":"Read","input":{}}),
                    Some("p")
                ),
                system(
                    "task_updated",
                    json!({"patch":{"status":"completed","end_time":5}})
                ),
                system(
                    "task_notification",
                    json!({"status":"completed","summary":"report"})
                ),
                json!({"type":"user","message":{"content":[
                    {"type":"tool_result","tool_use_id":"p","content":"ok"}]},
                    "tool_use_result":{"status":"completed","totalDurationMs":9,
                        "totalToolUseCount":2,"resolvedModel":"small","content":[{}]}}),
            ]),
            "<T Agent><p Running 0><T Read^><p Completed 1><R ok><p Completed 2>"
        );
        assert_eq!(
            run(&[system(
                "task_notification",
                json!({"status":"stopped","summary":"Lost"})
            )]),
            "<Notice { text: \"Lost\" }>"
        );
    }

    #[test]
    fn results() {
        let error = json!({"type":"result","is_error":true,"errors":["No conversation"]});
        assert_eq!(run(&[error]), "<E No conversation>");
        let noise = "[ede_diagnostic] result_type=user";
        let stopped = json!({"type":"result","is_error":true,"errors":[noise]});
        assert_eq!(
            run(&[stopped]),
            "<Notice { text: \"Stopped before Claude had finished.\" }>"
        );
        let both = json!({"type":"result","is_error":true,"errors":[noise, "Real"]});
        assert_eq!(run(&[both]), "<E Real>");
        assert_eq!(
            run(&[json!({"type":"result","is_error":false,"result":"cost: 1"})]),
            "|cost: 1"
        );
        let api = json!({"type":"assistant","isApiErrorMessage":true,
            "message":{"id":"e","content":[{"type":"text","text":"API Error"}]}});
        assert_eq!(
            run(&[
                api,
                json!({"type":"result","is_error":true,"result":"API Error"})
            ]),
            "<E API Error>"
        );
        assert_eq!(run(&[json!({"type":"mystery"}), json!(3)]), "");
    }
}
