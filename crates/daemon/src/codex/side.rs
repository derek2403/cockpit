//! A side question has no cockpit session, history, flags or completion sound.
use super::{
    failure,
    server::{Client, LOST},
};
use crate::state::Shared;
use serde_json::{Value, json};
use std::path::PathBuf;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(crate) async fn ask(
    state: &Shared,
    parent: String,
    cwd: PathBuf,
    prompt: String,
    wanted: CancellationToken,
) -> Result<String, String> {
    let client = state.codex.connect(state).await?;
    let fork = client.call("thread/fork",json!({
        "threadId":parent, "cwd":cwd, "ephemeral":true, "excludeTurns":true,
        "approvalPolicy":"never", "sandbox":"read-only",
        "config":{"features":{"shell_tool":false,"multi_agent":false},"web_search":"disabled"},
        "developerInstructions":"Answer from the conversation alone. Do not call tools or take actions."
    })).await?;
    let info = &fork["thread"];
    let thread = info["id"].as_str().ok_or("Codex returned no side chat")?;
    if thread == parent
        || info["ephemeral"] != true
        || info["forkedFromId"].as_str().is_some_and(|id| id != parent)
    {
        return Err("Codex could not make a temporary copy of this chat".into());
    }
    let result = run(&client, thread, prompt, wanted).await;
    let _ = client
        .call("thread/unsubscribe", json!({"threadId":thread}))
        .await;
    result
}

async fn run(
    client: &Client,
    thread: &str,
    prompt: String,
    wanted: CancellationToken,
) -> Result<String, String> {
    let stream = client.listen(thread.into()).await?;
    if wanted.is_cancelled() {
        return Err("Side question cancelled".into());
    }
    let started = client
        .call(
            "turn/start",
            json!({
                "threadId":thread, "input":[{"type":"text","text":prompt}],
                "approvalPolicy":"never","sandboxPolicy":{"type":"readOnly"}
            }),
        )
        .await?;
    let turn = started["turn"]["id"]
        .as_str()
        .ok_or("Codex returned no turn")?;
    let reason = tokio::select! {
        _ = wanted.cancelled() => "Side question cancelled",
        answer = tokio::time::timeout(crate::btw::TIME_LIMIT,read(client,stream,turn)) => match answer {
            Ok(answer) => return answer,
            Err(_) => "Codex took too long to answer",
        }
    };
    let _ = client
        .call("turn/interrupt", json!({"threadId":thread,"turnId":turn}))
        .await;
    Err(reason.into())
}

async fn read(
    client: &Client,
    mut stream: mpsc::UnboundedReceiver<Value>,
    turn: &str,
) -> Result<String, String> {
    let mut answer = String::new();
    let mut partial = String::new();
    let mut error = None;
    while let Some(message) = stream.recv().await {
        if let Some(id) = message.get("id") {
            client.reply(json!({"id":id,"error":{"code":-32601,"message":"No approvals in a side question"}})).await?;
            continue;
        }
        let p = &message["params"];
        if p["turnId"].as_str().is_some_and(|id| id != turn) {
            continue;
        }
        match message["method"].as_str() {
            Some("item/agentMessage/delta") => {
                partial.push_str(p["delta"].as_str().unwrap_or_default())
            }
            Some("item/completed") if p["item"]["type"] == "agentMessage" => {
                answer = p["item"]["text"].as_str().unwrap_or(&partial).to_owned();
                partial.clear();
            }
            Some("error") if p["willRetry"] != true => {
                error = Some(failure(client.host, &p["error"]))
            }
            Some("turn/completed") if p["turn"]["id"] == turn => {
                if p["turn"]["status"] != "completed" || error.is_some() {
                    return Err(error.unwrap_or_else(|| failure(client.host, &p["turn"]["error"])));
                }
                if !partial.is_empty() {
                    answer = partial
                }
                if answer.trim().is_empty() {
                    return Err("Codex gave no answer".into());
                }
                return Ok(answer);
            }
            _ => {}
        }
    }
    Err(LOST.into())
}
