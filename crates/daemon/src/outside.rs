//! Questions of Claude Code sessions that run in an editor or a terminal. A hook there
//! (`hook.rs`) asks here as well and waits for the decision.
//!
//! Nothing here decides by itself. Whatever goes wrong, and whenever nobody answers, the hook
//! gets an empty response, and Claude Code then does what it does without the hook.

use std::{
    collections::{HashSet, VecDeque},
    convert::Infallible,
    path::PathBuf,
    sync::Mutex,
    time::Duration,
};

use axum::{
    body::{Body, Bytes},
    extract::{Query, State},
    http::{HeaderName, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use protocol::{
    Answer, Asker, ChatEvent, DashboardEvent, Elsewhere, Question, QuestionOutcome, Window,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use tokio::{
    sync::oneshot,
    time::{Instant, MissedTickBehavior, interval, sleep_until},
};
use uuid::Uuid;

use crate::{
    folders,
    live::{self, LiveSession},
    questions::{self, Asked, Call, Reply},
    routes::{ApiFailure, bad_request, blocking},
    state::{AppState, Shared, lock},
    transcript::{self, CallTrace},
};

/// Tells the hook for how many seconds it may have to wait.
pub const WAIT_HEADER: HeaderName = HeaderName::from_static("cockpit-wait-secs");
/// Larger calls are left to Claude Code alone.
pub const MAX_EVENT: usize = 16 << 20;
const MAX_OPEN: usize = 32;
/// How many closed questions are remembered, to explain why an answer comes too late.
const MAX_CLOSED: usize = 100;

/// While Claude Code asks as well, waiting is in nobody's way.
pub const LONGEST_WAIT: Duration = Duration::from_secs(12 * 60 * 60);
/// Where it would otherwise refuse the call without asking.
const ONLY_HERE_WAIT: Duration = Duration::from_secs(10 * 60);
/// Where it asks only once the hook is done.
const IN_THE_WAY_WAIT: Duration = Duration::from_secs(20);
/// How often to look whether the question has been answered there. There is no timer without
/// an open question.
const LOOK_EVERY: Duration = Duration::from_millis(500);
/// How long Claude Code may take to go on after an answer from here.
const TAKES_EFFECT: Duration = Duration::from_secs(3);

/// What Claude Code gives to the hook.
#[derive(Deserialize)]
struct Event {
    hook_event_name: String,
    session_id: String,
    tool_name: String,
    /// Exactly as it came, as answers to Claude's questions are added to it.
    tool_input: Box<RawValue>,
    #[serde(default)]
    permission_mode: Option<String>,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    agent_type: Option<String>,
}

impl Event {
    /// These are questions by themselves, not calls that need a permission. A yes to them is
    /// ignored without the input. For all others it is the other way round: Claude Code checks
    /// an input from a hook anew, and then asks all the same about what it finds dangerous.
    fn is_claudes_own(&self) -> bool {
        matches!(self.tool_name.as_str(), "AskUserQuestion" | "ExitPlanMode")
    }
}

#[derive(Deserialize)]
pub struct Origin {
    /// `CLAUDE_CODE_ENTRYPOINT` of the hook.
    entrypoint: String,
}

struct Open {
    session_id: Uuid,
    /// Whether a yes has to repeat the input.
    repeats_input: bool,
    asked: Asked,
    decision: oneshot::Sender<Reply>,
}

#[derive(Default)]
struct Book {
    open: Vec<Open>,
    closed: VecDeque<(String, QuestionOutcome)>,
}

impl Book {
    fn close(&mut self, id: &str, outcome: QuestionOutcome) -> Option<Open> {
        let at = self.position(id)?;
        self.closed.push_back((id.to_owned(), outcome));
        if self.closed.len() > MAX_CLOSED {
            self.closed.pop_front();
        }
        Some(self.open.remove(at))
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.open.iter().position(|o| o.asked.question.id == id)
    }
}

#[derive(Default)]
pub struct OutsideQuestions(Mutex<Book>);

impl OutsideQuestions {
    /// The open questions of a session, the oldest first.
    pub fn of(&self, session: Uuid) -> Vec<Question> {
        let book = lock(&self.0);
        let open = book.open.iter().filter(|o| o.session_id == session);
        open.map(|o| o.asked.question.clone()).collect()
    }

    fn collect(&self, pick: impl Fn(&Question) -> &String) -> HashSet<String> {
        let book = lock(&self.0);
        let picked = book.open.iter().map(|o| pick(&o.asked.question).clone());
        picked.collect()
    }

    pub fn folders(&self) -> HashSet<String> {
        self.collect(|question| &question.folder)
    }

    pub fn sessions(&self) -> HashSet<String> {
        self.collect(|question| &question.session_id)
    }
}

/// How long the hook may wait, and what else asks meanwhile. `None` leaves the question to
/// Claude Code.
fn terms(entrypoint: &str, event: &Event, has_viewer: bool) -> Option<Elsewhere> {
    let mode = event.permission_mode.as_deref().unwrap_or_default();
    // Runs without anybody in front of them, cockpit's own included, have other names.
    let place = match entrypoint {
        "claude-vscode" => Window::Editor,
        "cli" => Window::Terminal,
        _ => return None,
    };
    // Who chose this mode wants no questions.
    if event.hook_event_name != "PermissionRequest" || mode == "dontAsk" {
        return None;
    }
    let (asks_too, limit) = match place {
        // A subagent works in the background; its dialog waits for the hook.
        Window::Terminal if event.agent_id.is_some() => (false, IN_THE_WAY_WAIT),
        Window::Editor if mode == "bypassPermissions" && !event.is_claudes_own() => {
            (false, ONLY_HERE_WAIT)
        }
        _ => (true, LONGEST_WAIT),
    };
    // Nothing is held up for a page that is not there.
    (asks_too || has_viewer).then_some(Elsewhere {
        place,
        asks_too,
        limit_secs: limit.as_secs(),
    })
}

/// `POST /api/hooks/permission?entrypoint=`, with the input of the hook as it is. Answers at
/// once, so that the hook knows that somebody is there: 204 if it need not wait, else 200
/// with a body that is the output of the hook, or empty.
pub async fn ask(
    State(state): State<Shared>,
    origin: Query<Origin>,
    body: Bytes,
) -> Result<Response, ApiFailure> {
    // The reason could quote the input.
    let event: Event = transcript::parse(&body)
        .map_err(|_| bad_request("that is not the input of a permission hook"))?;
    let session = crate::routes::session_id(&event.session_id)?;
    let has_viewer = state.events.receiver_count() > 0;
    let terms = terms(&origin.entrypoint, &event, has_viewer).filter(|_| {
        !state.runner.session(session).is_active()
            && lock(&state.outside.0).open.len() < MAX_OPEN
            && !state.shutdown.is_cancelled()
    });
    let Some(terms) = terms else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    // Dropped when the hook goes away, and with it the question.
    let decided = async move {
        let output = hold(state, session, event, terms).await.unwrap_or_default();
        Ok::<_, Infallible>(output)
    };
    let wait = [(WAIT_HEADER, terms.limit_secs.to_string())];
    Ok((wait, Body::from_stream(stream::once(decided))).into_response())
}

/// Shows the question until it is decided here or settled otherwise.
async fn hold(state: Shared, session: Uuid, event: Event, terms: Elsewhere) -> Option<String> {
    let limit = Instant::now() + Duration::from_secs(terms.limit_secs);
    let repeats_input = event.is_claudes_own();
    let (asked, title, mut watch) = blocking({
        let state = Shared::clone(&state);
        move || prepare(&state, session, event, terms)
    })
    .await
    .ok()??;
    let question = asked.question.clone();
    let (decision, mut decided) = oneshot::channel();
    lock(&state.outside.0).open.push(Open {
        session_id: session,
        repeats_input,
        asked,
        decision,
    });
    // From here on it is closed on every way out.
    let shown = Shown {
        state: Shared::clone(&state),
        session,
        id: question.id.clone(),
        folder: question.folder.clone(),
    };
    tracing::info!(%session, place = ?terms.place, "question asked elsewhere");
    let summary = questions::summary(&question);
    let by_subagent = question.agent.is_some();
    let question_id = question.id.clone();
    let folder = question.folder.clone();
    let shared_session = state.runner.session(session);
    shared_session.tell(ChatEvent::Question { question });
    crate::push::question(&state, &folder, session, &question_id, title.clone());
    state.notify(DashboardEvent::QuestionAsked {
        folder,
        session_id: session.to_string(),
        question_id,
        title,
        summary,
        by_subagent,
    });
    // For the marks in the folder and chat lists.
    state.notify(DashboardEvent::FoldersChanged);

    let mut look = interval(LOOK_EVERY);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            reply = &mut decided => return output(reply.ok()?),
            () = state.shutdown.cancelled() => break,
            () = sleep_until(limit) => break,
            _ = look.tick() => {
                let state = Shared::clone(&state);
                let (next, is_over) = blocking(move || {
                    let is_over = watch.is_over(&state);
                    (watch, is_over)
                })
                .await
                .ok()?;
                watch = next;
                if is_over {
                    break;
                }
            }
        }
    }
    // An answer that came in this very moment counts.
    drop(shown);
    decided.await.ok().and_then(output)
}

/// What the hook prints.
fn output(decision: Reply) -> Option<String> {
    #[derive(Serialize)]
    struct Output {
        #[serde(rename = "hookSpecificOutput")]
        specific: Specific,
    }
    #[derive(Serialize)]
    struct Specific {
        #[serde(rename = "hookEventName")]
        event: &'static str,
        decision: Reply,
    }
    serde_json::to_string(&Output {
        specific: Specific {
            event: "PermissionRequest",
            decision,
        },
    })
    .ok()
}

/// The question, the title of its chat and how to notice its end. `None` if no folder in
/// cockpit has this session, so that nobody could find the question. Blocking.
fn prepare(
    state: &AppState,
    session: Uuid,
    event: Event,
    terms: Elsewhere,
) -> Option<(Asked, Option<String>, Watch)> {
    let transcript = folders::find_transcript(&state.config.projects_dir(), session)?;
    let folder = folders::owner_of(state, &transcript)?;
    let input: Value = transcript::parse(event.tool_input.get().as_bytes()).ok()?;
    let description = input.get("description").and_then(Value::as_str);
    let description = description.map(str::to_owned);
    let own_transcript = match &event.agent_id {
        None => Some(transcript.clone()),
        Some(agent) => agent_transcript(transcript.with_extension(""), agent),
    };
    let watch = Watch {
        session: session.to_string(),
        asks_too: terms.asks_too,
        was_alive: false,
        was_waiting: false,
        quiet: 0,
        trace: own_transcript.map(|path| CallTrace::new(path, event.tool_name.clone(), input)),
    };
    let asked = Asked::new(Call {
        session_id: session,
        folder,
        tool_use_id: None,
        agent: event.agent_id.map(|_| Asker {
            key: None,
            title: String::new(),
            agent_type: event.agent_type,
        }),
        elsewhere: Some(terms),
        name: event.tool_name,
        input: event.tool_input,
        description,
        reason: None,
    })?;
    let summary = state.transcripts.summary(&transcript).ok();
    Some((asked, summary.and_then(|summary| summary.title), watch))
}

fn agent_transcript(session_dir: PathBuf, agent: &str) -> Option<PathBuf> {
    let is_plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let file = format!("agent-{agent}.jsonl");
    (agent.bytes().all(is_plain)).then(|| session_dir.join("subagents").join(file))
}

/// Notices that a question was settled where the session runs. A no there ends the hook, but
/// after a yes Claude Code lets it wait on.
struct Watch {
    session: String,
    asks_too: bool,
    was_alive: bool,
    was_waiting: bool,
    /// How many looks in a row found the session no longer waiting.
    quiet: u8,
    trace: Option<CallTrace>,
}

impl Watch {
    /// Blocking.
    fn is_over(&mut self, state: &AppState) -> bool {
        let live = live::list(&state.config.live_sessions_dir(), &[]);
        let same = live.iter().filter(|live| live.session_id == self.session);
        let waits = same.map(LiveSession::is_waiting).reduce(|a, b| a || b);
        self.has_moved_on(waits) || self.trace.as_mut().is_some_and(CallTrace::has_result)
    }

    /// `waits` says whether the session shows a question to the user; `None` if it is gone.
    fn has_moved_on(&mut self, waits: Option<bool>) -> bool {
        let Some(waits) = waits else {
            return self.was_alive;
        };
        self.was_alive = true;
        // Without a question there, that state is about another one.
        if !self.asks_too {
            return false;
        }
        self.was_waiting |= waits;
        self.quiet = if waits { 0 } else { self.quiet + 1 };
        // Between two questions the state changes for a moment.
        self.was_waiting && self.quiet >= 2
    }
}

/// Closes the question when it goes away, unless it has been answered.
struct Shown {
    state: Shared,
    session: Uuid,
    id: String,
    folder: String,
}

impl Drop for Shown {
    fn drop(&mut self) {
        let outcome = QuestionOutcome::Withdrawn;
        let mut book = lock(&self.state.outside.0);
        if book.close(&self.id, outcome).is_some() {
            announce_closed(&self.state, self.session, &self.folder, &self.id, outcome);
        }
    }
}

/// To be called before the book is let go: a daemon that stops waits for the clients of a chat
/// only as long as it has a question open.
fn announce_closed(
    state: &Shared,
    session: Uuid,
    folder: &str,
    id: &str,
    outcome: QuestionOutcome,
) {
    tracing::info!(%session, ?outcome, "question from elsewhere closed");
    let shared = state.runner.session(session);
    shared.tell(ChatEvent::QuestionClosed {
        id: id.to_owned(),
        outcome,
    });
    state.notify(DashboardEvent::QuestionClosed {
        folder: folder.to_owned(),
        session_id: session.to_string(),
        question_id: id.to_owned(),
        outcome,
    });
    state.notify(DashboardEvent::FoldersChanged);
}

/// Decides a question, or says why the answer does not count. `None` if it is not one of
/// these, or not of this session.
pub fn answer(
    state: &Shared,
    session: Uuid,
    id: &str,
    answer: &Answer,
) -> Option<Result<(), String>> {
    let question = {
        let mut book = lock(&state.outside.0);
        let at = book.position(id);
        let Some(at) = at.filter(|at| book.open[*at].session_id == session) else {
            let (_, outcome) = book.closed.iter().find(|(closed, _)| closed == id)?;
            return Some(Err(questions::too_late(outcome).into()));
        };
        match book.open[at].asked.settle(answer.clone()) {
            Err(reason) => return Some(Err(reason)),
            Ok((mut reply, outcome)) => {
                let open = book.close(id, outcome)?;
                if let Reply::Allow { updated_input, .. } = &mut reply
                    && !open.repeats_input
                {
                    *updated_input = None;
                }
                // Whoever waits for it only stops after having closed the question.
                let _ = open.decision.send(reply);
                let question = open.asked.question;
                announce_closed(state, session, &question.folder, id, outcome);
                question
            }
        }
    };
    if question.elsewhere.is_some_and(|there| there.asks_too) {
        tokio::spawn(check_effect(Shared::clone(state), session));
    }
    Some(Ok(()))
}

/// Claude Code has the last word: some rules make it ask whatever a hook says. The user must
/// not believe then that the question is settled.
async fn check_effect(state: Shared, session: Uuid) {
    tokio::time::sleep(TAKES_EFFECT).await;
    let still_waits = {
        let state = Shared::clone(&state);
        blocking(move || {
            let live = live::list(&state.config.live_sessions_dir(), &[]);
            let id = session.to_string();
            live.iter().any(|s| s.session_id == id && s.is_waiting())
        })
    };
    // Unless it waits for the next question, which is shown here.
    if still_waits.await.unwrap_or(false) && state.outside.of(session).is_empty() {
        tracing::warn!(%session, "still waits after an answer from here");
        let text = "Claude Code still waits for an answer where this chat is open. \
                    It can only be given there."
            .to_owned();
        state
            .runner
            .session(session)
            .tell(ChatEvent::Notice { text });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(tool: &str, mode: &str, agent: Option<&str>) -> Event {
        let event = json!({"hook_event_name":"PermissionRequest","session_id":"s","tool_name":tool,
            "tool_input":{},"permission_mode":mode,"agent_id":agent});
        serde_json::from_str(&event.to_string()).unwrap()
    }

    #[test]
    fn nothing_is_held_up_for_nobody() {
        let of = |entrypoint: &str, event: Event| {
            let short = |terms: Elsewhere| (terms.asks_too, terms.limit_secs);
            [false, true].map(|viewer| terms(entrypoint, &event, viewer).map(short))
        };
        let long = Some((true, 43200));
        assert_eq!(of("cli", event("Bash", "default", None)), [long, long]);
        assert_eq!(
            of("cli", event("Bash", "bypassPermissions", None)),
            [long, long]
        );
        assert_eq!(
            of("cli", event("Bash", "default", Some("a"))),
            [None, Some((false, 20))]
        );
        let editor = |event| of("claude-vscode", event);
        assert_eq!(editor(event("Bash", "default", Some("a"))), [long, long]);
        assert_eq!(
            editor(event("Bash", "bypassPermissions", None)),
            [None, Some((false, 600))]
        );
        let own = event("AskUserQuestion", "bypassPermissions", None);
        assert_eq!(editor(own), [long, long]);

        assert_eq!(of("cli", event("Bash", "dontAsk", None)), [None, None]);
        for unattended in ["sdk-cli", "sdk-ts", ""] {
            let event = event("Bash", "default", None);
            assert_eq!(of(unattended, event), [None, None]);
        }
        let mut other = event("Bash", "default", None);
        other.hook_event_name = "PreToolUse".into();
        assert_eq!(of("cli", other), [None, None]);
    }

    fn watch(asks_too: bool) -> Watch {
        Watch {
            session: String::new(),
            asks_too,
            was_alive: false,
            was_waiting: false,
            quiet: 0,
            trace: None,
        }
    }

    #[test]
    fn a_session_moves_on_once_it_waited_and_no_longer_does() {
        let run = |asks_too, states: &[Option<bool>]| {
            let mut watch = watch(asks_too);
            let over = states.iter().map(|state| watch.has_moved_on(*state));
            over.collect::<Vec<_>>()
        };
        let (yes, no) = (Some(true), Some(false));
        // The state can lag behind the hook, and flicker between two questions.
        assert_eq!(
            run(true, &[no, no, no, yes, no, yes, no, no]),
            [false, false, false, false, false, false, false, true]
        );
        assert_eq!(
            run(false, &[yes, no, no, None]),
            [false, false, false, true]
        );
        assert_eq!(run(true, &[None, None]), [false, false]);
    }

    #[test]
    fn agent_ids_stay_in_their_directory() {
        let of = |id| agent_transcript("/p/s".into(), id);
        assert_eq!(of("a1"), Some("/p/s/subagents/agent-a1.jsonl".into()));
        assert_eq!(of("../../x"), None);
    }
}
