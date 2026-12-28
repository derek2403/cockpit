//! Runs over the shared Codex app-server. Each turn listens only to its own thread.
mod agents;
mod controls;
pub use controls::{models, usage};
mod events;
mod history;
pub use history::{Cursors, page};
pub(crate) use history::{child_page, export};
pub(crate) mod list;
pub use list::Index;
mod requests;
pub(crate) use requests::Requests;
mod server;
pub(crate) mod side;
pub(crate) mod writers;
use crate::{
    runner::{Change, Run, Word},
    transcript::trim_output,
};
use protocol::{ChatEvent, HostKind};
use serde_json::{Value, json};
pub use server::Server;
use std::{path::PathBuf, time::Duration};
use tokio_util::sync::CancellationToken;

const LOGIN: &str = "Run `codex login` on the Mac";
const NEEDS_SANDBOX: &str = "This Codex turn needs a sandbox, which this server does not offer.";
fn missing(reason: &str) -> bool {
    reason.to_ascii_lowercase().contains("no rollout found")
}

pub(crate) const ELSEWHERE: &str =
    "This chat is open in Codex elsewhere on the Mac. Close it there first.";

fn failure(host: protocol::HostKind, error: &Value) -> String {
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
        return crate::config::host_text(host, LOGIN);
    }
    if lower.contains("already has") || lower.contains("another writer") {
        return crate::config::host_text(host, ELSEWHERE);
    }
    if error["codexErrorInfo"] == "usageLimitExceeded" {
        return "The Codex usage limit has been reached.".into();
    }
    trim_output(message.to_owned()).0
}

#[test]
fn codex_messages_name_the_host_and_leave_external_errors_alone() {
    use protocol::HostKind::{Mac, Server};
    for message in ["another writer", "unauthorized"] {
        let error = json!({"message": message});
        assert!(failure(Mac, &error).contains("the Mac"));
        assert!(failure(Server, &error).contains("the server"));
    }
    let error = json!({"message":"Could not find /work/the Mac"});
    assert_eq!(failure(Server, &error), "Could not find /work/the Mac");
}

fn user_input(text: String, files: Vec<PathBuf>) -> Value {
    let (documents, files): (Vec<_>, Vec<_>) = files.into_iter().partition(|file| {
        file.file_name()
            .and_then(|s| s.to_str())
            .is_some_and(crate::uploads::is_document)
    });
    let text = crate::uploads::prompt(text, &documents);
    let mut input = Vec::new();
    if !text.is_empty() {
        input.push(json!({"type":"text","text":text}))
    }
    input.extend(
        files
            .into_iter()
            .map(|path| json!({"type":"localImage","path":path})),
    );
    Value::Array(input)
}

async fn steer(
    run: &mut Run,
    client: &server::Client,
    thread: &str,
    turn: &str,
    id: &str,
    change: Change,
) -> Result<(), String> {
    let message = run.waiting(id).ok_or("That message is no longer waiting")?;
    if change == Change::Withdraw {
        return run.change(id, change);
    }
    let images = message.images.clone();
    let text = crate::brain::planning::sealed(message.text.clone());
    let state = run.state.clone();
    let files =
        tokio::task::spawn_blocking(move || crate::uploads::resolve(&state.config, &images))
            .await
            .map_err(|_| "Cannot read attachments")??;
    let params = json!({"threadId":thread,"expectedTurnId":turn,"input":user_input(text,files)});
    let result = client.call("turn/steer", params).await?;
    if result["turnId"] != turn {
        return Err("Codex did not confirm the active turn".into());
    }
    run.steered(id);
    Ok(())
}

pub async fn turn(
    run: &mut Run,
    cwd: PathBuf,
    text: String,
    files: Vec<PathBuf>,
    abort: CancellationToken,
    mut inbox: tokio::sync::mpsc::Receiver<Word>,
) -> Result<bool, String> {
    let state = run.state.clone();
    let id = run.session.id;
    let mut chat = state.chats.get(id).ok_or("Unknown chat")?;
    let member = state.brain.codex_member(id);
    let server = state.config.host == HostKind::Server;
    if server
        && (run.options.plan
            || run.options.ask_first
            || member
                .as_ref()
                .is_some_and(|m| m.roles.iter().any(|role| !role.may_edit)))
    {
        return Err(NEEDS_SANDBOX.into());
    }
    let client = state.codex.connect(&state).await?;
    let account = client
        .call("account/read", json!({"refreshToken":false}))
        .await?;
    if account["requiresOpenaiAuth"] == true && account["account"].is_null() {
        return Err(crate::config::host_text(state.config.host, LOGIN));
    }
    if abort.is_cancelled() {
        return Ok(true);
    }
    let compact = text.trim() == "/compact" && files.is_empty() && run.review.is_none();
    if compact && chat.thread.is_none() {
        return Err("Send a prompt before compacting this chat".into());
    }
    let mut settings = json!({});
    if run.options.fast || run.options.model.is_some() || run.options.effort.is_some() {
        let catalog = controls::list(&client).await?;
        let model = protocol::CodexModel::selected(&catalog.models, run.options.model.as_deref())
            .ok_or("Choose an available Codex model")?;
        settings["model"] = json!(model.value);
        if run.options.fast {
            let tier = catalog
                .fast_tiers
                .get(&model.value)
                .ok_or("Fast is unavailable for this Codex model")?;
            settings["serviceTierForTurn"] = json!(tier);
        }
        if let Some(effort) = run
            .options
            .effort
            .as_ref()
            .or(model.default_effort.as_ref())
        {
            if !model.efforts.contains(effort) {
                return Err("Choose an effort supported by this Codex model".into());
            }
            settings["effort"] = json!(effort);
        }
    }
    let (approval, sandbox, policy) = if run.options.plan {
        ("never", "read-only", "readOnly")
    } else if !run.options.ask_first
        && !state.brain.push_blocked()
        && state
            .settings
            .bypass(state.config.permission_mode.as_deref())
    {
        ("never", "danger-full-access", "dangerFullAccess")
    } else if server {
        // The effective permission mode or the push restriction requires workspace-write.
        return Err(NEEDS_SANDBOX.into());
    } else {
        ("on-request", "workspace-write", "workspaceWrite")
    };
    let mut params = json!({
        "cwd":cwd, "approvalPolicy":approval, "sandbox":sandbox,
        "approvalsReviewer":"user"
    });
    if let Some(access) = &mut run.access {
        let agents = member
            .as_ref()
            .map_or_else(|| json!({}), |m| state.brain.codex_agents(m));
        access.codex(&mut params, agents);
    }
    if state.brain.tools.refreshing(id, run.access.is_some())
        && let Some(thread) = &chat.thread
    {
        client
            .call("thread/unsubscribe", json!({"threadId":thread}))
            .await?;
    }
    let result = if let Some(thread) = &chat.thread {
        let mut resume = params.clone();
        resume["threadId"] = json!(thread);
        resume["excludeTurns"] = json!(true);
        match client.call("thread/resume", resume).await {
            Err(reason) if chat.unconfirmed && missing(&reason) => {
                chat.thread = None;
                client.call("thread/start", params).await?
            }
            other => other?,
        }
    } else {
        client.call("thread/start", params).await?
    };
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
    if let Some(model) = settings["model"]
        .as_str()
        .or_else(|| result["model"].as_str())
    {
        run.event(ChatEvent::Model {
            model: model.to_owned(),
        });
    }
    let mut stream = client.listen(thread.clone()).await?;
    let mut params = settings;
    params["threadId"] = json!(thread);
    let method = if compact {
        params = json!({"threadId":thread});
        "thread/compact/start"
    } else if let Some((_, target)) = &run.review {
        params["target"] = target.clone();
        params["delivery"] = json!("inline");
        "review/start"
    } else {
        let wanted = text
            .split_whitespace()
            .next()
            .and_then(|s| s.strip_prefix('/'))
            .map(String::from);
        params["input"] = user_input(text, files);
        if let Some(name) = wanted
            && let Ok(data) = client.call("skills/list", json!({"cwds":[cwd]})).await
            && let Some(skill) = crate::commands::skills(&data).find(|s| s["name"] == name)
            && let Some(input) = params["input"].as_array_mut()
        {
            input.push(json!({"type":"skill","name":name,"path":skill["path"]}));
        }
        params["approvalPolicy"] = json!(approval);
        params["sandboxPolicy"] = json!({"type":policy});
        "turn/start"
    };
    let reservation = chat
        .thread
        .is_none()
        .then(|| state.chats.reserve(&chat.folder, &thread, id));
    let mut result = client.call(method, params).await?;
    // Compaction returns an empty object. The next notification supplies its turn id.
    if compact {
        run.event(ChatEvent::Notice {
            text: "Compacting the conversation…".into(),
        });
        result = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(msg) = stream.recv().await {
                if msg["params"]["threadId"] != thread {
                    continue;
                }
                if msg["method"] == "turn/started" {
                    return Ok(msg["params"].clone());
                }
                if msg["method"] == "error" {
                    return Err(failure(client.host, &msg["params"]["error"]));
                }
            }
            Err(server::LOST.to_owned())
        })
        .await
        .map_err(|_| "Codex did not start compaction")??;
    }
    if result["reviewThreadId"]
        .as_str()
        .is_some_and(|id| id != thread)
    {
        return Err("Codex started the review in a different thread".into());
    }
    let turn = result["turn"]["id"]
        .as_str()
        .ok_or("Codex returned no turn")?;
    run.session.codex_started(turn);
    // A refused start has no rollout. Leave the original mapping alone.
    if chat.thread.is_none() {
        chat.thread = Some(thread.clone());
        chat.unconfirmed = true;
        save(&state, id, &chat).await?;
    }
    drop(reservation);
    run.review_ready(Ok(()));
    let mut events = events::Events::default();
    let mut agents = agents::Agents::default();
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
            Some(word) = inbox.recv(), if !stopping => {
                if abort.is_cancelled() { continue }
                match word {
                    Word::StopTask {key, result} => {
                        let stopped = match agents.turn(&client,&key).await {
                            Some(child_turn) if key != thread => client.call("turn/interrupt",
                                json!({"threadId":key,"turnId":child_turn})).await.map(|_| ()),
                            _ => Err("No running turn for this subagent".into()),
                        };
                        let _ = result.send(stopped);
                    }
                    Word::Said(said) => {
                        if let Some(key) = &said.message.to {
                            let answer = agents.send(&run.session, &client,key,said.message.text).await;
                            let _ = said.answer.send(answer);
                        } else {run.queue(said)}
                    },
                    Word::Changed {message, change, result} => {
                        let _ = result.send(steer(run,&client,&thread,turn,&message,change).await);
                    }
                    Word::Answered {question,answer,result} => {
                        let _ = result.send(run.requests.answer(&client,&question,answer).await);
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
        if let Some(request) = message.get("id") {
            let other = p["threadId"].as_str().filter(|id| *id != thread);
            let expected = match other {
                Some(child) => agents.turn(&client, child).await,
                None => Some(turn.to_owned()),
            };
            if !stopping
                && !abort.is_cancelled()
                && expected.is_some_and(|expected| {
                    p["turnId"] == expected
                        || (message["method"] == requests::FORM && p["turnId"].is_null())
                })
                && let Some(mut question) = run.requests.ask(&message, id, &run.folder)
            {
                question.agent = other.and_then(|child| agents.asker(child));
                run.show_question(question);
            } else {
                client.reply(json!({"id":request,"error":{"code":-32602,"message":"Cannot answer this request"}})).await?;
            }
            continue;
        }
        let Some(method) = message["method"].as_str() else {
            continue;
        };
        if method == "thread/tokenUsage/updated"
            && let Some(counts) = events::Events::cumulative_usage(p)
            && let Some(owner) = p["threadId"].as_str()
            && (owner == thread || crate::state::lock(&run.session.children).contains(owner))
        {
            let child_id = (owner != thread).then_some(owner);
            state
                .brain
                .record_tokens(&state, id, protocol::UsageProvider::Codex, child_id, counts);
        }
        if method == "thread/started" || p["threadId"] != thread {
            match method {
                "serverRequest/resolved" => {
                    if let Some((id, outcome)) = run.requests.resolve(&p["requestId"]) {
                        run.close_question(id, outcome);
                    }
                }
                "item/started" | "item/completed" => {
                    if let Some(owner) = p["threadId"].as_str() {
                        agents.activity(&run.session, owner, method, &p["item"]);
                        agents.collaboration(&run.session, owner, &thread, &p["item"]);
                    }
                    run.requests.item(method, &p["item"]);
                }
                _ => agents.child(&run.session, &thread, method, p),
            }
            continue;
        }
        if p["turnId"].as_str().is_some_and(|id| id != turn) {
            continue;
        }
        if matches!(method, "item/started" | "item/completed") {
            agents.collaboration(&run.session, &thread, &thread, &p["item"]);
            if method == "item/completed" {
                for task in agents::spawned(&p["item"]) {
                    run.event(ChatEvent::Task { task });
                }
            }
        }
        match method {
            "serverRequest/resolved" => {
                if let Some((id, outcome)) = run.requests.resolve(&p["requestId"]) {
                    run.close_question(id, outcome);
                }
            }
            "turn/completed" if p["turn"]["id"] == turn => {
                return match p["turn"]["status"].as_str() {
                    Some("interrupted") => Ok(true),
                    Some("completed") if error.is_none() => {
                        if compact {
                            run.event(ChatEvent::Notice {
                                text: "Conversation compacted".into(),
                            })
                        }
                        if chat.unconfirmed {
                            chat.unconfirmed = false;
                            save(&state, id, &chat).await?;
                        }
                        Ok(false)
                    }
                    _ => Err(error.unwrap_or_else(|| failure(client.host, &p["turn"]["error"]))),
                };
            }
            "error" if p["willRetry"] == true => run.event(ChatEvent::Notice {
                text: failure(client.host, &p["error"]),
            }),
            "error" => error = Some(failure(client.host, &p["error"])),
            _ => {
                run.requests.item(method, &p["item"]);
                if let Some(event) = events.translate(method, p) {
                    run.event(event)
                }
            }
        }
    }
}

async fn save(
    state: &crate::state::Shared,
    id: uuid::Uuid,
    chat: &crate::sessions::Chat,
) -> Result<(), String> {
    let state = state.clone();
    let chat = chat.clone();
    tokio::task::spawn_blocking(move || state.chats.save(id, chat))
        .await
        .map_err(|_| "Cannot save this chat")?
        .map_err(|_| "Cannot save this chat".into())
}

pub async fn change(
    state: &crate::state::Shared,
    id: uuid::Uuid,
    title: Option<String>,
) -> Result<(), crate::routes::ApiFailure> {
    use crate::routes::{bad_request, not_open, resolve};
    let session = state.runner.session(id);
    let _guard = session.starting.lock().await;
    let chat = state.chats.get(id).ok_or_else(not_open)?;
    let cwd = resolve(state, &chat.folder).await?;
    if !state.trust.is_trusted(&cwd) {
        return Err(bad_request("Trust this folder first"));
    }
    if title.is_none() && session.is_active() {
        return Err(bad_request("Stop Codex before archiving this chat"));
    }
    let thread = chat
        .thread
        .ok_or_else(|| bad_request("This chat has not been saved yet"))?;
    let client = state
        .codex
        .connect(state)
        .await
        .map_err(|e| bad_request(&e))?;
    let (method, params) = match &title {
        Some(name) => ("thread/name/set", json!({"threadId":thread,"name":name})),
        None => ("thread/archive", json!({"threadId":thread})),
    };
    client
        .call(method, params)
        .await
        .map_err(|e| bad_request(&e))?;
    state.codex_index.changed(state, &chat.folder, id, title);
    Ok(())
}
