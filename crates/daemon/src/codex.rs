//! Runs over the shared Codex app-server. Each turn listens only to its own thread.
mod events;
mod server;
use crate::{runner::Run, transcript::trim_output};
use protocol::ChatEvent;
use serde_json::{Value, json};
pub use server::Server;
use std::{path::PathBuf, time::Duration};
use tokio_util::sync::CancellationToken;

const LOGIN: &str = "Run `codex login` on the Mac";
fn failure(error: &Value) -> String {
    let message = error["message"]
        .as_str()
        .unwrap_or("Codex could not finish this turn");
    let lower = message.to_ascii_lowercase();
    if error["codexErrorInfo"] == "unauthorized"
        || [
            "not logged in",
            "not signed in",
            "unauthorized",
            "codex login",
            "authentication required",
            "401",
        ]
        .iter()
        .any(|word| lower.contains(word))
    {
        return LOGIN.into();
    }
    if lower.contains("already has") || lower.contains("another writer") {
        return "This Codex chat is open elsewhere. Close it there first.".into();
    }
    if error["codexErrorInfo"] == "usageLimitExceeded" {
        return "The Codex usage limit has been reached.".into();
    }
    trim_output(message.to_owned()).0
}

pub async fn turn(
    run: &mut Run,
    cwd: PathBuf,
    text: String,
    files: Vec<PathBuf>,
    abort: CancellationToken,
) -> Result<bool, String> {
    let state = run.state.clone();
    let id = run.session.id;
    let mut chat = state.chats.get(id).ok_or("Unknown chat")?;
    let client = state.codex.connect(&state).await?;
    let account = client
        .call("account/read", json!({"refreshToken":false}))
        .await?;
    if account["requiresOpenaiAuth"] == true && account["account"].is_null() {
        return Err(LOGIN.into());
    }
    if abort.is_cancelled() {
        return Ok(true);
    }
    let (approval, sandbox, policy) = if run.options.plan {
        ("never", "read-only", "readOnly")
    } else if state
        .settings
        .bypass(state.config.permission_mode.as_deref())
    {
        ("never", "danger-full-access", "dangerFullAccess")
    } else {
        ("on-request", "workspace-write", "workspaceWrite")
    };
    let mut params = json!({
        "cwd":cwd, "approvalPolicy":approval, "sandbox":sandbox,
        "approvalsReviewer":"user"
    });
    let method = if let Some(thread) = &chat.thread {
        params["threadId"] = json!(thread);
        params["excludeTurns"] = json!(true);
        "thread/resume"
    } else {
        "thread/start"
    };
    let result = client.call(method, params).await?;
    let thread = result["thread"]["id"]
        .as_str()
        .ok_or("Codex returned no thread")?
        .to_owned();
    if chat.thread.as_ref().is_some_and(|old| old != &thread) {
        return Err("Codex returned a different thread".into());
    }
    if abort.is_cancelled() {
        return Ok(true);
    }
    let mut stream = client.listen(thread.clone()).await?;
    let mut input = Vec::new();
    if !text.is_empty() {
        input.push(json!({"type":"text","text":text}))
    }
    input.extend(
        files
            .into_iter()
            .map(|path| json!({"type":"localImage","path":path})),
    );
    if chat.thread.is_none() {
        chat.thread = Some(thread.clone());
        let shared = state.clone();
        tokio::task::spawn_blocking(move || shared.chats.save(id, chat))
            .await
            .map_err(|_| "Cannot save this chat")?
            .map_err(|_| "Cannot save this chat")?;
    }
    let params = json!({
        "threadId":thread,
        "input":input,
        "approvalPolicy":approval,
        "sandboxPolicy":{"type":policy}
    });
    let result = client.call("turn/start", params).await?;
    let turn = result["turn"]["id"]
        .as_str()
        .ok_or("Codex returned no turn")?;
    let mut events = events::Events::default();
    let mut stopping = false;
    let mut error = None;
    loop {
        let message = tokio::select! {
            _ = abort.cancelled(), if !stopping => {
                stopping = true;
                let params = json!({"threadId":thread,"turnId":turn});
                // The first interrupt can arrive before the turn is active.
                if client.call("turn/interrupt", params.clone()).await.is_err() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    if let Err(message) = client.call("turn/interrupt", params).await {
                        run.event(ChatEvent::Notice { text: message });
                    }
                }
                continue;
            }
            _ = run.flush_due() => {
                run.flush();
                continue;
            }
            msg = stream.recv() => msg.ok_or(server::LOST)?,
        };
        let p = &message["params"];
        if p["turnId"].as_str().is_some_and(|id| id != turn) {
            continue;
        }
        let Some(method) = message["method"].as_str() else {
            continue;
        };
        match method {
            "turn/completed" if p["turn"]["id"] == turn => {
                return match p["turn"]["status"].as_str() {
                    Some("interrupted") => Ok(true),
                    Some("completed") if error.is_none() => Ok(false),
                    _ => Err(error.unwrap_or_else(|| failure(&p["turn"]["error"]))),
                };
            }
            "error" if p["willRetry"] == true => run.event(ChatEvent::Notice {
                text: failure(&p["error"]),
            }),
            "error" => error = Some(failure(&p["error"])),
            _ => {
                if let Some(event) = events.translate(method, p) {
                    run.event(event)
                }
            }
        }
    }
}
