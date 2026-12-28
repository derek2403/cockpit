//! The session list of a folder, and renaming or deleting one of them.

use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::http::StatusCode;
use protocol::{Agent, SessionSummary};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::{
    files::trash,
    folders::{self, SessionFile},
    live,
    routes::ApiFailure,
    state::{Shared, lock, millis, read_private, write_private},
};

#[derive(Clone, Serialize, Deserialize)]
pub struct Chat {
    pub folder: String,
    pub agent: Agent,
    pub thread: Option<String>,
    /// Missing in older records. Never replace a thread of unknown history.
    #[serde(default)]
    pub unconfirmed: bool,
}

/// A Claude transcript also identifies its agent. An empty chat has only this record.
pub struct Chats {
    path: PathBuf,
    entries: Mutex<HashMap<String, Chat>>,
    writer: Mutex<()>,
    pending: Mutex<HashMap<(String, String), Uuid>>,
}

/// A thread may appear in thread/list while turn/start is still in flight.
/// Keep its identity in memory until the mapping is durable or the call fails.
pub struct Reservation<'a> {
    chats: &'a Chats,
    key: (String, String),
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        lock(&self.chats.pending).remove(&self.key);
    }
}
impl Chats {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("chats.json");
        Self {
            entries: Mutex::new(read_private(&path)),
            pending: Default::default(),
            writer: Mutex::new(()),
            path,
        }
    }
    pub fn reserve(&self, folder: &str, thread: &str, id: Uuid) -> Reservation<'_> {
        let key = (folder.to_owned(), thread.to_owned());
        lock(&self.pending).insert(key.clone(), id);
        Reservation { chats: self, key }
    }

    pub fn get(&self, id: Uuid) -> Option<Chat> {
        lock(&self.entries).get(&id.to_string()).cloned()
    }
    pub fn is_codex(&self, id: Uuid) -> bool {
        self.get(id).is_some_and(|chat| chat.agent == Agent::Codex)
    }

    /// Resolve the ids of a whole page in one write. A thread started here
    /// keeps its original cockpit id, even after a restart.
    pub fn identify(&self, folder: &str, rows: &mut [SessionSummary]) -> io::Result<()> {
        let _writer = lock(&self.writer);
        let mut next = lock(&self.entries).clone();
        let mut known: HashMap<_, _> = next
            .iter()
            .filter(|(_, c)| c.folder == folder && c.agent == Agent::Codex)
            .filter_map(|(id, c)| Some((c.thread.clone()?, id.clone())))
            .collect();
        for ((name, thread), id) in lock(&self.pending).iter() {
            if name == folder {
                known.insert(thread.clone(), id.to_string());
            }
        }
        let old = next.len();
        for row in rows {
            if let Some(id) = known.get(&row.session_id) {
                row.session_id = id.clone();
            } else {
                let id = Uuid::new_v4().to_string();
                let thread = std::mem::replace(&mut row.session_id, id.clone());
                next.insert(
                    id,
                    Chat {
                        folder: folder.into(),
                        agent: Agent::Codex,
                        thread: Some(thread),
                        unconfirmed: false,
                    },
                );
            }
        }
        if old != next.len() {
            write_private(&self.path, &serde_json::to_vec(&next)?)?;
            *lock(&self.entries) = next;
        }
        Ok(())
    }

    pub fn save(&self, id: Uuid, chat: Chat) -> io::Result<()> {
        // Readers do not wait for the disk.
        let _writer = lock(&self.writer);
        let mut next = lock(&self.entries).clone();
        next.insert(id.to_string(), chat);
        write_private(&self.path, &serde_json::to_vec(&next)?)?;
        *lock(&self.entries) = next;
        Ok(())
    }
}

const UNTITLED: &str = "Untitled session";
const MAX_NAME_CHARS: usize = 100;

pub async fn list(state: &Shared, name: String, folder: PathBuf) -> Vec<SessionSummary> {
    state.codex_index.refresh(state, &name);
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

    let rows = state.codex_index.rows(&name);
    let shared = Arc::clone(state);
    let rows = tokio::task::spawn_blocking(move || with_state(&shared, rows)).await;
    sessions.extend(rows.unwrap_or_default());
    for run in state.runner.active_in(&name) {
        let session_id = run.id.to_string();
        match sessions.iter_mut().find(|s| s.session_id == session_id) {
            Some(session) => {
                if session.agent == Agent::Codex {
                    session.updated_at_ms = session.updated_at_ms.max(run.started_ms);
                    // Our own server may have it open before we know.
                    session.open_elsewhere = false;
                }
                session.running = true;
                session.waiting = run.waiting;
            }
            // The CLI has not written anything yet.
            None => sessions.push(SessionSummary {
                pinned: false,
                in_task: false,
                agent: state.chats.get(run.id).map(|c| c.agent).unwrap_or_default(),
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
    state.marks.arrange(&mut sessions);
    sessions.sort_by(|a, b| {
        b.pinned.cmp(&a.pinned).then_with(|| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.session_id.cmp(&b.session_id))
        })
    });
    sessions
}

/// What Codex itself does not say of its chats. Blocking.
fn with_state(state: &Shared, mut rows: Vec<SessionSummary>) -> Vec<SessionSummary> {
    let working = crate::codex::writers::threads(state);
    for row in &mut rows {
        let Some(id) = folders::parse_session_id(&row.session_id) else {
            continue;
        };
        row.flag = state.flags.get(id);
        row.open_elsewhere = state
            .chats
            .get(id)
            .and_then(|chat| chat.thread)
            .is_some_and(|thread| {
                row.running = working.contains(&thread);
                state.codex.is_elsewhere(state, &thread)
            });
    }
    rows
}

/// Moves a chat to the Trash. Blocking.
pub fn delete(state: &Shared, id: Uuid) -> Result<(), ApiFailure> {
    let refused = |why: &str| Err(ApiFailure(StatusCode::UNPROCESSABLE_ENTITY, why.into()));
    if state.runner.session(id).is_active() {
        return refused("Claude is working in this chat. Stop it first.");
    }
    if live::held_since(&state.config.live_sessions_dir(), id, &[]).is_some() {
        return refused(&crate::config::host_text(
            state.config.host,
            "This chat is open in Claude Code elsewhere on the Mac. Close it there first.",
        ));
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

/// Gives a chat a name, also while it is in use. Blocking.
pub fn title(name: &str) -> Result<String, ApiFailure> {
    let words: Vec<&str> = name.split_whitespace().collect();
    let name: String = words.join(" ").chars().take(MAX_NAME_CHARS).collect();
    if name.is_empty() {
        let why = "The name is empty".into();
        return Err(ApiFailure(StatusCode::UNPROCESSABLE_ENTITY, why));
    }
    Ok(name)
}

pub fn rename(state: &Shared, id: Uuid, name: &str) -> Result<(), ApiFailure> {
    let name = title(name)?;
    let transcripts = folders::transcripts_of(state, id);
    if transcripts.is_empty() {
        let why = "This chat is not saved yet. Try again in a moment.".into();
        return Err(ApiFailure(StatusCode::NOT_FOUND, why));
    }
    for transcript in transcripts {
        add_title(&transcript, id, &name).map_err(|e| {
            tracing::warn!("cannot rename {}: {e}", transcript.display());
            let why = "The chat cannot be renamed".into();
            ApiFailure(StatusCode::INTERNAL_SERVER_ERROR, why)
        })?;
    }
    Ok(())
}

/// The line that `/rename` of the CLI adds. In one write at the end of the file, so that it
/// does not mix with what the CLI writes meanwhile.
fn add_title(transcript: &Path, id: Uuid, title: &str) -> io::Result<()> {
    let record = serde_json::json!({
        "type": "custom-title", "customTitle": title, "sessionId": id.to_string(),
    });
    let mut file = fs::OpenOptions::new().append(true).open(transcript)?;
    let before = file.metadata()?;
    let line = format!("{record}\n");
    file.write_all(line.as_bytes())?;
    // A name is no activity: the chat keeps its place in the list, unless Claude wrote as well.
    if file.metadata()?.len() == before.len() + line.len() as u64 {
        file.set_modified(before.modified()?)?;
    }
    Ok(())
}

pub(crate) fn summarize(state: &Shared, file: SessionFile) -> Option<SessionSummary> {
    let summary = state
        .transcripts
        .summary(&file.path)
        .inspect_err(|e| tracing::warn!("cannot read {}: {e}", file.path.display()))
        .ok()?;
    Some(SessionSummary {
        pinned: false,
        in_task: false,
        agent: Default::default(),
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn listing_during_the_first_turn_keeps_the_id() {
        let dir = tempfile::tempdir().unwrap();
        let chats = Chats::load(dir.path());
        let id = Uuid::new_v4();
        let mut chat = Chat {
            folder: "app".into(),
            agent: Agent::Codex,
            thread: None,
            unconfirmed: false,
        };
        chats.save(id, chat.clone()).unwrap();
        let pending = chats.reserve("app", "thread", id);
        let list = |chats: &Chats| {
            let mut rows = [SessionSummary {
                pinned: false,
                in_task: false,
                session_id: "thread".into(),
                agent: Agent::Codex,
                title: String::new(),
                message_count: 0,
                updated_at_ms: 0,
                running: false,
                waiting: false,
                open_elsewhere: false,
                flag: None,
            }];
            chats.identify("app", &mut rows).unwrap();
            assert_eq!(rows[0].session_id, id.to_string());
            assert_eq!(lock(&chats.entries).len(), 1);
        };
        list(&chats);
        assert!(Chats::load(dir.path()).get(id).unwrap().thread.is_none());
        chat.thread = Some("thread".into());
        chats.save(id, chat).unwrap();
        drop(pending);
        list(&Chats::load(dir.path()));
    }
}
