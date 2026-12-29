//! A persistent copy is created by the CLI that owns the transcript.
use axum::{
    Json,
    extract::{Path, State},
};
use protocol::{Agent, DashboardEvent, NewSession, SessionSummary};
use serde::Deserialize;
use serde_json::json;
use std::{
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    process::Stdio,
    time::Duration,
};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::{
    routes::{ApiFailure, Reply, bad_request, blocking, not_open, resolve, session_id},
    runner, sessions,
    state::Shared,
    transcript,
};

#[derive(Deserialize)]
pub struct Fork {
    pub folder: String,
    pub title: String,
    pub item: Option<String>,
}

pub async fn fork(
    State(state): State<Shared>,
    Path(source): Path<String>,
    Json(wanted): Json<Fork>,
) -> Reply<NewSession> {
    state.work().await?;
    let id = session_id(&source)?;
    let cwd = resolve(&state, &wanted.folder).await?;
    if !state.trust.is_trusted(&cwd) {
        return Err(bad_request("Trust this folder first"));
    }
    let title = sessions::title(&format!("Fork of {}", wanted.title))?;
    let chat = state.chats.get(id);
    if chat.as_ref().is_some_and(|c| c.folder != wanted.folder) {
        return Err(not_open());
    }
    let (agent, session_id) = if let Some(chat) = chat.filter(|c| c.agent == Agent::Codex) {
        let thread = chat.thread.ok_or_else(not_open)?;
        let client = state
            .codex
            .connect(&state)
            .await
            .map_err(|e| bad_request(&e))?;
        let mut params = json!({"threadId":thread,"cwd":cwd,"ephemeral":false,"excludeTurns":true,"approvalPolicy":"never","sandbox":"read-only"});
        if let Some(item) = wanted.item {
            let turn = item
                .split_once('/')
                .filter(|(turn, _)| !turn.is_empty())
                .ok_or_else(invalid)?
                .0;
            params["lastTurnId"] = json!(turn);
        }
        let reply = client
            .call("thread/fork", params)
            .await
            .map_err(|e| bad_request(&e))?;
        let fork = &reply["thread"];
        let target = fork["id"]
            .as_str()
            .filter(|s| !s.is_empty() && *s != thread)
            .ok_or_else(invalid)?
            .to_owned();
        if fork["ephemeral"] == true
            || fork["forkedFromId"]
                .as_str()
                .is_some_and(|source| source != thread)
        {
            return Err(invalid());
        }
        let named = client
            .call("thread/name/set", json!({"threadId":target,"name":title}))
            .await;
        let _ = client
            .call("thread/unsubscribe", json!({"threadId":target}))
            .await;
        let mut row = SessionSummary {
            agent: Agent::Codex,
            session_id: target,
            title,
            updated_at_ms: 0,
            message_count: 0,
            running: false,
            waiting: false,
            open_elsewhere: false,
            pinned: false,
            in_task: false,
            flag: None,
        };
        let shared = state.clone();
        let folder = wanted.folder.clone();
        let target = blocking(move || {
            shared
                .chats
                .identify(&folder, std::slice::from_mut(&mut row))
                .map_err(|e| crate::routes::not_saved("chats.json", &e))?;
            Ok::<_, ApiFailure>(row.session_id)
        })
        .await??;
        state.codex_index.refresh(&state, &wanted.folder);
        named.map_err(|e| bad_request(&e))?;
        (Agent::Codex, target)
    } else {
        let shared = state.clone();
        let folder = wanted.folder.clone();
        let at = blocking(move || {
            let (_, source) = runner::locate(&shared, &folder, id).map_err(|s| bad_request(&s))?;
            let path = source.ok_or_else(not_open)?;
            wanted.item.map(|item| reply_id(&path, &item)).transpose()
        })
        .await??;
        let target = Uuid::new_v4();
        let mut cli = runner::claude(&state.config, &cwd);
        cli.arg("--resume")
            .arg(source)
            .arg("--fork-session")
            .arg("--session-id")
            .arg(target.to_string())
            .args([
                "--tools",
                "",
                "--strict-mcp-config",
                "--settings",
                r#"{"disableAllHooks":true}"#,
            ]);
        if let Some(at) = at {
            cli.arg("--resume-session-at").arg(at.to_string());
        }
        let role = state.work().await?;
        let mut child = cli
            .kill_on_drop(true)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| bad_request("Could not start Claude"))?;
        drop(role);
        // A local command saves the fork without asking the model a question.
        let mut input = child.stdin.take().ok_or_else(invalid)?;
        input
            .write_all(b"/context\n")
            .await
            .map_err(|_| invalid())?;
        drop(input);
        let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await
            .map_err(|_| bad_request("Claude took too long to fork the chat"))?
            .map_err(|_| invalid())?;
        if !status.success() {
            return Err(invalid());
        }
        let shared = state.clone();
        let folder = wanted.folder.clone();
        blocking(move || {
            let (_, path) =
                runner::locate(&shared, &folder, target).map_err(|e| bad_request(&e))?;
            if !path.is_some_and(|p| transcript::has_messages(&p).unwrap_or(false)) {
                return Err(invalid());
            }
            sessions::rename(&shared, target, &title)
        })
        .await??;
        (Agent::Claude, target.to_string())
    };
    state.notify(DashboardEvent::FoldersChanged);
    Ok(Json(NewSession {
        folder: wanted.folder,
        agent,
        session_id,
    }))
}

fn invalid() -> ApiFailure {
    bad_request("Could not fork this chat at that point")
}

/// History IDs are line offsets with a block number. Read just the selected
/// line and give Claude the message UUID from disk, never one from the browser.
fn reply_id(path: &std::path::Path, item: &str) -> Result<Uuid, ApiFailure> {
    let offset = item
        .split_once(':')
        .and_then(|(s, _)| s.parse::<u64>().ok())
        .ok_or_else(invalid)?;
    let mut file = std::fs::File::open(path).map_err(|_| invalid())?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset - 1))
            .map_err(|_| invalid())?;
        let mut byte = [0];
        file.read_exact(&mut byte).map_err(|_| invalid())?;
        if byte[0] != b'\n' {
            return Err(invalid());
        }
    }
    let mut line = Vec::new();
    BufReader::new(file.take(32 << 20))
        .read_until(b'\n', &mut line)
        .map_err(|_| invalid())?;
    #[derive(Deserialize)]
    struct Message {
        uuid: String,
        #[serde(rename = "type")]
        kind: String,
    }
    let msg: Message = serde_json::from_slice(&line).map_err(|_| invalid())?;
    if msg.kind != "assistant" {
        return Err(invalid());
    }
    Uuid::parse_str(&msg.uuid).map_err(|_| invalid())
}
