//! Find saved messages without sending whole transcripts to the browser.
//! Only Claude needs a local archive. Codex owns its archive on disk.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use protocol::{Agent, ChatHit, ChatMark, DashboardEvent, HistoryBody, SessionSummary};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::PathBuf, sync::Mutex};
use uuid::Uuid;

use crate::{
    codex, flags, folders,
    routes::{
        ApiFailure, Reply, bad_request, blocking, history_page, internal, not_open, not_saved,
        resolve, session_id,
    },
    sessions,
    state::{Shared, lock, read_private, write_private},
};

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Saved {
    pinned: HashSet<String>,
    archived: HashSet<String>,
}

pub struct Marks {
    path: PathBuf,
    saved: Mutex<Saved>,
    writer: Mutex<()>,
}

impl Marks {
    pub fn load(dir: &std::path::Path) -> Self {
        let path = dir.join("chat-marks.json");
        Self {
            saved: Mutex::new(read_private(&path)),
            path,
            writer: Mutex::new(()),
        }
    }

    pub fn hidden(&self, id: Uuid) -> bool {
        lock(&self.saved).archived.contains(&id.to_string())
    }

    pub fn arrange(&self, rows: &mut Vec<SessionSummary>) {
        let saved = lock(&self.saved);
        rows.retain(|s| s.running || !saved.archived.contains(&s.session_id));
        for row in rows {
            row.pinned = saved.pinned.contains(&row.session_id);
        }
    }

    fn set(&self, id: String, mark: ChatMark) -> Result<(), ApiFailure> {
        let _write = lock(&self.writer);
        let mut next = lock(&self.saved).clone();
        match mark {
            ChatMark::Archive => next.archived.insert(id),
            ChatMark::Restore => next.archived.remove(&id),
            ChatMark::Pin => next.pinned.insert(id),
            ChatMark::Unpin => next.pinned.remove(&id),
        };
        let bytes = serde_json::to_vec(&next).map_err(|_| internal())?;
        write_private(&self.path, &bytes).map_err(|e| not_saved("chat-marks.json", &e))?;
        *lock(&self.saved) = next;
        Ok(())
    }
}

pub async fn mark(
    State(state): State<Shared>,
    Path(raw): Path<String>,
    Json(mark): Json<ChatMark>,
) -> Result<StatusCode, ApiFailure> {
    let id = session_id(&raw)?;
    let shared = state.clone();
    if let Some(chat) = state.chats.get(id).filter(|c| c.agent == Agent::Codex) {
        let cwd = resolve(&state, &chat.folder).await?;
        if !state.trust.is_trusted(&cwd) {
            return Err(bad_request("Trust this folder first"));
        }
        let thread = chat.thread.ok_or_else(not_open)?;
        match mark {
            ChatMark::Archive => codex::change(&state, id, None).await?,
            ChatMark::Restore => {
                let client = state
                    .codex
                    .connect(&state)
                    .await
                    .map_err(|s| bad_request(&s))?;
                client
                    .call("thread/unarchive", serde_json::json!({"threadId":thread}))
                    .await
                    .map_err(|s| bad_request(&s))?;
                state.codex_index.refresh(&state, &chat.folder);
            }
            _ => blocking(move || shared.marks.set(raw, mark)).await??,
        }
    } else {
        blocking(move || {
            if folders::transcripts_of(&shared, id).is_empty() {
                return Err(not_open());
            }
            if matches!(mark, ChatMark::Archive)
                && (shared.runner.session(id).is_active()
                    || crate::live::held_since(&shared.config.live_sessions_dir(), id, &[])
                        .is_some())
            {
                return Err(bad_request("Close or stop this chat before archiving it"));
            }
            shared.marks.set(raw, mark)
        })
        .await??;
    }
    if matches!(mark, ChatMark::Archive) {
        flags::seen(&state, id)
    }
    state.notify(DashboardEvent::FoldersChanged);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Scope {
    agent: Agent,
    archived: bool,
}

/// Ask separately, so a slow Codex cannot delay matches from Claude.
pub async fn list(
    State(state): State<Shared>,
    Path(name): Path<String>,
    Query(scope): Query<Scope>,
) -> Reply<Vec<SessionSummary>> {
    let cwd = resolve(&state, &name).await?;
    if scope.agent == Agent::Codex {
        return codex::list::load(&state, &name, scope.archived)
            .await
            .map(Json)
            .map_err(|s| bad_request(&s));
    }
    let _slot = state.scan_slots.acquire().await.map_err(|_| internal())?;
    let shared = state.clone();
    blocking(move || {
        let mut list: Vec<_> = folders::session_files(&shared, &cwd)
            .into_iter()
            .filter(|file| shared.marks.hidden(file.id) == scope.archived)
            .filter_map(|file| sessions::summarize(&shared, file))
            .collect();
        list.sort_by_key(|row| std::cmp::Reverse(row.updated_at_ms));
        Json(list)
    })
    .await
}

#[derive(Deserialize)]
pub struct Search {
    text: String,
    before: Option<u64>,
}

fn excerpt(text: &str, needle: &str) -> Option<String> {
    // Case conversion can expand even a single character. Locate the match
    // in the folded string and take the excerpt from the original.
    let lower = text.to_lowercase();
    let pos = lower.find(needle)?;
    let start = if lower.len() == text.len() && text.is_char_boundary(pos) {
        pos
    } else {
        let mut at = 0;
        text.char_indices()
            .find_map(|(i, c)| {
                at += c.to_lowercase().map(char::len_utf8).sum::<usize>();
                (at > pos).then_some(i)
            })
            .unwrap_or(0)
    };
    let from = text[..start]
        .char_indices()
        .rev()
        .nth(39)
        .map_or(0, |(i, _)| i);
    let to = text[start..]
        .char_indices()
        .nth(120)
        .map_or(text.len(), |(i, _)| start + i);
    let snippet = text[from..to]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    Some(format!(
        "{}{}{}",
        if from > 0 { "…" } else { "" },
        snippet,
        if to < text.len() { "…" } else { "" }
    ))
}

/// One page per request, so that typing again soon stops even a very long search.
pub async fn find(
    State(state): State<Shared>,
    Path(raw): Path<String>,
    Json(query): Json<Search>,
) -> Reply<protocol::ChatHits> {
    let needle = query.text.trim().to_lowercase();
    if needle.is_empty() || needle.len() > 2048 {
        return Err(bad_request("Enter a shorter search term"));
    }
    let id = session_id(&raw)?;
    let Json(page) = history_page(state, id, query.before, 400).await?;
    blocking(move || {
        let hits = page
            .items
            .into_iter()
            .rev()
            .filter_map(|item| {
                let text = match item.body {
                    HistoryBody::User { text, .. } | HistoryBody::Assistant { text } => text,
                    HistoryBody::LiveMessage { message } => message.text,
                    _ => return None,
                };
                Some(ChatHit {
                    item: item.id,
                    excerpt: excerpt(&text, &needle)?,
                })
            })
            .collect();
        Json(protocol::ChatHits {
            hits,
            before: page.prev_cursor,
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_ignore_case_and_keep_the_original_text() {
        assert_eq!(
            excerpt("İstanbul,\nhello!", "hello").as_deref(),
            Some("İstanbul, hello!")
        );
        let text = format!("{}Crème{}", "あ".repeat(400), "🍏".repeat(500));
        let shown = excerpt(&text, "crème").unwrap();
        assert!(shown.starts_with('…') && shown.ends_with('…') && shown.contains("Crème"));
        assert!(shown.chars().count() <= 162);
        assert_eq!(excerpt(&text, "other"), None);
    }
}
