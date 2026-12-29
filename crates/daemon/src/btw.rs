//! Side questions about a chat, answered by a fork of it that is never saved. The chat
//! itself, which may be at work meanwhile, does not notice.

use std::{collections::HashMap, io, path::Path, pin::pin, sync::Mutex, time::Duration};

use axum::{
    Json,
    extract::{self, State, rejection::JsonRejection},
    http::StatusCode,
};
use protocol::{RunOptions, SideAnswer, SideExchange, SideQuestion};
use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{Notify, oneshot},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    config::Config,
    live, options,
    routes::{ApiFailure, Reply, bad_request, blocking, session_id},
    runner::{self, signal},
    state::{AppState, Shared, lock},
    stream::Turn,
    transcript,
};

const MAX_QUESTION: usize = 20 << 10;
/// Of all earlier questions and answers together.
const MAX_EARLIER: usize = 64 << 10;
const MAX_OPEN: usize = 3;
pub(crate) const TIME_LIMIT: Duration = Duration::from_secs(120);
/// How long the CLI may take to wind down once its answer is there or not wanted any more.
const GRACE: Duration = Duration::from_secs(2);
/// Closing a question and asking the next must not fail because of the first one's end.
const PATIENCE: Duration = Duration::from_secs(3);
/// How far back to look for the model of a chat.
const RECENT_ITEMS: usize = 100;
const LARGE_WINDOW: u64 = 1_000_000;

const FRAME: &str = "This is a side question from the user about the conversation so far. Answer it \
     briefly and directly from what you know. You have no tools here, and neither the question \
     nor your answer becomes part of the conversation: do not continue the task, and do not \
     announce or promise any action. If you cannot tell from the conversation, say so.";
const FRAME_BUSY: &str = " You are a copy of the assistant that is at work in this conversation right \
     now. If its last tool call has no result or looks interrupted, that is only because the \
     copy was made meanwhile: the call is still running, so describe it as such.";
const FRAME_EARLIER: &str = "Side questions that the user asked before, with your answers, oldest first. They are \
     not in the conversation either. The new question may refer to them:";

/// The process group of each open question, by session, once it has one.
#[derive(Default)]
pub struct SideQuestions {
    open: Mutex<HashMap<Uuid, Option<i32>>>,
    closed: Notify,
}

impl SideQuestions {
    pub fn process_groups(&self) -> Vec<i32> {
        lock(&self.open).values().copied().flatten().collect()
    }

    fn try_claim(&self, id: Uuid) -> Result<(), &'static str> {
        let mut open = lock(&self.open);
        if open.contains_key(&id) {
            return Err("Another side question about this chat is still being answered");
        }
        if open.len() >= MAX_OPEN {
            return Err("Three side questions are being answered already; wait for one of them");
        }
        open.insert(id, None);
        Ok(())
    }
}

/// One of the places for open questions, held until its process is gone.
struct Claim {
    state: Shared,
    id: Uuid,
}

impl Claim {
    async fn get(state: &Shared, id: Uuid) -> Result<Self, ApiFailure> {
        let questions = &state.side_questions;
        let claimed = timeout(PATIENCE, async {
            loop {
                let mut closed = pin!(questions.closed.notified());
                closed.as_mut().enable();
                if questions.try_claim(id).is_ok() {
                    return;
                }
                closed.await;
            }
        });
        if claimed.await.is_err() {
            questions
                .try_claim(id)
                .map_err(|reason| ApiFailure(StatusCode::TOO_MANY_REQUESTS, reason.into()))?;
        }
        Ok(Self {
            state: Shared::clone(state),
            id,
        })
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let questions = &self.state.side_questions;
        lock(&questions.open).remove(&self.id);
        questions.closed.notify_waiters();
    }
}

/// `POST /api/sessions/{id}/btw`
pub async fn ask(
    State(state): State<Shared>,
    extract::Path(id): extract::Path<String>,
    body: Result<Json<SideQuestion>, JsonRejection>,
) -> Reply<SideAnswer> {
    let id = session_id(&id)?;
    // The reason in the rejection can quote the question.
    let Json(SideQuestion {
        folder,
        question,
        earlier,
    }) = body.map_err(|e| ApiFailure(e.status(), "that is not a side question".into()))?;
    let question = question.trim();
    if question.is_empty() {
        return Err(bad_request("The question is empty"));
    }
    if question.len() > MAX_QUESTION {
        return Err(bad_request("The question is larger than 20 KB"));
    }
    let claim = Claim::get(&state, id).await?;
    state.work().await?;
    if let Some(chat) = state
        .chats
        .get(id)
        .filter(|c| c.agent == protocol::Agent::Codex)
    {
        if chat.folder != folder {
            return Err(bad_request("This chat belongs to another folder"));
        }
        let parent = chat
            .thread
            .ok_or_else(|| bad_request("Send a prompt before asking about this chat"))?;
        let cwd = crate::routes::resolve(&state, &folder).await?;
        if !state.trust.is_trusted(&cwd) {
            return Err(bad_request("Trust this folder first"));
        }
        let busy = state.runner.session(id).is_active();
        let prompt = prompt(question, &earlier, busy);
        let wanted = state.shutdown.child_token();
        let _wanted = wanted.clone().drop_guard();
        let answer = state.tasks.spawn(async move {
            let answer = crate::codex::side::ask(&claim.state, parent, cwd, prompt, wanted).await;
            drop(claim);
            answer
        });
        let text = answer
            .await
            .map_err(|_| failed("The daemon is shutting down".into()))?
            .map_err(failed)?;
        return Ok(Json(SideAnswer { text }));
    }
    let (mut command, busy) = blocking({
        let state = Shared::clone(&state);
        move || prepare(&state, &folder, id)
    })
    .await?
    .map_err(|reason| bad_request(&reason))?;
    let prompt = prompt(question, &earlier, busy);

    let role = state.work().await?;
    let child = command.spawn().map_err(|e| {
        failed(format!(
            "Cannot start {}: {e}",
            state.config.claude_bin.display()
        ))
    })?;
    drop(role);
    let group = child.id().map(|pid| pid as i32);
    lock(&state.side_questions.open).insert(id, group);
    tracing::info!(session = %id, "side question");

    // Dropped with this request, so also when the client goes away.
    let wanted = state.shutdown.child_token();
    let _wanted = wanted.clone().drop_guard();
    let (sender, answer) = oneshot::channel();
    state
        .tasks
        .spawn(attend(claim, child, group, prompt, wanted, sender));
    match answer.await {
        Ok(answer) => answer.map(|text| Json(SideAnswer { text })).map_err(failed),
        Err(_) => Err(ApiFailure(
            StatusCode::SERVICE_UNAVAILABLE,
            "The daemon is shutting down".into(),
        )),
    }
}

fn prompt(question: &str, earlier: &[SideExchange], busy: bool) -> String {
    let busy = if busy { FRAME_BUSY } else { "" };
    let mut prompt = format!("{FRAME}{busy}\n\n");
    let earlier = latest(earlier);
    if !earlier.is_empty() {
        prompt += FRAME_EARLIER;
        prompt += "\n<earlier_side_questions>\n";
        for SideExchange { question, answer } in earlier {
            prompt += &format!(
                "<question>\n{question}\n</question>\n<your_answer>\n{answer}\n</your_answer>\n"
            );
        }
        prompt += "</earlier_side_questions>\n\n";
    }
    prompt + "The question:\n" + question
}

/// The end of a thread that is not too large. The oldest go first.
fn latest(thread: &[SideExchange]) -> &[SideExchange] {
    let mut room = MAX_EARLIER;
    let fits = thread.iter().rev().take_while(|one| {
        let left = room.checked_sub(one.question.len() + one.answer.len());
        room = left.unwrap_or(0);
        left.is_some()
    });
    &thread[thread.len() - fits.count()..]
}

fn failed(message: String) -> ApiFailure {
    ApiFailure(StatusCode::INTERNAL_SERVER_ERROR, message)
}

/// The command to run, and whether Claude is at work in the chat. Blocking.
fn prepare(state: &AppState, folder: &str, id: Uuid) -> Result<(Command, bool), String> {
    let (cwd, transcript) = runner::locate(state, folder, id)?;
    let transcript = transcript
        .filter(|path| transcript::has_messages(path).unwrap_or(false))
        .ok_or("This chat has no messages yet that a side question could be about")?;
    let busy = state.runner.active_in(folder).iter().any(|s| s.id == id)
        || live::list(&state.config.live_sessions_dir(), &[])
            .iter()
            .any(|s| s.session_id == id.to_string() && s.is_busy());
    let model = last_model(state, &transcript);
    Ok((command(&state.config, id, &cwd, model), busy))
}

/// The model of the chat's latest answer, in the variant with the large context window if
/// that is what the chat has.
fn last_model(state: &AppState, path: &Path) -> Option<String> {
    let end = path.metadata().ok()?.len();
    let page = transcript::page(path, end, None, RECENT_ITEMS, None).ok()?;
    let mut model = page.model?;
    if state.windows.get(&model) >= Some(LARGE_WINDOW) && !model.contains('[') {
        model += "[1m]";
    }
    let options = RunOptions {
        model: Some(model),
        ..RunOptions::default()
    };
    options::check(&options).ok()?;
    options.model
}

fn command(config: &Config, id: Uuid, cwd: &Path, model: Option<String>) -> Command {
    let mut command = runner::claude(config, cwd);
    command
        .arg("--resume")
        .arg(id.to_string())
        .args(["--fork-session", "--no-session-persistence"])
        .args(["--tools", "", "--strict-mcp-config"])
        // The user's hooks may ring, log or act for what is only a question.
        .args(["--settings", r#"{"disableAllHooks":true}"#])
        .args(["--effort", "low"])
        .args(["--output-format", "stream-json", "--verbose"]);
    if let Some(model) = model {
        command.args(["--model", &model]);
    }
    command
}

/// Sends the answer and then makes sure that nothing of the process is left.
async fn attend(
    _claim: Claim,
    mut child: Child,
    group: Option<i32>,
    prompt: String,
    wanted: CancellationToken,
    answer: oneshot::Sender<Result<String, String>>,
) {
    let result = tokio::select! {
        () = wanted.cancelled() => None,
        () = sleep(TIME_LIMIT) => Some(Err("Claude did not answer within two minutes".into())),
        result = converse(&mut child, prompt) => Some(result),
    };
    if let Some(result) = result {
        let _ = answer.send(result);
    }
    signal(group, libc::SIGINT);
    let _ = timeout(GRACE, child.wait()).await;
    signal(group, libc::SIGKILL);
    let _ = child.wait().await;
}

async fn converse(child: &mut Child, prompt: String) -> Result<String, String> {
    let lost = |e: io::Error| format!("Lost contact with claude: {e}");
    // Stays open until the process is gone: the CLI takes longer to end without it.
    let stdout = child.stdout.as_mut();
    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), stdout, child.stderr.take())
    else {
        return Err("Lost contact with claude".into());
    };
    // Apart from reading, so that neither side can block the other.
    tokio::spawn(async move {
        let _ = stdin.write_all(prompt.as_bytes()).await;
    });
    let stderr = tokio::spawn(runner::read_tail(stderr));
    let mut stdout = BufReader::new(stdout);
    let mut line = Vec::new();
    while stdout.read_until(b'\n', &mut line).await.map_err(lost)? > 0 {
        if let Some(outcome) = outcome(&line) {
            return outcome;
        }
        line.clear();
    }
    let status = child.wait().await.map_err(lost)?;
    let tail = timeout(Duration::from_secs(1), stderr).await;
    let tail = tail.ok().and_then(Result::ok).unwrap_or_default();
    Err(match tail.trim() {
        "" => format!("claude stopped ({status}) without an answer"),
        tail => format!("claude stopped ({status}): {tail}"),
    })
}

/// What a line of output says about how it ended, if it is the one that does.
fn outcome(line: &[u8]) -> Option<Result<String, String>> {
    #[derive(Deserialize)]
    struct Line {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default)]
        result: String,
        #[serde(default)]
        errors: Vec<String>,
    }
    let turn: Turn = transcript::parse(line).ok()?;
    let line: Line = transcript::parse(line).ok()?;
    if line.kind != "result" || turn.is_only_a_note() {
        return None;
    }
    Some(match (line.is_error, line.result) {
        (false, text) if !text.trim().is_empty() => Ok(text),
        (true, text) if line.errors.is_empty() && !text.is_empty() => Err(text),
        (true, _) if !line.errors.is_empty() => Err(line.errors.join("\n")),
        _ => Err("Claude gave no answer".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn earlier_questions() {
        let one = |question: &str, size: usize| SideExchange {
            question: question.into(),
            answer: "x".repeat(size - question.len()),
        };
        assert!(latest(&[]).is_empty());
        let thread = [one("a", 1 << 10), one("b", 1 << 10), one("c", 63 << 10)];
        assert_eq!(latest(&thread), &thread[1..]);
        assert_eq!(latest(&thread[..2]), &thread[..2]);
        // Never a gap: what is older than one that does not fit goes too.
        let thread = [one("a", 9), one("b", MAX_EARLIER), one("c", 9)];
        assert_eq!(latest(&thread), &thread[2..]);
        assert!(latest(&[one("a", MAX_EARLIER + 1)]).is_empty());

        let plain = prompt("Why?", &[], false);
        assert_eq!(plain, format!("{FRAME}\n\nThe question:\nWhy?"));
        let asked = prompt("And then?", &[one("Why?", 5), one("How?", 6)], true);
        assert!(asked.starts_with(&format!("{FRAME}{FRAME_BUSY}\n\n{FRAME_EARLIER}")));
        assert!(asked.ends_with(
            "<earlier_side_questions>\n\
             <question>\nWhy?\n</question>\n<your_answer>\nx\n</your_answer>\n\
             <question>\nHow?\n</question>\n<your_answer>\nxx\n</your_answer>\n\
             </earlier_side_questions>\n\nThe question:\nAnd then?"
        ));
    }

    #[test]
    fn outcomes() {
        let read = |line: serde_json::Value| outcome(line.to_string().as_bytes());
        assert_eq!(read(json!({"type":"assistant","message":{}})), None);
        assert_eq!(outcome(b"not json"), None);
        // About a subagent that was cut off; the answer follows.
        let note = json!({"type":"result","is_error":false,"result":"","num_turns":0,
            "origin":{"kind":"task-notification"}});
        assert_eq!(read(note), None);
        for (line, expected) in [
            (json!({"is_error":false,"result":"yes"}), Ok("yes")),
            (json!({"is_error":true,"result":"limit"}), Err("limit")),
            (json!({"is_error":true,"errors":["a","b"]}), Err("a\nb")),
            (json!({"result":" "}), Err("Claude gave no answer")),
            (json!({"is_error":true}), Err("Claude gave no answer")),
        ] {
            let mut line = line;
            line["type"] = json!("result");
            let expected = expected.map(str::to_owned).map_err(str::to_owned);
            assert_eq!(read(line), Some(expected));
        }
    }
}
