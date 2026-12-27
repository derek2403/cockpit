//! Transcript records and their conversion to history items.

use std::fmt;

use protocol::{HistoryBody, HistoryItem, LiveMessage};
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;

use super::task::{self, ToolUseResult};
use crate::{messages, uploads};

/// Largest tool output or tool input passed on to clients.
const MAX_TOOL_BYTES: usize = 20 << 10;
const MAX_NOTICE_BYTES: usize = 2 << 10;
const CUT_MARK: &str = "… [truncated]";
/// Shorter thinking is not worth a line.
pub const MIN_THOUGHT_MS: u64 = 1000;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    #[serde(rename = "type")]
    pub kind: String,
    pub subtype: Option<String>,
    pub message: Option<Message>,
    /// Text of a `system` record.
    pub content: Option<Content>,
    pub origin: Option<Origin>,
    pub is_meta: Option<bool>,
    pub is_sidechain: Option<bool>,
    pub is_compact_summary: Option<bool>,
    pub is_api_error_message: Option<bool>,
    pub timestamp: Option<String>,
    pub ai_title: Option<String>,
    pub custom_title: Option<String>,
    pub error: Option<Value>,
    pub retry_attempt: Option<u32>,
    pub max_retries: Option<u32>,
    pub thinking_duration_ms: Option<u64>,
    pub tool_use_result: Option<ToolUseResult>,
    pub compact_metadata: Option<CompactMetadata>,
    pub attachment: Option<Attachment>,
}

#[derive(Debug, Deserialize)]
pub struct Message {
    pub model: Option<String>,
    pub content: Option<Content>,
    pub usage: Option<Usage>,
}

/// Token counts of one request.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

impl Usage {
    /// How much of the context window the request and its answer take up.
    pub fn context(&self) -> Option<u64> {
        let parts = [
            self.input_tokens,
            self.cache_read_input_tokens,
            self.cache_creation_input_tokens,
            self.output_tokens,
        ];
        Some(parts.into_iter().flatten().sum()).filter(|&sum| sum > 0)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactMetadata {
    pub post_tokens: Option<u64>,
}

/// A message that reached Claude in the middle of a turn.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    command_mode: Option<String>,
    prompt: Option<Content>,
    /// The id that the message had on the input.
    #[serde(rename = "source_uuid")]
    source_uuid: Option<String>,
    origin: Option<Origin>,
    is_meta: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct Origin {
    pub kind: Option<String>,
}

/// Message content: a bare string or a list of blocks. Written by hand because an
/// untagged enum would first copy everything, inline images included.
#[derive(Debug)]
pub enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

#[derive(Debug, Deserialize)]
pub struct Block {
    #[serde(rename = "type", default)]
    pub kind: String,
    pub text: Option<String>,
    pub id: Option<String>,
    pub name: Option<String>,
    pub input: Option<Value>,
    pub tool_use_id: Option<String>,
    pub content: Option<Content>,
    pub source: Option<Value>,
    pub is_error: Option<bool>,
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct ContentVisitor;

        impl<'de> Visitor<'de> for ContentVisitor {
            type Value = Content;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string or a list of content blocks")
            }

            fn visit_str<E>(self, v: &str) -> Result<Content, E> {
                Ok(Content::Text(v.to_owned()))
            }

            fn visit_string<E>(self, v: String) -> Result<Content, E> {
                Ok(Content::Text(v))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Content, A::Error> {
                let mut blocks = Vec::new();
                while let Some(block) = seq.next_element()? {
                    blocks.push(block);
                }
                Ok(Content::Blocks(blocks))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Content, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Content::Blocks(Vec::new()))
            }
        }

        de.deserialize_any(ContentVisitor)
    }
}

impl Content {
    pub fn tool_output(content: Option<Self>) -> (String, Vec<String>) {
        let mut pictures = Vec::new();
        let Some(mut content) = content else {
            return Default::default();
        };
        if let Self::Blocks(blocks) = &mut content {
            blocks.retain(|block| {
                let before = pictures.len();
                if block.kind == "image"
                    && let Some(source) = &block.source
                    && source["type"] == "base64"
                    && let Some(data) = source["data"].as_str()
                {
                    uploads::picture(&mut pictures, data);
                }
                before == pictures.len()
            });
        }
        (content.into_text(), pictures)
    }

    /// Flattens tool output to text; other media is named, not included.
    pub fn into_text(self) -> String {
        match self {
            Content::Text(text) => text,
            Content::Blocks(blocks) => {
                let parts: Vec<String> = blocks
                    .into_iter()
                    .map(|b| match (b.text, b.kind.as_str()) {
                        (Some(text), _) => text,
                        (None, "tool_reference") => "[tool loaded]".to_owned(),
                        (None, kind) => format!("[{kind}]"),
                    })
                    .collect();
                parts.join("\n")
            }
        }
    }
}

impl Record {
    pub fn is_visible(&self) -> bool {
        self.is_meta != Some(true)
            && self.is_sidechain != Some(true)
            && self.is_compact_summary != Some(true)
    }

    /// The model behind an assistant record of the main thread. Messages that the CLI makes
    /// up itself have none.
    pub fn main_model(&self) -> Option<&str> {
        let model = self.message.as_ref()?.model.as_deref()?;
        (self.kind == "assistant" && self.is_sidechain != Some(true) && is_real_model(model))
            .then_some(model)
    }

    fn take_content(&mut self) -> Option<Content> {
        self.message.take()?.content
    }

    /// Whether this is an assistant record with text the user gets to read.
    pub fn has_assistant_text(&self) -> bool {
        self.is_api_error_message != Some(true)
            && match self.message.as_ref().and_then(|m| m.content.as_ref()) {
                Some(Content::Text(text)) => !text.trim().is_empty(),
                Some(Content::Blocks(blocks)) => blocks.iter().any(|b| {
                    b.kind == "text" && b.text.as_ref().is_some_and(|t| !t.trim().is_empty())
                }),
                None => false,
            }
    }

    /// The items this record contributes to a conversation. `offset` is where its line
    /// starts, which makes ids unique and stable in an append-only file.
    pub fn into_items(self, offset: u64) -> Vec<HistoryItem> {
        self.items(offset, true)
    }

    pub(super) fn items(mut self, offset: u64, trim: bool) -> Vec<HistoryItem> {
        let timestamp_ms = self.timestamp.as_deref().and_then(parse_timestamp);
        let bodies = if !self.is_visible() {
            Vec::new()
        } else {
            match self.kind.as_str() {
                "user" => self.user_bodies(timestamp_ms, trim),
                "assistant" => self.assistant_bodies(timestamp_ms, trim),
                "system" => self.system_notice().into_iter().collect(),
                "attachment" => self.queued_bodies(offset, timestamp_ms),
                _ => Vec::new(),
            }
        };
        bodies
            .into_iter()
            .enumerate()
            .map(|(i, body)| HistoryItem {
                id: format!("{offset}:{i}"),
                timestamp_ms,
                body,
            })
            .collect()
    }

    fn assistant_bodies(&mut self, at: Option<u64>, trim: bool) -> Vec<HistoryBody> {
        let thought = self
            .thinking_duration_ms
            .filter(|&ms| ms >= MIN_THOUGHT_MS)
            .map(|duration_ms| HistoryBody::Thought { duration_ms });
        let is_error = self.is_api_error_message == Some(true);
        let text_body = |text: String| {
            (!text.trim().is_empty()).then(|| {
                if is_error {
                    notice(text)
                } else {
                    HistoryBody::Assistant { text }
                }
            })
        };
        match self.take_content() {
            Some(Content::Text(text)) => text_body(text).into_iter().collect(),
            Some(Content::Blocks(blocks)) => {
                let mut thought = thought;
                let mut bodies = Vec::new();
                for block in blocks {
                    match (block.kind.as_str(), block.id) {
                        ("text", _) => bodies.extend(block.text.and_then(text_body)),
                        ("thinking", _) => bodies.extend(thought.take()),
                        ("tool_use", Some(id)) => {
                            let name = block.name.unwrap_or_default();
                            let input = block.input.unwrap_or_default();
                            let task = task::started(&id, &name, &input, at);
                            bodies.push(HistoryBody::ToolUse {
                                tool_use_id: id,
                                name,
                                input: if trim { trim_input(input) } else { input },
                            });
                            bodies.extend(task.map(|task| HistoryBody::Task { task }));
                        }
                        _ => {}
                    }
                }
                bodies
            }
            None => Vec::new(),
        }
    }

    /// A message from the user, or what a queued one says about a task.
    fn queued_bodies(&mut self, offset: u64, at: Option<u64>) -> Vec<HistoryBody> {
        let Some(attachment) = self.attachment.take() else {
            return Vec::new();
        };
        let origin = attachment.origin.and_then(|o| o.kind);
        match attachment.command_mode.as_deref() {
            Some("task-notification") => {}
            Some("prompt")
                if attachment.is_meta != Some(true)
                    && matches!(origin.as_deref(), None | Some("human")) =>
            {
                let id = attachment.source_uuid.unwrap_or(offset.to_string());
                let message = attachment.prompt.and_then(|p| live_message(id, p));
                let body = message.map(|message| HistoryBody::LiveMessage { message });
                return body.into_iter().collect();
            }
            _ => return Vec::new(),
        }
        let text = attachment.prompt.map(Content::into_text);
        text.map(|text| task_bodies(&text, at))
            .filter(|bodies| bodies.len() > 1)
            .unwrap_or_default()
    }

    fn user_bodies(&mut self, at: Option<u64>, trim: bool) -> Vec<HistoryBody> {
        let origin = self.origin.take().and_then(|o| o.kind);
        let mut bodies = Vec::new();
        let mut texts = Vec::new();
        let mut image_count = 0;
        match self.take_content() {
            Some(Content::Text(text)) => texts.push(text),
            Some(Content::Blocks(blocks)) => {
                for block in blocks {
                    match block.kind.as_str() {
                        "text" => texts.extend(block.text),
                        "image" => image_count += 1,
                        "tool_result" => {
                            let Some(tool_use_id) = block.tool_use_id else {
                                continue;
                            };
                            let (content, pictures) = Content::tool_output(block.content);
                            let (content, truncated) = if trim {
                                trim_output(content)
                            } else {
                                (content, false)
                            };
                            let task = self
                                .tool_use_result
                                .take()
                                .and_then(|result| task::reported(&tool_use_id, &result, at));
                            bodies.push(HistoryBody::ToolResult {
                                pictures,
                                tool_use_id,
                                content,
                                is_error: block.is_error == Some(true),
                                truncated,
                            });
                            bodies.extend(task.map(|task| HistoryBody::Task { task }));
                        }
                        _ => {}
                    }
                }
            }
            None => {}
        }
        // Messages that waited for the same turn share a record, each with its own text.
        // Beside pictures, the texts belong together.
        let mut own = Vec::new();
        for text in texts {
            match messages::unwrap(&text) {
                Some(message) => {
                    bodies.extend(user_text(&own, 0, origin.as_deref(), at));
                    own.clear();
                    bodies.push(HistoryBody::LiveMessage { message });
                }
                None => {
                    if image_count == 0 {
                        bodies.extend(user_text(&own, 0, origin.as_deref(), at));
                        own.clear();
                    }
                    own.push(text);
                }
            }
        }
        bodies.extend(user_text(&own, image_count, origin.as_deref(), at));
        bodies
    }

    fn system_notice(&mut self) -> Option<HistoryBody> {
        let text = match self.subtype.as_deref()? {
            "compact_boundary" => "Conversation compacted".to_owned(),
            "api_error" => {
                let field = |key| self.error.as_ref()?.get(key)?.as_str().map(str::to_owned);
                let reason = field("formatted")
                    .or_else(|| field("message"))
                    .unwrap_or_else(|| "API error".to_owned());
                match (self.retry_attempt, self.max_retries) {
                    (Some(n), Some(max)) => format!("{reason} (retry {n} of {max})"),
                    _ => reason,
                }
            }
            "informational" => self.content.take()?.into_text(),
            "local_command" => return command_text(self.content.take()?.into_text().trim()),
            _ => return None,
        };
        (!text.trim().is_empty()).then(|| notice(text))
    }
}

/// What the user said while Claude was working. Pictures inside it are not kept.
fn live_message(id: String, content: Content) -> Option<LiveMessage> {
    let texts = match content {
        Content::Text(text) => vec![text],
        Content::Blocks(blocks) => blocks.into_iter().filter_map(|b| b.text).collect(),
    };
    let text = texts.join("\n");
    if let Some(message) = messages::unwrap(&text) {
        return Some(message);
    }
    let text = strip_wrappers(&text);
    let (own, images) = uploads::split(&text);
    (!own.is_empty() || !images.is_empty()).then(|| LiveMessage {
        id,
        text: own.to_owned(),
        images,
        to: None,
        to_title: None,
        was: None,
    })
}

/// Sorts the text of a user record into something a person typed, a notice about
/// something injected on their behalf, or nothing worth showing.
fn user_text(
    texts: &[String],
    image_count: u32,
    origin: Option<&str>,
    at: Option<u64>,
) -> Vec<HistoryBody> {
    let cleaned: Vec<String> = texts
        .iter()
        .map(|t| strip_wrappers(t))
        .filter(|t| !t.is_empty())
        .collect();
    let mut images = Vec::new();
    let own: Vec<&str> = cleaned
        .iter()
        .map(|text| {
            let (own, ids) = uploads::split(text);
            images.extend(ids);
            crate::brain::planning::visible(own)
        })
        .collect();
    let text = own.join("\n");
    if text.is_empty() && images.is_empty() && image_count == 0 {
        return Vec::new();
    }
    if origin == Some("task-notification") || text.starts_with("<task-notification>") {
        return task_bodies(&text, at);
    }
    let body = match origin {
        None | Some("human") => {
            if text.starts_with("[Request interrupted by user") {
                Some(notice("Interrupted".to_owned()))
            } else if text.starts_with('<') && is_command_wrapper(&text) {
                command_text(&text)
            } else {
                Some(HistoryBody::User {
                    text,
                    image_count,
                    images,
                })
            }
        }
        Some(kind) => Some(notice(format!("Message from {kind}: {text}"))),
    };
    body.into_iter().collect()
}

/// A notice for a `<task-notification>`, followed by the task if it has ended.
fn task_bodies(text: &str, at: Option<u64>) -> Vec<HistoryBody> {
    let summary = tag_body(text, "summary")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let summary = notice(summary.unwrap_or("Background task update").to_owned());
    let task = task::notified(text, at).map(|task| HistoryBody::Task { task });
    std::iter::once(summary).chain(task).collect()
}

/// The CLI signs messages of its own, such as API errors, as `<synthetic>`.
pub fn is_real_model(model: &str) -> bool {
    !model.is_empty() && !model.starts_with('<')
}

fn is_command_wrapper(text: &str) -> bool {
    [
        "<command-name>",
        "<command-message>",
        "<bash-input>",
        "<bash-stdout>",
        "<bash-stderr>",
        "<local-command-stdout>",
        "<local-command-stderr>",
    ]
    .iter()
    .any(|tag| text.starts_with(tag))
}

/// Slash and `!` commands: the command reads as typed, its output becomes a notice.
fn command_text(text: &str) -> Option<HistoryBody> {
    if let Some(name) = tag_body(text, "command-name") {
        let args = tag_body(text, "command-args").unwrap_or_default();
        let (args, images) = uploads::split(args);
        let text = format!("{} {}", name.trim(), args.trim()).trim().to_owned();
        return (!text.is_empty()).then_some(HistoryBody::User {
            text,
            image_count: 0,
            images,
        });
    }
    if let Some(command) = tag_body(text, "bash-input") {
        return Some(HistoryBody::User {
            text: format!("!{}", command.trim()),
            image_count: 0,
            images: Vec::new(),
        });
    }
    let tagged: Vec<&str> = [
        "local-command-stdout",
        "local-command-stderr",
        "bash-stdout",
        "bash-stderr",
    ]
    .iter()
    .filter_map(|tag| tag_body(text, tag))
    .collect();
    let output = if tagged.is_empty() {
        text.to_owned()
    } else {
        tagged.join("\n")
    };
    let output = strip_ansi(output.trim());
    (!output.is_empty()).then(|| notice(output))
}

/// Stands in for the text of a prompt that only has uploaded images.
pub const IMAGE_TITLE: &str = "Image";

/// The prompt a person typed, for titles and counts. Pasted images alone, which only other
/// clients send, give an empty string.
pub fn human_prompt(record: Record) -> Option<String> {
    record
        .into_items(0)
        .into_iter()
        .find_map(|item| match item.body {
            HistoryBody::User { text, images, .. } if text.is_empty() && !images.is_empty() => {
                Some(IMAGE_TITLE.to_owned())
            }
            HistoryBody::User { text, .. } => Some(text),
            _ => None,
        })
}

fn notice(mut text: String) -> HistoryBody {
    if truncate(&mut text, MAX_NOTICE_BYTES) {
        text.push('…');
    }
    HistoryBody::Notice { text }
}

/// Text between `<name>` and `</name>`.
pub fn tag_body<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = text.split_once(&format!("<{name}>"))?;
    rest.split_once(&format!("</{name}>")).map(|(body, _)| body)
}

/// Removes context that the CLI or an IDE wrapped into a prompt.
fn strip_wrappers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('<') {
        let (before, tagged) = rest.split_at(at);
        out.push_str(before);
        let after = wrapper_name(&tagged[1..])
            .and_then(|name| tagged.split_once(&format!("</{name}>")))
            .map(|(_, after)| after);
        match after {
            Some(after) => rest = after,
            None => {
                out.push('<');
                rest = &tagged[1..];
            }
        }
    }
    out.push_str(rest);
    out.trim().to_owned()
}

fn wrapper_name(tag: &str) -> Option<&str> {
    let end = tag.find(|c: char| !(c.is_ascii_lowercase() || c == '_' || c == '-'))?;
    let name = &tag[..end];
    let known =
        name == "system-reminder" || name == "local-command-caveat" || name.starts_with("ide_");
    (known && tag[end..].starts_with('>')).then_some(name)
}

/// Drops terminal colour sequences.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.next_if_eq(&'[').is_some() {
            chars.by_ref().find(|c| ('@'..='~').contains(c));
        } else {
            out.push(c);
        }
    }
    out
}

fn truncate(text: &mut String, max: usize) -> bool {
    let cut = text.len() > max;
    if cut {
        text.truncate(text.floor_char_boundary(max));
        text.shrink_to_fit();
    }
    cut
}

/// Cuts tool output to a displayable size; the flag says whether anything was lost.
pub fn trim_output(mut text: String) -> (String, bool) {
    let cut = truncate(&mut text, MAX_TOOL_BYTES);
    (text, cut)
}

/// Shortens the strings and lists in a tool input so that it stays displayable as a whole.
pub fn trim_input(input: Value) -> Value {
    trim_input_to(input, MAX_TOOL_BYTES).0
}

/// The same for another size; the flag says whether anything was lost.
pub fn trim_input_to(mut input: Value, max: usize) -> (Value, bool) {
    fn walk(value: &mut Value, budget: &mut usize, cut: &mut bool) {
        match value {
            Value::String(text) => {
                if truncate(text, *budget) {
                    text.push_str(CUT_MARK);
                    *cut = true;
                }
                *budget -= text.len().min(*budget);
            }
            Value::Array(items) => {
                let mut keep = 0;
                for item in items.iter_mut() {
                    if *budget == 0 {
                        break;
                    }
                    walk(item, budget, cut);
                    keep += 1;
                }
                if keep < items.len() {
                    items.truncate(keep);
                    items.push(CUT_MARK.into());
                    *cut = true;
                }
            }
            Value::Object(fields) => {
                let mut dropped = false;
                fields.retain(|key, item| {
                    if *budget == 0 {
                        dropped = true;
                        return false;
                    }
                    *budget -= key.len().min(*budget);
                    walk(item, budget, cut);
                    true
                });
                if dropped {
                    fields.insert("…".to_owned(), CUT_MARK.into());
                    *cut = true;
                }
            }
            _ => *budget -= (*budget).min(8),
        }
    }
    let mut cut = false;
    walk(&mut input, &mut { max }, &mut cut);
    (input, cut)
}

/// Parses `2026-12-24T01:02:03.456Z`, the only form the CLI writes, to epoch milliseconds.
pub fn parse_timestamp(text: &str) -> Option<u64> {
    let text = text.strip_suffix('Z')?;
    let (date, time) = text.split_once('T')?;
    let mut date = date.splitn(3, '-').map(|p| p.parse::<u64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let (time, fraction) = time.split_once('.').unwrap_or((time, "0"));
    let mut time = time.splitn(3, ':').map(|p| p.parse::<u64>().ok());
    let (hour, minute, second) = (time.next()??, time.next()??, time.next()??);
    if !(1970..10_000).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let ms: u64 = format!("{:0<3}", fraction.get(..fraction.len().min(3))?)
        .parse()
        .ok()?;
    // Counting years from March puts the leap day last.
    let (y, m) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = y * 365 + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day - 1 - 719_468;
    Some((((days * 24 + hour) * 60 + minute) * 60 + second) * 1000 + ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::TaskState;
    use serde_json::json;

    fn bodies(v: Value) -> Vec<HistoryBody> {
        serde_json::from_str::<Record>(&v.to_string())
            .unwrap()
            .into_items(7)
            .into_iter()
            .map(|i| i.body)
            .collect()
    }

    fn user(content: Value, origin: Option<&str>) -> Vec<HistoryBody> {
        bodies(json!({
            "type": "user", "message": {"content": content}, "origin": origin.map(|k| json!({"kind": k}))
        }))
    }

    fn user_says(text: &str) -> Vec<HistoryBody> {
        vec![HistoryBody::User {
            text: text.into(),
            image_count: 0,
            images: vec![],
        }]
    }

    fn notice_says(text: &str) -> Vec<HistoryBody> {
        vec![HistoryBody::Notice { text: text.into() }]
    }

    #[test]
    fn prompts_lose_their_wrappers() {
        let ide = "<ide_opened_file>The user opened x</ide_opened_file>";
        assert_eq!(
            user(
                json!([{"type":"text","text":ide},{"type":"text","text":"fix it"}]),
                Some("human")
            ),
            user_says("fix it")
        );
        assert_eq!(user(json!(ide), Some("human")), []);
        assert_eq!(
            user(
                json!("a <b> c<system-reminder>x\ny</system-reminder> d <system-reminder>"),
                None
            ),
            user_says("a <b> c d <system-reminder>")
        );
        assert_eq!(
            user(
                json!([{"type":"image","source":{"data":"AAAA"}}]),
                Some("human")
            ),
            [HistoryBody::User {
                text: String::new(),
                image_count: 1,
                images: vec![]
            }]
        );
    }

    #[test]
    fn uploaded_images_replace_their_paths() {
        let id = "2b1f7c3e-0c5e-4d83-9f0a-6a5b1d1c9e10";
        let path = std::path::PathBuf::from(format!("/x/uploads/{id}.png"));
        let says = |text: &str| {
            vec![HistoryBody::User {
                text: text.into(),
                image_count: 0,
                images: vec![id.into()],
            }]
        };
        let sent = |text: &str| uploads::prompt(text.into(), std::slice::from_ref(&path));
        assert_eq!(user(json!(sent("hi")), Some("human")), says("hi"));
        assert_eq!(user(json!(sent("")), None), says(""));
        let command = format!(
            "<command-name>/fix</command-name>\n<command-args>{}</command-args>",
            sent("it")
        );
        assert_eq!(user(json!(command), None), says("/fix it"));
        let record = json!({"type":"user","message":{"content":sent("")}}).to_string();
        assert_eq!(
            human_prompt(serde_json::from_str(&record).unwrap()).as_deref(),
            Some(IMAGE_TITLE)
        );
    }

    #[test]
    fn messages_during_a_run() {
        let queued = |prompt: Value| {
            bodies(
                json!({"type":"attachment","attachment":{"type":"queued_command",
                "commandMode":"prompt","source_uuid":"m1","prompt":prompt}}),
            )
        };
        let plain = |text: &str| LiveMessage {
            id: "m1".into(),
            text: text.into(),
            images: vec![],
            to: None,
            to_title: None,
            was: None,
        };
        let live = |message| HistoryBody::LiveMessage { message };
        let block = |text: &str| json!({"type":"text","text":text});
        assert_eq!(queued(json!("stop")), [live(plain("stop"))]);
        assert_eq!(
            queued(json!([block("<system-reminder>x</system-reminder>stop")])),
            [live(plain("stop"))]
        );
        assert_eq!(queued(json!([{"type":"image"}])), []);

        let address = messages::Address {
            id: "0123456789".into(),
            agent: "a".into(),
            task: "t".into(),
            title: "Look".into(),
        };
        let wrapped = messages::wrap(&address, "hurry");
        let passed_on = LiveMessage {
            id: "0123456789".into(),
            to: Some("t".into()),
            to_title: Some("Look".into()),
            was: None,
            ..plain("hurry")
        };
        assert_eq!(queued(json!([block(&wrapped)])), [live(passed_on.clone())]);
        let says = |text: &str| HistoryBody::User {
            text: text.into(),
            image_count: 0,
            images: vec![],
        };
        // The CLI ends all blocks but the last with a line break.
        assert_eq!(
            user(
                json!([block("one\n"), block(&format!("{wrapped}\n")), block("two")]),
                None
            ),
            [says("one"), live(passed_on), says("two")]
        );
        assert_eq!(
            user(json!([block("one\n"), block("two")]), None),
            [says("one"), says("two")]
        );
    }

    #[test]
    fn injected_messages_become_notices() {
        let task = "<task-notification>\n<status>done</status>\n<summary>Build finished</summary>\n</task-notification>";
        assert_eq!(
            user(json!(task), Some("task-notification")),
            notice_says("Build finished")
        );
        let ended = task
            .replace("done", "completed")
            .replace("<summary>", "<tool-use-id>t</tool-use-id><summary>");
        let queued = bodies(json!({"type":"attachment","attachment":{
            "type":"queued_command","commandMode":"task-notification","prompt":ended}}));
        assert_eq!(queued, user(json!(ended), Some("task-notification")));
        assert!(matches!(&queued[..], [
            HistoryBody::Notice { .. },
            HistoryBody::Task { task },
        ] if task.key == "t" && task.state == TaskState::Completed));
        let prompt = json!({"type":"attachment","attachment":{"type":"queued_command",
            "commandMode":"prompt","prompt":"x","origin":{"kind":"peer"},"isMeta":true}});
        assert_eq!(bodies(prompt), []);
        assert_eq!(
            user(json!("hello"), Some("peer")),
            notice_says("Message from peer: hello")
        );
        assert_eq!(
            user(
                json!([{"type":"text","text":"[Request interrupted by user]"}]),
                None
            ),
            notice_says("Interrupted")
        );
        let command = "<command-name>/model</command-name>\n<command-message>model</command-message>\n<command-args>opus</command-args>";
        assert_eq!(user(json!(command), None), user_says("/model opus"));
        assert_eq!(
            user(
                json!(
                    "<local-command-stdout>Set to \u{1b}[1mopus\u{1b}[22m</local-command-stdout>"
                ),
                None
            ),
            notice_says("Set to opus")
        );
        assert_eq!(
            user(json!("<local-command-stdout></local-command-stdout>"), None),
            []
        );
        assert_eq!(
            bodies(json!({"type":"user","isMeta":true,"message":{"content":"x"}})),
            []
        );
        assert_eq!(
            bodies(json!({"type":"user","isSidechain":true,"message":{"content":"x"}})),
            []
        );
        assert_eq!(
            bodies(json!({"type":"user","isCompactSummary":true,"message":{"content":"x"}})),
            []
        );
    }

    #[test]
    fn system_records() {
        assert_eq!(
            bodies(json!({"type":"system","subtype":"compact_boundary","content":"x"})),
            notice_says("Conversation compacted")
        );
        assert_eq!(
            bodies(
                json!({"type":"system","subtype":"api_error","retryAttempt":1,"maxRetries":10,
                "error":{"message":"m","formatted":"Overloaded"}})
            ),
            notice_says("Overloaded (retry 1 of 10)")
        );
        assert_eq!(
            bodies(json!({"type":"system","subtype":"turn_duration"})),
            []
        );
    }

    #[test]
    fn raster_tools_keep_the_picture_and_text() {
        let got = user(
            json!([{"type":"tool_result","tool_use_id":"t","content":[
               {"type":"text","text":"caption"},{"type":"image","source":{"type":"base64","data":"R0lGODlh"}}
            ]}]),
            None,
        );
        assert!(
            matches!(&got[..],[HistoryBody::ToolResult{content,pictures,..}] if content=="caption" && pictures==&["data:image/gif;base64,R0lGODlh"])
        );
    }

    #[test]
    fn tool_traffic_is_trimmed() {
        let long = "é".repeat(20_000);
        let got = user(
            json!([{"type":"tool_result","tool_use_id":"t","content":[{"type":"text","text":long},{"type":"image","source":{}}]}]),
            None,
        );
        let [
            HistoryBody::ToolResult {
                content,
                truncated: true,
                is_error: false,
                ..
            },
        ] = &got[..]
        else {
            panic!("{got:?}")
        };
        assert_eq!(content.len(), MAX_TOOL_BYTES);

        let input = trim_input(json!({"a": "x".repeat(100_000), "b": vec![1; 50_000], "c": 1}));
        let size = input.to_string().len();
        assert!(size < MAX_TOOL_BYTES + 200, "{size}");
        assert!(input["a"].as_str().unwrap().ends_with(CUT_MARK));
        let small = json!({"command": "ls", "n": [1, {"k": null}]});
        assert_eq!(trim_input(small.clone()), small);
    }

    #[test]
    fn assistant_blocks() {
        let got = bodies(json!({"type":"assistant","message":{"content":[
            {"type":"thinking","thinking":"hm"},
            {"type":"text","text":"hi"},
            {"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}));
        assert_eq!(
            got,
            [
                HistoryBody::Assistant { text: "hi".into() },
                HistoryBody::ToolUse {
                    tool_use_id: "t1".into(),
                    name: "Bash".into(),
                    input: json!({"command":"ls"})
                }
            ]
        );
    }

    #[test]
    fn only_long_thoughts_are_kept() {
        let thought = |ms: u64| {
            bodies(
                json!({"type":"assistant","thinkingDurationMs":ms,"message":{"content":[
                {"type":"thinking","thinking":"","signature":"x"}]}}),
            )
        };
        assert_eq!(thought(999), []);
        assert_eq!(thought(1000), [HistoryBody::Thought { duration_ms: 1000 }]);
    }

    #[test]
    fn timestamps() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(
            parse_timestamp("2024-02-29T12:34:56.789Z"),
            Some(1_709_210_096_789)
        );
        assert_eq!(
            parse_timestamp("2026-12-24T00:00:00Z"),
            Some(1_798_070_400_000)
        );
        assert_eq!(parse_timestamp("yesterday"), None);
        assert_eq!(parse_timestamp("2026-13-24T00:00:00Z"), None);
    }
}
