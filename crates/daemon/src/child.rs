//! A subagent shares the parent's run, approvals and lifetime. Its transcript is separate.
use crate::{
    codex, folders,
    routes::{Reply, bad_request, blocking, not_open, resolve, session_id},
    runner,
    state::Shared,
    transcript,
};
use axum::{
    Json,
    extract::{Path, Query, State},
};
use protocol::{Agent, ChildPage, TaskKind};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct Which {
    folder: String,
    key: String,
    before: Option<String>,
}

pub async fn read(
    State(state): State<Shared>,
    Path(id): Path<String>,
    Query(Which {
        folder,
        key,
        before,
    }): Query<Which>,
) -> Reply<ChildPage> {
    let id = session_id(&id)?;
    let chat = state.chats.get(id);
    if key.is_empty() || chat.as_ref().is_some_and(|c| c.folder != folder) {
        return Err(not_open());
    }
    let cwd = resolve(&state, &folder).await?;
    let session = state.runner.session(id);
    if let Some(chat) = chat.filter(|c| c.agent == Agent::Codex) {
        if !state.trust.is_trusted(&cwd) {
            return Err(bad_request("Trust this folder first"));
        }
        let parent = chat.thread.ok_or_else(not_open)?;
        let attached = crate::state::lock(&session.children).contains(&key);
        return codex::child_page(&state, &parent, &key, before, attached).await;
    }
    let active = session.open_tasks.borrow().as_ref().and_then(|tasks| {
        tasks
            .iter()
            .find(|t| t.info.kind == TaskKind::Agent && t.info.key == key)
            .and_then(|t| t.id.clone())
    });
    let can_send = active.is_some() && session.is_active();
    // Nested launches can be absent from the root transcript. Resolve only
    // ids this session learned from Claude, never a path from the request.
    let child_id = active.or_else(|| session.child_id(&key));
    let before = before
        .map(|s| s.parse())
        .transpose()
        .map_err(|_| bad_request("Invalid page"))?;
    let _slot = state.scan_slots.acquire().await.map_err(|_| not_open())?;
    let state = state.clone();
    let page = blocking(move || {
        let parent = folders::session_files(&state, &cwd)
            .into_iter()
            .find(|file| file.id == id)?;
        transcript::child_page(&parent.path, &key, child_id, before)
    })
    .await?
    .ok_or_else(|| bad_request("Claude has no saved transcript for this subagent yet"))?;
    Ok(Json(ChildPage {
        items: page.items,
        before: page.prev_cursor.map(|n| n.to_string()),
        can_send,
    }))
}

#[derive(Deserialize)]
pub struct Message {
    key: String,
    text: String,
}

pub async fn send(
    State(state): State<Shared>,
    Path(id): Path<String>,
    Json(Message { key, text }): Json<Message>,
) -> Reply<()> {
    let id = session_id(&id)?;
    let session = state.runner.session(id);
    runner::say(&state, &session, text, vec![], Some(key))
        .await
        .map(Json)
        .map_err(|e| bad_request(&e))
}
