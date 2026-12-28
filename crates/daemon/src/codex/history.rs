//! Read a page of complete turns. Codex cursors are opaque, whereas the
//! dashboard uses numbers. Scope each handle to its chat and bound their cost.
//! One turn can have a thousand items, so that a page may also end within a turn.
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

/// Where a page ends: the cursor of Codex, and the item that the page stops before.
#[derive(Clone, Default, PartialEq)]
struct Place {
    cursor: Option<String>,
    before: Option<String>,
}

#[derive(Default)]
pub struct Cursors(Mutex<VecDeque<(Uuid, u64, Place)>>);

impl Cursors {
    fn keep(&self, id: Uuid, place: Place) -> u64 {
        let mut saved = lock(&self.0);
        if let Some((_, key, _)) = saved
            .iter()
            .find(|(chat, _, known)| *chat == id && *known == place)
        {
            return *key;
        }
        if saved.len() >= 4096 {
            saved.pop_front();
        }
        let key = (Uuid::new_v4().as_u128() as u64) >> 11;
        saved.push_back((id, key, place));
        key
    }
    fn get(&self, id: Uuid, key: u64) -> Option<Place> {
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
    let expired = || bad_request("This page has expired. Reload the chat.");
    let mut place = before
        .map(|key| state.codex_cursors.get(id, key).ok_or_else(expired))
        .transpose()?
        .unwrap_or_default();
    // Do not hold a session lock while waiting for the app-server. If a turn
    // started, acquired its id or ended meanwhile, read against the new boundary.
    let mut changes = 0;
    while changes < 3 {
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
            "cursor":place.cursor,"limit":limit.min(25)});
        let result = match client.call("thread/turns/list", params).await {
            Ok(result) => result,
            Err(reason) if chat.unconfirmed && super::missing(&reason) => return Ok(Json(page)),
            Err(reason) => return Err(bad_request(&reason)),
        };
        if boundary != session.codex_boundary() {
            changes += 1;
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
            append(
                &mut page.items,
                turn,
                &state.config.state_dir,
                state.config.host,
                true,
            );
        }
        let next = result["nextCursor"]
            .as_str()
            .filter(|next| Some(*next) != place.cursor.as_deref())
            .map(|next| Place {
                cursor: Some(next.to_owned()),
                before: None,
            });
        if let Some(before) = &place.before {
            let Some(at) = page.items.iter().position(|item| item.id == *before) else {
                // Newer turns have moved it to a later page of Codex.
                place = Place {
                    before: place.before,
                    ..next.ok_or_else(expired)?
                };
                continue;
            };
            page.items.truncate(at);
        }
        let earlier = cut(&mut page.items, limit).map(|before| Place {
            cursor: place.cursor,
            before: Some(before),
        });
        page.prev_cursor = earlier
            .or(next)
            .map(|place| state.codex_cursors.keep(id, place));
        return Ok(Json(page));
    }
    Err(bad_request(
        "The chat changed while loading. Reload it to try again.",
    ))
}

/// Keeps the last `limit` or so items, and returns the first of them if any were cut. A
/// result stays with its tool.
fn cut(items: &mut Vec<HistoryItem>, limit: usize) -> Option<String> {
    let mut start = items.len().saturating_sub(limit.max(1));
    while start > 0 && matches!(items[start].body, Body::ToolResult { .. }) {
        start -= 1;
    }
    items.drain(..start);
    (start > 0).then(|| items[0].id.clone())
}

/// Unlike the screen, export reads forward so each page can be dropped immediately.
pub(crate) async fn export(
    state: &Shared,
    thread: &str,
    doc: &mut crate::markdown::Markdown,
) -> Result<(), crate::routes::ApiFailure> {
    let client = state
        .codex
        .connect(state)
        .await
        .map_err(|e| bad_request(&e))?;
    let mut cursor: Option<String> = None;
    let mut seen = std::collections::HashSet::new();
    loop {
        let params = json!({"threadId":thread,"itemsView":"full","sortDirection":"asc",
            "cursor":cursor,"limit":25});
        let result = client
            .call("thread/turns/list", params)
            .await
            .map_err(|e| bad_request(&e))?;
        let turns = result["data"]
            .as_array()
            .ok_or_else(|| bad_request("Cannot read Codex history"))?;
        for turn in turns {
            let mut items = Vec::new();
            append(
                &mut items,
                turn,
                &state.config.state_dir,
                state.config.host,
                false,
            );
            for item in items {
                doc.push(item.body);
            }
        }
        let Some(next) = result["nextCursor"].as_str() else {
            return Ok(());
        };
        if !seen.insert(next.to_owned()) {
            return Err(bad_request("Codex repeated a page of history"));
        }
        cursor = Some(next.to_owned());
    }
}

pub(crate) async fn child_page(
    state: &Shared,
    parent: &str,
    child: &str,
    before: Option<String>,
    active: bool,
) -> Reply<protocol::ChildPage> {
    let client = state
        .codex
        .connect(state)
        .await
        .map_err(|e| bad_request(&e))?;
    // Walk the recorded ancestry, including after a reload. Never open a
    // sibling or unrelated thread just because the caller knows its id.
    let mut ancestor = child.to_owned();
    let mut seen = std::collections::HashSet::new();
    while ancestor != parent {
        if seen.len() >= 32 || !seen.insert(ancestor.clone()) {
            return Err(not_open());
        }
        let metadata = client
            .call(
                "thread/read",
                json!({"threadId":ancestor,"includeTurns":false}),
            )
            .await
            .map_err(|e| bad_request(&e))?;
        let info = &metadata["thread"];
        if info["id"] != ancestor {
            return Err(not_open());
        }
        ancestor = super::agents::parent(info).ok_or_else(not_open)?.to_owned();
    }
    if seen.is_empty() {
        return Err(not_open());
    }
    let params = json!({"threadId":child,"itemsView":"full","sortDirection":"desc","cursor":before,"limit":10});
    let result = client
        .call("thread/turns/list", params)
        .await
        .map_err(|e| bad_request(&e))?;
    let mut items = Vec::new();
    let turns = result["data"].as_array().ok_or_else(not_open)?;
    for turn in turns.iter().rev() {
        append(
            &mut items,
            turn,
            &state.config.state_dir,
            state.config.host,
            true,
        );
    }
    Ok(Json(protocol::ChildPage {
        items,
        before: result["nextCursor"].as_str().map(str::to_owned),
        can_send: active,
    }))
}

fn append(
    items: &mut Vec<HistoryItem>,
    turn: &Value,
    dir: &Path,
    host: protocol::HostKind,
    trim: bool,
) {
    let Some(turn_id) = turn["id"].as_str() else {
        return;
    };
    let mut events = Events::default();
    events.full_commands = !trim;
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
                    Some("text") => {
                        let (visible, files) =
                            uploads::split(part["text"].as_str().unwrap_or_default());
                        text.push(crate::brain::planning::visible(visible));
                        images.extend(files);
                    }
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
                    pictures,
                    tool_use_id,
                    content,
                    is_error,
                    truncated,
                    ..
                } => Body::ToolResult {
                    pictures,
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
        if matches!(
            item["type"].as_str(),
            Some("collabAgentToolCall" | "subAgentActivity")
        ) {
            for task in super::agents::spawned(item) {
                items.push(HistoryItem {
                    id: format!("{turn_id}/{index}/child/{}", task.key),
                    timestamp_ms: when,
                    body: Body::Task { task },
                });
            }
        }
    }
    if turn["status"] == "failed" {
        items.push(HistoryItem {
            id: format!("{turn_id}/error"),
            timestamp_ms: started,
            body: Body::Notice {
                text: super::failure(host, &turn["error"]),
            },
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_turns_are_cut_between_tools() {
        let tools: Vec<_> = (0..500)
            .map(|n| json!({"id":format!("t{n}"),"type":"commandExecution","command":"ls","status":"completed"}))
            .collect();
        let mut all = Vec::new();
        append(
            &mut all,
            &json!({"id":"turn","items":tools}),
            Path::new("."),
            protocol::HostKind::Mac,
            true,
        );
        assert_eq!(all.len(), 1000);
        let ids = |items: &[HistoryItem]| items.iter().map(|i| i.id.clone()).collect::<Vec<_>>();
        let (wanted, mut rest, mut read) = (ids(&all), all, Vec::new());
        loop {
            let mut page = rest.clone();
            let before = cut(&mut page, 99);
            assert!(page.len() <= 100);
            assert!(matches!(page[0].body, Body::ToolUse { .. }));
            read.splice(0..0, ids(&page));
            let Some(before) = before else { break };
            rest.truncate(rest.iter().position(|i| i.id == before).unwrap());
        }
        assert_eq!(read, wanted);
    }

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
                protocol::HostKind::Mac,
                true,
            );
            assert_eq!(items.len(), 2);
            assert!(matches!(&items[0].body,Body::User{text,..} if text=="Review changes"));
            assert!(matches!(&items[1].body,Body::Assistant{text} if text=="Finding"));
        }
    }
}
