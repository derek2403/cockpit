//! The session list of a folder, and deleting one of them.

use std::{path::PathBuf, sync::Arc};

use axum::http::StatusCode;
use protocol::SessionSummary;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::{
    files::trash,
    folders::{self, SessionFile},
    live,
    routes::ApiFailure,
    state::{Shared, millis},
};

const UNTITLED: &str = "Untitled session";

pub async fn list(state: &Shared, name: String, folder: PathBuf) -> Vec<SessionSummary> {
    let shared = Arc::clone(state);
    let (files, live) = tokio::task::spawn_blocking(move || {
        let groups = shared.process_groups();
        (
            folders::session_files(&shared, &folder),
            live::list(&shared.config.live_sessions_dir(), &groups),
        )
    })
    .await
    .unwrap_or_default();

    let mut scans = JoinSet::new();
    for file in files {
        let state = Arc::clone(state);
        scans.spawn(async move {
            let _slot = state.scan_slots.acquire().await.ok()?;
            let shared = Arc::clone(&state);
            tokio::task::spawn_blocking(move || summarize(&shared, file))
                .await
                .ok()?
        });
    }
    let mut sessions: Vec<SessionSummary> = scans.join_all().await.into_iter().flatten().collect();

    for run in state.runner.active_in(&name) {
        let session_id = run.id.to_string();
        match sessions.iter_mut().find(|s| s.session_id == session_id) {
            Some(session) => {
                session.running = true;
                session.waiting = run.waiting;
            }
            // The CLI has not written anything yet.
            None => sessions.push(SessionSummary {
                session_id,
                title: run.title.unwrap_or_else(|| UNTITLED.to_owned()),
                updated_at_ms: run.started_ms,
                message_count: 1,
                running: true,
                waiting: run.waiting,
                open_elsewhere: false,
                flag: None,
            }),
        }
    }
    let asking = state.outside.sessions();
    for session in &mut sessions {
        for other in live.iter().filter(|l| l.session_id == session.session_id) {
            session.open_elsewhere = true;
            session.running |= other.is_busy();
        }
        session.waiting |= asking.contains(&session.session_id);
    }
    sessions.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    sessions
}

/// Moves a chat to the Trash. Blocking.
pub fn delete(state: &Shared, id: Uuid) -> Result<(), ApiFailure> {
    let refused = |why: &str| Err(ApiFailure(StatusCode::UNPROCESSABLE_ENTITY, why.into()));
    if state.runner.session(id).is_active() {
        return refused("Claude is working in this chat. Stop it first.");
    }
    if live::held_since(&state.config.live_sessions_dir(), id, &[]).is_some() {
        return refused(
            "This chat is open in Claude Code elsewhere on the Mac. Close it there first.",
        );
    }
    let transcripts = folders::transcripts_of(state, id);
    if transcripts.is_empty() {
        return Err(ApiFailure(StatusCode::NOT_FOUND, "no such chat".into()));
    }
    for transcript in transcripts {
        // Beside it, a directory of the same name has its subagents and long results.
        for path in [transcript.clone(), transcript.with_extension("")] {
            if path.symlink_metadata().is_err() {
                continue;
            }
            trash::put(&path, &state.config.home).map_err(|e| {
                tracing::warn!("cannot delete {}: {e}", path.display());
                ApiFailure(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "The chat cannot be moved to the Trash".into(),
                )
            })?;
        }
    }
    tracing::info!(session = %id, "chat moved to the Trash");
    Ok(())
}

fn summarize(state: &Shared, file: SessionFile) -> Option<SessionSummary> {
    let summary = state
        .transcripts
        .summary(&file.path)
        .inspect_err(|e| tracing::warn!("cannot read {}: {e}", file.path.display()))
        .ok()?;
    Some(SessionSummary {
        session_id: file.id.to_string(),
        title: summary.title.unwrap_or_else(|| UNTITLED.to_owned()),
        updated_at_ms: millis(file.modified),
        message_count: summary.message_count,
        running: false,
        waiting: false,
        open_elsewhere: false,
        flag: state.flags.get(file.id),
    })
}
