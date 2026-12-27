//! Translate item pairs, never the content of a reasoning item.
use crate::transcript::{trim_input, trim_output};
use protocol::{ChatEvent as Event, ContextUsage};
use serde_json::{Value, json};

#[derive(Default)]
pub struct Events {
    started: std::collections::HashMap<String, u64>,
    // A conversation needs one link per child in a turn, even after many interactions.
    links: std::collections::HashSet<String>,
    text_seen: bool,
    last_reply: String,
    plan: u64,
    pub(super) full_commands: bool,
}

impl Events {
    /// Codex reports cumulative totals for this thread, including cache separately.
    pub fn cumulative_usage(p: &Value) -> Option<protocol::TokenCounts> {
        let total = &p["tokenUsage"]["total"];
        let input = total["inputTokens"].as_u64()?;
        let cached = total["cachedInputTokens"].as_u64().unwrap_or_default();
        Some(protocol::TokenCounts {
            input: input.saturating_sub(cached),
            output: total["outputTokens"].as_u64().unwrap_or_default(),
            cache_read: cached,
            cache_write: total["cacheCreationInputTokens"]
                .as_u64()
                .unwrap_or_default(),
            ..Default::default()
        })
    }

    pub fn translate(&mut self, method: &str, p: &Value) -> Option<Event> {
        match method {
            "item/agentMessage/delta" => {
                let text = p["delta"].as_str()?.to_owned();
                self.text_seen = true;
                Some(Event::TextDelta { text })
            }
            "item/started" | "item/completed" => self.item(&p["item"], p, method == "item/started"),
            "thread/tokenUsage/updated" => {
                let usage = &p["tokenUsage"];
                Some(Event::Context {
                    context: ContextUsage {
                        used_tokens: usage["last"]["totalTokens"].as_u64()?,
                        window_tokens: usage["modelContextWindow"].as_u64(),
                    },
                })
            }
            "turn/plan/updated" => {
                self.plan += 1;
                let todos: Vec<_> = p["plan"]
                    .as_array()?
                    .iter()
                    .map(|step| {
                        let status = match step["status"].as_str() {
                            Some("inProgress") => "in_progress",
                            Some("completed") => "completed",
                            _ => "pending",
                        };
                        json!({"content":step["step"],"status":status})
                    })
                    .collect();
                Some(tool(
                    format!("plan-{}", self.plan),
                    "TodoWrite",
                    json!({"todos":todos}),
                ))
            }
            _ => None,
        }
    }
    /// Saved items contain both timestamps, live notifications carry one each.
    pub fn saved(&mut self, item: &Value, end: bool) -> Option<Event> {
        self.item(item, item, !end)
    }
    fn item(&mut self, item: &Value, p: &Value, start: bool) -> Option<Event> {
        let id = item["id"].as_str()?.to_owned();
        let kind = item["type"].as_str()?;
        match kind {
            "agentMessage" if start => {
                self.text_seen = false;
                return Some(Event::TextStart);
            }
            "agentMessage" => {
                self.last_reply = item["text"].as_str().unwrap_or_default().into();
                return (!self.text_seen).then(|| Event::TextDelta {
                    text: self.last_reply.clone(),
                });
            }
            "exitedReviewMode" if start => return Some(Event::TextStart),
            "exitedReviewMode" => {
                // Some turns also contain the review as the final agent message.
                let review = item["review"].as_str()?;
                return (!review.is_empty() && review != self.last_reply).then(|| {
                    Event::TextDelta {
                        text: review.into(),
                    }
                });
            }
            "reasoning" if start => {
                self.started.insert(id, p["startedAtMs"].as_u64()?);
                return None;
            }
            "reasoning" => {
                let began = self.started.remove(&id)?;
                let duration_ms = p["completedAtMs"].as_u64()?.saturating_sub(began);
                return Some(Event::Thought { duration_ms });
            }
            "commandExecution" if start => {
                let input = json!({"command":command(item["command"].as_str()?)});
                return Some(Event::ToolUse {
                    id,
                    name: "Bash".into(),
                    input: if self.full_commands {
                        input
                    } else {
                        trim_input(input)
                    },
                    parent_tool_use_id: None,
                });
            }
            "fileChange" if start => {
                return Some(tool(id, "FileChange", json!({"changes":item["changes"]})));
            }
            "subAgentActivity" => {
                let (key, _) = super::agents::activity(item)?;
                if !self.links.insert(key.into()) {
                    return None;
                }
                return Some(tool(
                    id,
                    kind,
                    json!({
                        "children":[key], "prompt":super::agents::title(item),
                        "model":item["model"], "reasoningEffort":item["reasoningEffort"]
                    }),
                ));
            }
            "collabAgentToolCall" if start => {
                return Some(tool(
                    id,
                    kind,
                    json!({"tool":item["tool"],"prompt":item["prompt"],"children":item["receiverThreadIds"]}),
                ));
            }
            "webSearch" | "mcpToolCall" | "dynamicToolCall" | "imageView" if start => {
                return Some(tool(
                    id,
                    kind,
                    json!({"tool":item["tool"],"query":item["query"]}),
                ));
            }
            "commandExecution"
            | "fileChange"
            | "webSearch"
            | "mcpToolCall"
            | "dynamicToolCall"
            | "imageView"
            | "collabAgentToolCall" => {}
            _ => return None,
        }
        let output = item["aggregatedOutput"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let (content, truncated) = if self.full_commands && kind == "commandExecution" {
            (output, false)
        } else {
            trim_output(output)
        };
        let is_error = matches!(
            item["status"].as_str(),
            Some("failed" | "declined" | "cancelled")
        ) || item["exitCode"].as_i64().is_some_and(|code| code != 0);
        let mut pictures = Vec::new();
        for part in [&item["result"]["content"], &item["contentItems"]]
            .into_iter()
            .filter_map(Value::as_array)
            .flatten()
        {
            let image = match part["type"].as_str() {
                Some("image") => part["data"].as_str(),
                Some("inputImage") => part["imageUrl"]
                    .as_str()
                    .filter(|v| v.starts_with("data:image/")),
                _ => None,
            };
            if let Some(data) = image {
                crate::uploads::picture(&mut pictures, data);
            }
        }
        Some(Event::ToolResult {
            pictures,
            tool_use_id: id,
            content,
            truncated,
            is_error,
            parent_tool_use_id: None,
        })
    }
}
fn tool(id: String, name: &str, input: Value) -> Event {
    Event::ToolUse {
        id,
        name: name.into(),
        input: trim_input(input),
        parent_tool_use_id: None,
    }
}

/// Codex renders the shell argv as one quoted line. Unwrap only a single
/// argument, never a suffix that might itself run another command.
pub(super) fn command(line: &str) -> String {
    let Some(arg) = line.strip_prefix("/bin/zsh -lc ") else {
        return line.into();
    };
    let mut chars = arg.chars().peekable();
    let mut out = String::new();
    while let Some(quote) = chars.next() {
        if quote == '\\' && chars.next_if_eq(&'\'').is_some() {
            out.push('\'');
            continue;
        }
        if !matches!(quote, '\'' | '"') {
            return line.into();
        }
        loop {
            let Some(c) = chars.next() else {
                return line.into();
            };
            if c == quote {
                break;
            }
            if c == '\\'
                && quote == '"'
                && let Some(escaped) = chars.next_if(|c| matches!(c, '"' | '\\' | '$' | '`'))
            {
                out.push(escaped);
            } else {
                out.push(c)
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_notifications_leave_one_link_per_child_in_a_turn() {
        let mut events = Events::default();
        let mut params = json!({"item":{"type":"subAgentActivity","id":"first",
            "agentThreadId":"nested","agentPath":"/root/team/reader",
            "kind":"started","model":"small","reasoningEffort":"medium"}});
        let Some(Event::ToolUse { input, .. }) = events.translate("item/started", &params) else {
            panic!("missing activity link");
        };
        assert_eq!(input["prompt"], "reader");
        assert_eq!(input["children"], json!(["nested"]));
        assert_eq!(input["model"], "small");
        assert_eq!(input["reasoningEffort"], "medium");
        assert!(events.translate("item/completed", &params).is_none());
        for kind in ["interacted", "interrupted", "completed"] {
            params["item"]["kind"] = json!(kind);
            params["item"]["id"] = json!(kind);
            assert!(events.translate("item/completed", &params).is_none());
        }
        params["item"]["agentThreadId"] = json!("another");
        params["item"]["kind"] = json!("unknown");
        assert!(events.translate("item/completed", &params).is_none());
        params["item"]["kind"] = json!("interacted");
        assert!(matches!(events.translate("item/completed",&params),
            Some(Event::ToolUse{input,..}) if input["children"]==json!(["another"])));
    }

    #[test]
    fn inline_tool_pictures_do_not_follow_remote_urls() {
        let mut events = Events::default();
        for item in [
            json!({"id":"t","type":"mcpToolCall","result":{"content":[{"type":"image","data":"R0lGODlh"}]}}),
            json!({"id":"t","type":"dynamicToolCall","contentItems":[{"type":"inputImage","imageUrl":"data:image/gif;base64,R0lGODlh"},{"type":"inputImage","imageUrl":"https://example.invalid/a.png"}]}),
        ] {
            assert!(
                matches!(events.saved(&item,true),Some(Event::ToolResult{pictures,..}) if pictures==["data:image/gif;base64,R0lGODlh"])
            );
        }
    }

    #[test]
    fn cumulative_usage_separates_cached_input_from_total_input() {
        // Invented notification matching thread/tokenUsage/updated.
        let p = json!({"tokenUsage":{"total":{
            "inputTokens":120,"cachedInputTokens":80,"outputTokens":9
        }}});
        assert_eq!(
            Events::cumulative_usage(&p),
            Some(protocol::TokenCounts {
                input: 40,
                output: 9,
                cache_read: 80,
                cache_write: 0,
                unclassified: 0,
            })
        );
    }

    #[test]
    fn unwrap_only_the_outer_shell() {
        assert_eq!(command(r#"/bin/zsh -lc "echo \"ok\"""#), r#"echo "ok""#);
        assert_eq!(
            command(r#"/bin/zsh -lc 'printf '\''%s'\'' x'"#),
            "printf '%s' x"
        );
        for line in [
            "pwd",
            "/bin/zsh -lc 'pwd' && ls",
            "/bin/zsh -lc 'unfinished",
        ] {
            assert_eq!(command(line), line);
        }
    }
}
