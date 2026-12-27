//! Read a page of complete turns. Codex cursors are opaque, whereas the
//! dashboard uses numbers. Scope each handle to its chat and bound their cost.
use super::events::Events;
use crate::{
    routes::{Reply, bad_request, not_open, resolve},
    state::{Shared, lock},
    uploads,
};
use axum::Json;
use protocol::{Agent, ChatEvent, HistoryBody as Body, HistoryItem, HistoryPage};
use serde_json::{Value, json};
use std::{collections::VecDeque, path::Path, sync::Mutex};
use uuid::Uuid;

#[derive(Default)]
pub struct Cursors(Mutex<VecDeque<(Uuid, u64, String)>>);

impl Cursors {
    fn keep(&self, id: Uuid, cursor: &str) -> u64 {
        let mut saved = lock(&self.0);
        if let Some((_, key, _)) = saved
            .iter()
            .find(|(chat, _, known)| *chat == id && known == cursor)
        {
            return *key;
        }
        if saved.len() >= 4096 {
            saved.pop_front();
        }
        let key = (Uuid::new_v4().as_u128() as u64) >> 11;
        saved.push_back((id, key, cursor.into()));
        key
    }
    fn get(&self, id: Uuid, key: u64) -> Option<String> {
        lock(&self.0)
            .iter()
            .find(|(chat, k, _)| *chat == id && *k == key)
            .map(|(_, _, v)| v.clone())
    }
}

pub async fn page(
    state: &Shared,
    id: Uuid,
    before: Option<u64>,
    limit: usize,
) -> Reply<HistoryPage> {
    let session = state.runner.session(id);
    let cursor = before
        .map(|key| {
            state
                .codex_cursors
                .get(id, key)
                .ok_or_else(|| bad_request("This page has expired. Reload the chat."))
        })
        .transpose()?;
    // Do not hold a session lock while waiting for the app-server. If a turn
    // started, acquired its id or ended meanwhile, read against the new boundary.
    for _ in 0..3 {
        let boundary = session.codex_boundary();
        let chat = state.chats.get(id).ok_or_else(not_open)?;
        let cwd = resolve(state, &chat.folder).await?;
        let mut page = HistoryPage {
            agent: Agent::Codex,
            session_id: id.to_string(),
            items: vec![],
            prev_cursor: None,
            completed_run_id: Some(boundary.0),
            model: None,
            context: None,
        };
        let Some(thread) = chat.thread else {
            return Ok(Json(page));
        };
        if !state.trust.is_trusted(&cwd) {
            return Err(bad_request("Trust this folder first"));
        }
        let client = state
            .codex
            .connect(state)
            .await
            .map_err(|e| bad_request(&e))?;
        let params = json!({"threadId":thread,"itemsView":"full","sortDirection":"desc",
            "cursor":cursor,"limit":limit.min(25)});
        let result = match client.call("thread/turns/list", params).await {
            Ok(result) => result,
            Err(reason) if chat.unconfirmed && super::missing(&reason) => return Ok(Json(page)),
            Err(reason) => return Err(bad_request(&reason)),
        };
        if boundary != session.codex_boundary() {
            continue;
        }
        let turns = result["data"]
            .as_array()
            .ok_or_else(|| bad_request("Cannot read Codex history"))?;
        for turn in turns.iter().rev() {
            if boundary
                .1
                .as_ref()
                .is_some_and(|active| turn["id"] == *active)
                || turn["status"] == "inProgress" && session.is_active()
            {
                continue;
            }
            append(&mut page.items, turn, &state.config.state_dir);
        }
        page.prev_cursor = result["nextCursor"]
            .as_str()
            .filter(|next| Some(*next) != cursor.as_deref())
            .map(|next| state.codex_cursors.keep(id, next));
        return Ok(Json(page));
    }
    Err(bad_request(
        "The chat changed while loading. Reload it to try again.",
    ))
}

fn append(items: &mut Vec<HistoryItem>, turn: &Value, dir: &Path) {
    let Some(turn_id) = turn["id"].as_str() else {
        return;
    };
    let mut events = Events::default();
    let started = turn["startedAt"].as_u64().map(|s| s.saturating_mul(1000));
    let entries = turn["items"].as_array().into_iter().flatten();
    let has_prompt = entries.clone().any(|item| item["type"] == "userMessage");
    for (index, item) in entries.enumerate() {
        let when = item["startedAtMs"].as_u64().or(started);
        let mut push = |body, at, end| {
            items.push(HistoryItem {
                id: format!("{turn_id}/{index}/{end}"),
                timestamp_ms: at,
                body,
            })
        };
        if item["type"] == "enteredReviewMode" && !has_prompt {
            push(
                Body::User {
                    text: item["review"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Review")
                        .into(),
                    images: vec![],
                    image_count: 0,
                },
                when,
                false,
            );
            continue;
        }
        if item["type"] == "userMessage" {
            let mut text = Vec::new();
            let mut images = Vec::new();
            let mut image_count = 0;
            for part in item["content"].as_array().into_iter().flatten() {
                match part["type"].as_str() {
                    Some("text") => text.push(part["text"].as_str().unwrap_or_default()),
                    Some("image") => image_count += 1,
                    Some("localImage") => {
                        if let Some(id) = part["path"]
                            .as_str()
                            .and_then(|path| uploads::image_id(dir, Path::new(path)))
                        {
                            images.push(id);
                        } else {
                            image_count += 1
                        }
                    }
                    _ => {}
                }
            }
            push(
                Body::User {
                    text: text.join("\n"),
                    images,
                    image_count,
                },
                when,
                false,
            );
            continue;
        }
        for end in [false, true] {
            let Some(event) = events.saved(item, end) else {
                continue;
            };
            let body = match event {
                ChatEvent::TextDelta { text } if !text.is_empty() => Body::Assistant { text },
                ChatEvent::Thought { duration_ms } => Body::Thought { duration_ms },
                ChatEvent::ToolUse {
                    id, name, input, ..
                } => Body::ToolUse {
                    tool_use_id: id,
                    name,
                    input,
                },
                ChatEvent::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    truncated,
                    ..
                } => Body::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    truncated,
                },
                _ => continue,
            };
            let at = if end {
                item["completedAtMs"].as_u64().or(when)
            } else {
                when
            };
            push(body, at, end);
        }
    }
    if turn["status"] == "failed" {
        items.push(HistoryItem {
            id: format!("{turn_id}/error"),
            timestamp_ms: started,
            body: Body::Notice {
                text: super::failure(&turn["error"]),
            },
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_items_supply_the_prompt_and_result_only_once() {
        for with_messages in [false, true] {
            let mut entries =
                vec![json!({"id":"enter","type":"enteredReviewMode","review":"Review changes"})];
            if with_messages {
                entries.insert(0,json!({"id":"user","type":"userMessage","content":[{"type":"text","text":"Review changes"}]}));
                entries.push(json!({"id":"reply","type":"agentMessage","text":"Finding"}));
            }
            entries.push(json!({"id":"exit","type":"exitedReviewMode","review":"Finding"}));
            let mut items = Vec::new();
            append(
                &mut items,
                &json!({"id":"turn","items":entries}),
                Path::new("."),
            );
            assert_eq!(items.len(), 2);
            assert!(matches!(&items[0].body,Body::User{text,..} if text=="Review changes"));
            assert!(matches!(&items[1].body,Body::Assistant{text} if text=="Finding"));
        }
    }
}
