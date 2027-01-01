//! Runs `claude -p` on demand and fans its output out to the attached sockets.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    path::{Path, PathBuf},
    pin::Pin,
    process::{ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use crate::brain::{board, clusters::Duty, mcp};
use axum::extract::ws::Utf8Bytes;
use protocol::{
    Answer, ChatEvent, ChatFrame, ContextUsage, DashboardEvent, LiveMessage, MAX_PROMPT_BYTES,
    QuestionOutcome, RunEnd, RunOptions, RunState,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{broadcast, mpsc, oneshot, watch},
    time::{Instant, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    activity::Turns,
    config::{Config, scrubbed_env},
    flags, folders, live,
    messages::{self, Address, TakenBack},
    options, prompts, push,
    questions::{self, NOT_OPEN, Questions, Refuse, Request},
    secrets,
    state::{AppState, Shared, lock, now_ms},
    stream::{Output, Translator},
    transcript::{self, IMAGE_TITLE, OpenTask, title_from_prompt},
    uploads,
};

const CHECKOUT_IN_USE: &str =
    "A Brain card is using this checkout. Wait for its checks or stop it first.";
/// How many messages may wait for Claude to read them.
const MAX_UNREAD: usize = 20;
/// How long after the end of a task Claude may take to begin the turn about it.
const SETTLE: Duration = Duration::from_secs(1);
/// How long the CLI may be silent between turns before it gets no more input, and so ends by
/// itself. In case it never reports the end of a task, or a command has none.
const SILENCE: Duration = Duration::from_secs(15 * 60);
/// How long an aborted CLI may take to wind down.
const ABORT_GRACE: Duration = Duration::from_secs(5);
/// How long to read on after the CLI has exited, in case a child of it holds the pipe.
const DRAIN: Duration = Duration::from_secs(2);
/// Text deltas are batched to at most one frame per interval.
const TEXT_INTERVAL: Duration = Duration::from_millis(40);
const TEXT_BATCH: usize = 4 << 10;
const STDERR_TAIL: usize = 4 << 10;
const REPLAY_BYTES: usize = 8 << 20;
const LIVE_QUEUE: usize = 2048;

/// A serialized [`ChatFrame`]; clones share the bytes.
pub type Frame = Utf8Bytes;

pub fn encode(run_id: u64, seq: u64, event: ChatEvent) -> Frame {
    serde_json::to_string(&ChatFrame { run_id, seq, event })
        .expect("chat frames have string keys only")
        .into()
}

mod agents;

pub struct Runner {
    registry: Arc<agents::Registry>,
    sessions: Mutex<HashMap<Uuid, Arc<Session>>>,
    /// Starts at the clock, so ids also increase across restarts.
    last_run_id: AtomicU64,
}

pub struct Session {
    registry: Arc<agents::Registry>,
    pub id: Uuid,
    /// Held while a prompt is being checked, so two cannot start together.
    pub(crate) starting: tokio::sync::Mutex<()>,
    /// What the run has started and not ended; `None` without a run.
    pub open_tasks: watch::Sender<Option<Vec<OpenTask>>>,
    /// Marked as changed whenever the CLI has written files of this session.
    pub files: watch::Sender<()>,
    state: Mutex<SessionState>,
    /// Child threads directly attached to our current Codex turn.
    pub(crate) children: Mutex<HashSet<String>>,
    codex_turn: Mutex<(u64, Option<String>)>,
}

#[derive(Default)]
struct SessionState {
    active: Option<ActiveRun>,
    live: Option<broadcast::Sender<Frame>>,
}

struct ActiveRun {
    run_id: u64,
    planning: Option<crate::brain::planning::ReplySlot>,
    card: Option<board::Answer>,
    delegated: Option<mcp::Reply>,
    folder: String,
    title: Option<String>,
    started_ms: u64,
    /// Transcript as it was before this run.
    transcript: Option<PathBuf>,
    transcript_len: u64,
    process_group: Option<i32>,
    abort: CancellationToken,
    inbox: mpsc::Sender<Word>,
    /// Questions still waiting for an answer.
    questions: Vec<protocol::Question>,
    /// An error has said that the usage limit is used up.
    limited: bool,
    last_seq: u64,
    replay: Replay,
}

/// From the user, for the task of a run. As it alone writes to the CLI, it decides what
/// still gets there, and nothing gets there twice.
pub(crate) enum Word {
    Said(Said),
    StopTask {
        key: String,
        result: oneshot::Sender<Result<(), String>>,
    },
    Changed {
        message: String,
        change: Change,
        result: oneshot::Sender<Result<(), String>>,
    },
    Answered {
        question: String,
        answer: Answer,
        result: oneshot::Sender<Result<(), String>>,
    },
}

pub(crate) struct Said {
    pub(crate) message: LiveMessage,
    /// As Claude is to read it, with the paths of the images.
    text: String,
    pub(crate) answer: oneshot::Sender<Result<(), String>>,
}

/// What the user wants of a message that Claude has not read yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Withdraw,
    SendNow,
}

/// A message on the CLI's input.
struct Unread {
    message: LiveMessage,
    text: String,
    /// What `SendMessage` calls the subagent it is for.
    agent: Option<String>,
    /// Waits for the CLI to give the message back.
    change: Option<Change>,
}

impl Unread {
    /// Whether Claude is to read it at once.
    fn is_urgent(&self) -> bool {
        self.message.was.is_some()
    }

    fn hurry(&mut self) {
        let id = Uuid::new_v4().to_string();
        let old = std::mem::replace(&mut self.message.id, id);
        self.message.was.get_or_insert(old);
    }

    fn line(&self) -> String {
        let LiveMessage {
            id, to, to_title, ..
        } = &self.message;
        let text = match (&self.agent, to) {
            (Some(agent), Some(task)) => {
                let address = Address {
                    id: id.clone(),
                    agent: agent.clone(),
                    task: task.clone(),
                    title: to_title.clone().unwrap_or_default(),
                };
                &messages::wrap(&address, &self.text)
            }
            _ => &self.text,
        };
        messages::message_line(id, text, self.is_urgent())
    }
}

/// What a client needs to catch up on a run. Every frame is kept exactly as it was sent:
/// merging frames would break clients that have already applied some of them. Leaving out
/// one that a later one replaces does not, as numbers may be skipped.
#[derive(Default)]
struct Replay {
    /// The `running` status and the prompt.
    head: Vec<Frame>,
    /// Stands in for frames that no longer fit.
    gap: Option<(u64, Frame)>,
    tail: VecDeque<(u64, Frame)>,
    tail_bytes: usize,
    /// Frames that only the last one of their kind counts of. They are few and small, and
    /// they stay when the tail is cut.
    latest: HashMap<String, (u64, Frame)>,
}

/// What a frame replaces: an earlier one with the same name.
fn supersedes(event: &ChatEvent) -> Option<String> {
    match event {
        ChatEvent::Task { task } => Some(format!("task {}", task.key)),
        ChatEvent::Model { .. } => Some("model".to_owned()),
        ChatEvent::Context { .. } => Some("context".to_owned()),
        ChatEvent::UsageUpdate { .. } => Some("usage".to_owned()),
        ChatEvent::Waiting { .. } => Some("waiting".to_owned()),
        // Whoever has asked for it may be connecting again.
        ChatEvent::Withdrawn { id } => Some(format!("withdrawn {id}")),
        ChatEvent::Activity { .. } => Some("activity".to_owned()),
        // So a client that comes later sees those that are open.
        ChatEvent::Question { question } => Some(format!("question {}", question.id)),
        ChatEvent::QuestionClosed { id, .. } => Some(format!("question {id}")),
        _ => None,
    }
}

impl Replay {
    fn push(&mut self, run_id: u64, seq: u64, frame: Frame, name: Option<String>) {
        if self.head.len() < 2 {
            self.head.push(frame);
            return;
        }
        if let Some(name) = name {
            self.latest.insert(name, (seq, frame));
            return;
        }
        self.tail_bytes += frame.len();
        self.tail.push_back((seq, frame));
        let mut dropped = None;
        while self.tail_bytes > REPLAY_BYTES && self.tail.len() > 1 {
            if let Some((seq, frame)) = self.tail.pop_front() {
                self.tail_bytes -= frame.len();
                dropped = Some(seq);
            }
        }
        if let Some(seq) = dropped {
            // Under the last dropped number, clients that saw those frames skip it.
            let text = "Earlier output of this run is left out here; it is in the history \
                        once the run ends."
                .to_owned();
            self.gap = Some((seq, encode(run_id, seq, ChatEvent::Notice { text })));
        }
    }

    fn frames(&self) -> Vec<Frame> {
        let mut rest: Vec<&(u64, Frame)> = self
            .gap
            .iter()
            .chain(&self.tail)
            .chain(self.latest.values())
            .collect();
        rest.sort_by_key(|(seq, _)| *seq);
        let rest = rest.into_iter().map(|(_, frame)| frame);
        self.head.iter().chain(rest).cloned().collect()
    }
}

/// Where a history read has to stop.
pub struct HistoryBounds {
    pub transcript: Option<PathBuf>,
    pub end: u64,
    pub completed_run_id: u64,
}

/// A run in a folder's session list.
pub struct ActiveSession {
    pub id: Uuid,
    pub title: Option<String>,
    pub started_ms: u64,
    pub waiting: bool,
}

impl Runner {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::default(),
            registry: Default::default(),
            last_run_id: AtomicU64::new(now_ms()),
        }
    }

    /// The session's shared state, created on first use and dropped once unused.
    pub fn session(&self, id: Uuid) -> Arc<Session> {
        let mut sessions = lock(&self.sessions);
        // The run task, sockets and requests each hold a clone.
        sessions.retain(|_, session| Arc::strong_count(session) > 1);
        Arc::clone(sessions.entry(id).or_insert_with(|| {
            Arc::new(Session {
                id,
                registry: Arc::clone(&self.registry),
                starting: Default::default(),
                open_tasks: Default::default(),
                files: Default::default(),
                state: Default::default(),
                children: Default::default(),
                codex_turn: Default::default(),
            })
        }))
    }

    /// Files of the session have changed.
    pub fn touch(&self, id: Uuid) {
        if let Some(session) = lock(&self.sessions).get(&id) {
            session.files.send_replace(());
        }
    }

    pub fn touch_all(&self) {
        for session in lock(&self.sessions).values() {
            session.files.send_replace(());
        }
    }

    /// Clock-based, but always above every earlier id.
    fn next_run_id(&self) -> u64 {
        let now = now_ms();
        let next = |last: u64| now.max(last + 1);
        next(
            self.last_run_id
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |last| Some(next(last)))
                .unwrap_or_else(|last| last),
        )
    }

    fn collect_active<T>(&self, mut pick: impl FnMut(Uuid, &ActiveRun) -> Option<T>) -> Vec<T> {
        let sessions: Vec<_> = lock(&self.sessions).values().cloned().collect();
        sessions
            .iter()
            .filter_map(|s| {
                lock(&s.state)
                    .active
                    .as_ref()
                    .and_then(|run| pick(s.id, run))
            })
            .collect()
    }

    /// The chats with a run, their folders, and whether they wait for the user.
    pub fn active(&self) -> Vec<(Uuid, String, bool)> {
        self.collect_active(|id, run| Some((id, run.folder.clone(), !run.questions.is_empty())))
    }

    /// Folder and title of each chat with a run.
    pub fn at_work(&self) -> Vec<(String, Option<String>)> {
        self.collect_active(|_, run| Some((run.folder.clone(), run.title.clone())))
    }

    pub fn active_in(&self, folder: &str) -> Vec<ActiveSession> {
        self.collect_active(|id, run| {
            (run.folder == folder).then(|| ActiveSession {
                id,
                title: run.title.clone(),
                started_ms: run.started_ms,
                waiting: !run.questions.is_empty(),
            })
        })
    }

    pub fn process_groups(&self) -> Vec<i32> {
        self.collect_active(|_, run| run.process_group)
    }

    /// Decided under the session lock, so that a run starting or ending meanwhile is
    /// either wholly in the history or wholly left to the socket. Blocking.
    pub fn history_bounds(&self, projects: &Path, id: Uuid) -> HistoryBounds {
        let session = self.session(id);
        let state = lock(&session.state);
        if let Some(run) = &state.active {
            return HistoryBounds {
                transcript: run.transcript.clone(),
                end: run.transcript_len,
                completed_run_id: run.run_id - 1,
            };
        }
        let transcript = folders::find_transcript(projects, id);
        HistoryBounds {
            end: transcript.as_deref().map_or(0, file_len),
            transcript,
            // Every run of this session so far has a lower id, and any later one a higher.
            completed_run_id: self.last_run_id.load(Ordering::SeqCst),
        }
    }
}

impl Default for Runner {
    fn default() -> Self {
        Self::new()
    }
}

fn file_len(path: &Path) -> u64 {
    path.metadata().map_or(0, |m| m.len())
}

impl Session {
    pub(crate) fn codex_started(&self, turn: &str) {
        lock(&self.codex_turn).1 = Some(turn.into());
    }
    /// The active turn belongs to socket replay. Keep the last run number
    /// even after it ends so a concurrent history request notices the change.
    pub(crate) fn codex_boundary(&self) -> (u64, Option<String>) {
        let state = lock(&self.state);
        let (last, turn) = &*lock(&self.codex_turn);
        match &state.active {
            Some(run) => (run.run_id - 1, turn.clone()),
            None => (*last, None),
        }
    }

    /// Frames to catch up on and the live feed after them, without gap or overlap.
    pub fn subscribe(&self) -> (Vec<Frame>, broadcast::Receiver<Frame>) {
        let mut state = lock(&self.state);
        let live = state
            .live
            .get_or_insert_with(|| broadcast::channel(LIVE_QUEUE).0)
            .subscribe();
        let frames = match &state.active {
            Some(run) => run.replay.frames(),
            None => vec![encode(
                0,
                0,
                ChatEvent::Status {
                    state: RunState::Idle,
                },
            )],
        };
        (frames, live)
    }

    /// Returns whether there was a run to stop.
    pub fn abort(&self) -> bool {
        let state = lock(&self.state);
        state
            .active
            .as_ref()
            .inspect(|run| run.abort.cancel())
            .is_some()
    }

    fn inbox(&self) -> Option<mpsc::Sender<Word>> {
        let state = lock(&self.state);
        state.active.as_ref().map(|run| run.inbox.clone())
    }

    /// Tells the attached clients something that is not part of a run.
    pub fn tell(&self, event: ChatEvent) {
        if let Some(live) = &lock(&self.state).live {
            let _ = live.send(encode(0, 0, event));
        }
    }

    pub fn waiting_for(&self, question: &str) -> bool {
        lock(&self.state)
            .active
            .as_ref()
            .is_some_and(|run| run.questions.iter().any(|q| q.id == question))
    }

    pub fn is_active(&self) -> bool {
        lock(&self.state).active.is_some()
    }
}

impl SessionState {
    fn publish(&mut self, event: ChatEvent) {
        let Some(run) = &mut self.active else { return };
        if let Some(slot) = &mut run.planning {
            slot.observe(&event);
        }
        if let Some(card) = &mut run.card {
            card.observe(&event);
        }
        if let Some(reply) = &mut run.delegated {
            reply.observe(&event);
        }
        if let ChatEvent::Error { message } = &event {
            run.limited |= crate::journal::is_usage_limit(message);
        }
        run.last_seq += 1;
        let name = supersedes(&event);
        let frame = encode(run.run_id, run.last_seq, event);
        run.replay
            .push(run.run_id, run.last_seq, frame.clone(), name);
        if let Some(live) = &self.live {
            let _ = live.send(frame);
        }
    }
}

type ReviewStart = (oneshot::Sender<Result<(), String>>, serde_json::Value);

pub enum Prompt {
    Recovered {
        text: String,
        message_id: String,
    },
    Text(String),
    Scheduled(String),
    Followup(String),
    Delegated(String, mcp::Reply),
    Card(String, board::Answer),
    Planning(String, crate::brain::planning::ReplySlot),
    /// The handover request waits until the new chat can be opened.
    Review(oneshot::Sender<Result<(), String>>, protocol::ReviewRequest),
}

/// Starts a run, or says why not.
pub async fn start(
    state: &Shared,
    session: &Arc<Session>,
    folder: String,
    prompt: Prompt,
    mut options: RunOptions,
    images: Vec<String>,
) -> Result<(), String> {
    let may_use_budget_confirmation = !matches!(
        &prompt,
        Prompt::Scheduled(_) | Prompt::Followup(_) | Prompt::Delegated(..) | Prompt::Card(..)
    );
    let mut card = None;
    let mut planning = None;
    let mut delegated = None;
    let mut recovered = None;
    let (text, review) = match prompt {
        Prompt::Recovered { text, message_id } => {
            recovered = Some(message_id);
            (text, None)
        }
        Prompt::Text(text) | Prompt::Scheduled(text) | Prompt::Followup(text) => (text, None),
        Prompt::Delegated(text, reply) => {
            options.ask_first |= reply.on_board && state.chats.is_codex(session.id);
            delegated = Some(reply);
            (text, None)
        }
        Prompt::Card(text, answer) => {
            card = Some(answer);
            // Only its sandbox stops Codex from pushing. Claude keeps the user's own mode,
            // without the commands that merge or push.
            options.ask_first |= state.chats.is_codex(session.id);
            (text, None)
        }
        Prompt::Planning(text, reply) => {
            planning = Some(reply);
            (text, None)
        }
        Prompt::Review(ready, review) => {
            let scope=match &review.target{
                protocol::ReviewTarget::UncommittedChanges=>"the uncommitted changes in this folder, including staged, unstaged and untracked files".into(),
                protocol::ReviewTarget::BaseBranch{branch}=>format!("the changes on the current branch since its merge base with {branch}"),
                protocol::ReviewTarget::Commit{sha}=>format!("only the changes introduced by commit {sha}"),
            };
            let mut text = format!(
                "Review {scope}. Report actionable issues in order of severity with file names and line numbers. If you find none, say so. Do not edit files or commit anything."
            );
            let target = if review.focus.trim().is_empty() {
                serde_json::to_value(&review.target).map_err(|_| "Invalid review target")?
            } else {
                text.push_str(" Focus on: ");
                text.push_str(review.focus.trim());
                serde_json::json!({"type":"custom","instructions":text})
            };
            if review.agent == protocol::Agent::Claude {
                text.insert_str(0, "/code-review ")
            }
            (text, Some((ready, target)))
        }
    };
    check_text(&text, &images)?;
    if state.shutdown.is_cancelled() {
        return Err("The daemon is shutting down".into());
    }
    let _starting = session.starting.lock().await;
    state.work().await.map_err(|e| e.1)?;
    if session.is_active() {
        return Err("This session is already answering a prompt".into());
    }
    // Membership edits also take session.starting. A stale client, scheduled
    // prompt or queued follow-up cannot opt another member out of plan mode.
    state.brain.check_checkout(state, session.id).await?;
    let on_board = card.is_some();
    let in_planning = planning.is_some();
    let preset = state.brain.helper(session.id);
    let quiet = delegated.is_some() || preset.is_some();
    let duty = state
        .brain
        .configure_turn(session.id, &mut options, on_board);
    options.plan |= duty != Duty::Edits || in_planning;
    // Any other plan is the user's to approve, in the chat it was made in.
    let refuse = if in_planning || (delegated.is_some() && options.plan) {
        Refuse::Permissions
    } else if duty == Duty::PlansOnly {
        Refuse::Plans
    } else {
        Refuse::Nothing
    };
    if !on_board && !options.plan && state.brain.checkout_in_use(&folder) {
        return Err(CHECKOUT_IN_USE.into());
    }
    let identity = state.brain.usage_identity(session.id);
    let provider = if state.chats.is_codex(session.id) {
        protocol::UsageProvider::Codex
    } else {
        protocol::UsageProvider::Claude
    };
    if !state.brain.usage.provider_enabled(provider) {
        return Err("This provider is paused in Brain usage settings".into());
    }
    if let Some((task_id, _)) = &identity {
        match state
            .brain
            .usage
            .authorize_prompt(Some(task_id), may_use_budget_confirmation)
        {
            protocol::BudgetDecision::NeedsConfirmation | protocol::BudgetDecision::Stop => {
                return Err("This task reached its token budget. Confirm one more prompt in Brain usage settings.".into());
            }
            protocol::BudgetDecision::Warn => {
                // The usage panel carries the exact count and threshold; this also gives the
                // active chat a durable warning before another request is sent.
                session.tell(ChatEvent::Notice {
                    text: "This task is at its token warning threshold.".into(),
                });
            }
            protocol::BudgetDecision::Allowed => {}
        }
    }
    if !state.chats.is_codex(session.id) {
        options::check(&options)?;
    }
    let (cwd, transcript, files, roles) = {
        let (state, folder, id) = (Arc::clone(state), folder.clone(), session.id);
        let images = images.clone();
        tokio::task::spawn_blocking(move || {
            let (cwd, transcript) = check(&state, &folder, id)?;
            let files = uploads::resolve(&state.config, &images)?;
            let roles = state.brain.claude_roles(id, &state.config.state_dir)?;
            Ok::<_, String>((cwd, transcript, files, roles))
        })
        .await
        .map_err(|_| "Internal error".to_owned())??
    };

    let abort = delegated
        .as_ref()
        .map(|reply| reply.stop.clone())
        .or_else(|| card.as_ref().map(|answer| answer.stop.clone()))
        .unwrap_or_else(|| state.shutdown.child_token());
    if abort.is_cancelled() {
        return Err("Caller stopped".into());
    }
    let _role = state.work().await.map_err(|e| e.1)?;
    // Also for whoever helps with it.
    let has_card_limits = on_board || delegated.as_ref().is_some_and(|reply| reply.on_board);
    let mut access =
        mcp::Access::open(state, session.id, &options, &abort, quiet, has_card_limits)?;
    if refuse == Refuse::Permissions
        && !options.ask_first
        && let Some(access) = &mut access
    {
        let mode = state.config.permission_mode.as_deref();
        access.only_plans(state.settings.bypass(mode));
    }
    let started_ms = now_ms();
    let (turns, activity) = Turns::begin(started_ms);
    let (sender, inbox) = mpsc::channel(1);
    let run_id = state.runner.next_run_id();
    let title = title_from_prompt(&text).or((!images.is_empty()).then(|| IMAGE_TITLE.into()));
    state.active_runs.begin(
        protocol::InterruptedRun {
            run_id,
            session_id: session.id.to_string(),
            folder: folder.clone(),
            title: title.clone(),
            started_ms,
            messages: Vec::new(),
        },
        options.clone(),
        recovered.as_deref(),
    )?;
    {
        let mut session_state = lock(&session.state);
        *lock(&session.codex_turn) = (run_id, None);
        session.begin_agents(run_id, &folder, options.model.clone(), title.clone());
        session_state.active = Some(ActiveRun {
            run_id,
            planning,
            card,
            delegated,
            folder: folder.clone(),
            title,
            started_ms,
            transcript_len: transcript.as_deref().map_or(0, file_len),
            transcript: transcript.clone(),
            process_group: None,
            abort: abort.clone(),
            inbox: sender,
            questions: Vec::new(),
            limited: false,
            last_seq: 0,
            replay: Replay::default(),
        });
        session_state.publish(ChatEvent::Status {
            state: RunState::Running,
        });
        session_state.publish(ChatEvent::UserMessage {
            text: text.clone(),
            images,
        });
        session_state.publish(ChatEvent::Activity { activity });
    }
    session.open_tasks.send_replace(Some(Vec::new()));
    let run = Run {
        access,
        quiet,
        state: Arc::clone(state),
        session: Arc::clone(session),
        folder,
        options: options.clone(),
        review,
        started: Instant::now(),
        outcome: Outcome {
            is_error: true,
            aborted: false,
        },
        pending: String::new(),
        last_flush: None,
        translator: Translator::default(),
        context: None,
        input: None,
        questions: Questions::new(refuse),
        requests: Default::default(),
        unread: Vec::new(),
        dropped: Vec::new(),
        held: Vec::new(),
        ending: Ending::ByItself,
        continues: false,
        let_go: HashSet::new(),
        settled: Instant::now(),
        heard: Instant::now(),
        turns,
    };
    state.notify_session(&run.folder, session.id);
    if run.review.is_none() && !in_planning && !quiet && !on_board {
        prompts::record(state, &text);
    }
    // Keep the user's own words in the live chat and prompt history.
    let mut text = state.brain.brief(session.id, text, in_planning);
    if let Some(preset) = preset
        && !text.trim_start().starts_with('/')
    {
        text = crate::brain::planning::append_context(
            text,
            &mcp::helper_context(state, session.id, &preset),
        );
    }
    if state.chats.is_codex(session.id) {
        state.tasks.spawn(async move {
            let mut run = run;
            match crate::codex::turn(&mut run, cwd, text, files, abort, inbox).await {
                Ok(aborted) => {
                    run.outcome = Outcome {
                        is_error: false,
                        aborted,
                    }
                }
                Err(_) if run.state.shutdown.is_cancelled() => {
                    run.outcome = Outcome {
                        is_error: false,
                        aborted: true,
                    }
                }
                Err(message) => {
                    run.review_ready(Err(message.clone()));
                    run.event(ChatEvent::Error { message });
                }
            }
            run.finish().await;
        });
        return Ok(());
    }
    let mut command = command(state, session.id, &cwd, transcript.is_some(), &options);
    if let Some(access) = &run.access {
        access.claude(&mut command);
    }
    if has_card_limits {
        command.args([
            "--disallowedTools",
            "Bash(git push:*),Bash(git -C * push:*),Bash(git merge:*),Bash(git -C * merge:*)",
        ]);
    } else if state.brain.push_blocked() {
        command.args([
            "--disallowedTools",
            "Bash(git push:*),Bash(git -C * push:*)",
        ]);
    }
    uploads::allow(&mut command, &state.config.state_dir);
    let text = uploads::prompt(text, &files);
    if let Some(file) = &roles {
        command.arg("--agents").arg(&file.0);
    }
    state.tasks.spawn(async move {
        run.execute(command, text, inbox, abort).await;
        drop(roles);
    });
    Ok(())
}

fn check_text(text: &str, images: &[String]) -> Result<(), String> {
    if text.trim().is_empty() && images.is_empty() {
        return Err("The prompt is empty".into());
    }
    if text.len() > MAX_PROMPT_BYTES {
        return Err("The prompt is larger than 1 MB".into());
    }
    Ok(())
}

/// Hands a message to the active run, or says why not. Once accepted, the run either
/// reports it as read or ends with it in the list of unread ones, so the client still has it.
pub async fn say(
    state: &Shared,
    session: &Session,
    text: String,
    images: Vec<String>,
    to: Option<String>,
) -> Result<(), String> {
    const OVER: &str = "The run has finished. Send this as a new prompt";
    check_text(&text, &images)?;
    if state.chats.is_codex(session.id)
        && let Some(key) = &to
    {
        if !lock(&session.children).contains(key) {
            return Err("This subagent is no longer attached to the run".into());
        }
        if !images.is_empty() {
            return Err("Send text to this subagent".into());
        }
    }
    let inbox = {
        let current = lock(&session.state);
        let active = current.active.as_ref().ok_or(OVER)?;
        if active.planning.is_some() || active.delegated.is_some() || active.card.is_some() {
            return Err("This agent is replying to the group. Answer its question above, or stop it to send something else.".into());
        }
        active.inbox.clone()
    };
    let files = {
        let (state, images) = (Arc::clone(state), images.clone());
        tokio::task::spawn_blocking(move || uploads::resolve(&state.config, &images))
            .await
            .map_err(|_| "Internal error".to_owned())??
    };
    let (answer, answered) = oneshot::channel();
    // For a subagent it is wrapped as it is.
    let typed = if to.is_none() {
        crate::brain::planning::sealed(text.clone())
    } else {
        text.clone()
    };
    let message = Said {
        text: uploads::prompt(typed, &files),
        message: LiveMessage {
            id: Uuid::new_v4().to_string(),
            text,
            images,
            to,
            to_title: None,
            was: None,
        },
        answer,
    };
    let slot = inbox.reserve().await.map_err(|_| OVER)?;
    {
        let _role = state.work().await.map_err(|e| e.1)?;
        slot.send(Word::Said(message));
    }
    answered.await.map_err(|_| OVER)?
}

/// Asks for a change of a message that has not been read, or says why it cannot be had. What
/// becomes of it is told to all clients, as the CLI may have read the message meanwhile.
pub async fn change(session: &Session, id: &str, change: Change) -> Result<(), String> {
    const OVER: &str = "The run has finished meanwhile";
    let inbox = session.inbox().ok_or(OVER)?;
    let (result, settled) = oneshot::channel();
    let word = Word::Changed {
        message: id.to_owned(),
        change,
        result,
    };
    inbox.send(word).await.map_err(|_| OVER)?;
    settled.await.map_err(|_| OVER)?
}

/// The run rechecks the task before acting. A stale button must never stop the run.
pub async fn stop_task(session: &Session, key: String) -> Result<(), String> {
    const OVER: &str = "The run has finished";
    let inbox = session.inbox().ok_or(OVER)?;
    let (result, settled) = oneshot::channel();
    inbox
        .send(Word::StopTask { key, result })
        .await
        .map_err(|_| OVER)?;
    timeout(Duration::from_secs(10), settled)
        .await
        .map_err(|_| "The agent did not confirm stopping this task")?
        .map_err(|_| OVER)?
}

/// Hands the answer to a question to the active run, or says why it does not count.
pub async fn answer(session: &Session, question: String, answer: Answer) -> Result<(), String> {
    let inbox = session.inbox().ok_or(NOT_OPEN)?;
    let (result, settled) = oneshot::channel();
    let word = Word::Answered {
        question,
        answer,
        result,
    };
    inbox.send(word).await.map_err(|_| NOT_OPEN)?;
    settled.await.map_err(|_| NOT_OPEN)?
}

/// Resolves the folder and makes sure the session may run there. Blocking.
pub(crate) fn check(
    state: &AppState,
    folder: &str,
    id: Uuid,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    let (cwd, transcript) = locate(state, folder, id)?;
    if transcript.is_none() || state.chats.is_codex(id) {
        let chat = state.chats.get(id).ok_or(
            "This draft has no saved chat. Copy your text, choose New chat and paste it there.",
        )?;
        if chat.folder != folder {
            return Err("This session belongs to a different folder".into());
        }
        if chat.agent == protocol::Agent::Codex {
            let is_elsewhere = |thread: &String| state.codex.is_elsewhere(state, thread);
            if chat.thread.as_ref().is_some_and(is_elsewhere) {
                return Err(crate::config::host_text(
                    state.config.host,
                    crate::codex::ELSEWHERE,
                ));
            }
            return Ok((cwd, None));
        }
    }
    if let Some(path) = &transcript
        && !transcript::has_messages(path).map_err(|e| format!("Cannot read this chat: {e}"))?
    {
        return Err(
            "This chat was stopped before Claude saved anything, so it cannot be continued; \
             start a new chat"
                .into(),
        );
    }
    let open_elsewhere = live::list(&state.config.live_sessions_dir(), &[])
        .iter()
        .any(|s| s.session_id == id.to_string());
    if open_elsewhere {
        return Err(
            "This session is open in another Claude Code window; close it there first".into(),
        );
    }
    Ok((cwd, transcript))
}

/// The folder, if it is trusted, and the session's transcript, if it has one. Blocking.
pub fn locate(
    state: &AppState,
    folder: &str,
    id: Uuid,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    let config = &state.config;
    let cwd = state
        .opened
        .resolve(folder)
        .ok_or_else(|| format!("The folder {folder} is not open here. Open it first"))?;
    if !state.trust.is_trusted(&cwd) {
        return Err(format!(
            "The folder {folder} is not trusted yet. Claude runs the hooks and settings that \
             come with a folder, so confirm that you trust it first"
        ));
    }
    let transcript = match folders::find_transcript(&config.projects_dir(), id) {
        None => None,
        Some(_) => Some(
            folders::session_files(state, &cwd)
                .into_iter()
                .find(|file| file.id == id)
                .ok_or_else(|| "This session belongs to a different folder".to_owned())?
                .path,
        ),
    };
    Ok((cwd, transcript))
}

/// `claude -p` in its own process group, with pipes and without this daemon's own settings.
pub fn claude(config: &Config, cwd: &Path) -> Command {
    let mut command = claude_cli(config, cwd);
    command.arg("-p");
    command
}

/// For a subcommand such as `claude plugin`, which asks no model.
pub(crate) fn claude_cli(config: &Config, cwd: &Path) -> Command {
    let mut command = agent_command(config, &config.claude_bin, cwd);
    if config.claude_dir_is_custom {
        command.env("CLAUDE_CONFIG_DIR", &config.claude_dir);
    }
    command
}

pub(crate) fn agent_command(config: &Config, bin: &Path, cwd: &Path) -> Command {
    let mut command = Command::new(bin);
    for key in scrubbed_env() {
        command.env_remove(key);
    }
    command.envs(secrets::hooks::environment(config));
    // Either CLI may be a script run by the `node` beside it, which launchd's PATH lacks.
    if let Some(bin_dir) = bin.parent() {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::iter::once(bin_dir.to_path_buf()).chain(std::env::split_paths(&path));
        if let Ok(path) = std::env::join_paths(dirs) {
            command.env("PATH", path);
        }
    }
    command
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    command
}

/// `options` must have passed [`options::check`].
fn command(state: &AppState, id: Uuid, cwd: &Path, resume: bool, options: &RunOptions) -> Command {
    let config = &state.config;
    let mut command = claude(config, cwd);
    command
        .arg(if resume { "--resume" } else { "--session-id" })
        .arg(id.to_string())
        .args([
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--replay-user-messages",
            "--verbose",
            "--include-partial-messages",
            // What needs the user's permission is asked on the output, and the CLI waits.
            "--permission-prompt-tool",
            "stdio",
        ]);
    if let Some(model) = &options.model {
        command.args(["--model", model]);
    }
    if let Some(effort) = &options.effort {
        command.args(["--effort", effort]);
    }
    let mode = if options.plan {
        Some("plan")
    } else if options.ask_first
        && state
            .settings
            .can_ask_first(config.permission_mode.as_deref())
    {
        Some("manual")
    } else {
        config.permission_mode.as_deref()
    };
    if let Some(mode) = mode {
        command.args(["--permission-mode", mode]);
    }
    command
}

struct Outcome {
    is_error: bool,
    aborted: bool,
}

/// How a run gets out of the way of the next one.
#[derive(PartialEq)]
enum Ending {
    ByItself,
    /// What is held is wanted now, so nobody waits for the end.
    Hurried,
    /// The CLI has been told.
    Interrupted,
}

/// The task driving one CLI process. Dropping it ends the run, so not even a panic can
/// leave a session marked as running.
pub(crate) struct Run {
    pub(crate) access: Option<mcp::Access>,
    quiet: bool,
    pub(crate) state: Shared,
    pub(crate) session: Arc<Session>,
    pub(crate) folder: String,
    pub(crate) options: RunOptions,
    pub(crate) review: Option<ReviewStart>,
    started: Instant,
    outcome: Outcome,
    /// Text not yet sent.
    pending: String,
    last_flush: Option<Instant>,
    translator: Translator,
    /// The model and the last sent use of its context window.
    context: Option<(String, ContextUsage)>,
    /// Lines for the CLI. It ends by itself some time after this is closed.
    input: Option<mpsc::UnboundedSender<String>>,
    questions: Questions,
    pub(crate) requests: crate::codex::Requests,
    /// In the order in which Claude will read them.
    unread: Vec<Unread>,
    /// Those that Claude will not read any more.
    dropped: Vec<Unread>,
    /// Said once the input was closed. The next run starts with them.
    held: Vec<Unread>,
    ending: Ending,
    /// The next run follows at once, so the end of this one is no news.
    continues: bool,
    /// The tool calls that Claude was told not to wait for.
    let_go: HashSet<String>,
    /// Until then a turn may begin by itself.
    settled: Instant,
    /// When the CLI last said something.
    heard: Instant,
    turns: Turns,
}

impl Run {
    pub(crate) fn review_ready(&mut self, result: Result<(), String>) {
        if let Some((ready, _)) = self.review.take() {
            let _ = ready.send(result);
        }
    }

    async fn execute(
        mut self,
        mut command: Command,
        prompt: String,
        inbox: mpsc::Receiver<Word>,
        abort: CancellationToken,
    ) {
        let Ok(role) = self.state.work().await else {
            self.outcome.aborted = true;
            self.outcome.is_error = false;
            self.review_ready(Err("The daemon is shutting down".into()));
            return;
        };
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                let program = command.as_std().get_program().to_string_lossy();
                let message = format!("Cannot start {program}: {e}");
                self.review_ready(Err(message.clone()));
                self.publish(ChatEvent::Error { message });
                return;
            }
        };
        drop(role);
        self.review_ready(Ok(()));
        tracing::info!(session = %self.session.id, folder = %self.folder, "run started");
        let group = child.id().map(|pid| pid as i32);
        match self.drive(&mut child, group, prompt, inbox, &abort).await {
            Ok(status) => {
                self.outcome.is_error |= !status.success();
                if self.outcome.aborted || self.ending == Ending::Interrupted {
                    self.outcome.is_error = false;
                }
            }
            Err(e) => {
                signal(group, libc::SIGKILL);
                self.publish(ChatEvent::Error {
                    message: format!("Lost contact with claude: {e}"),
                });
            }
        }
        tracing::info!(
            session = %self.session.id,
            failed = self.outcome.is_error,
            aborted = self.outcome.aborted,
            seconds = self.started.elapsed().as_secs(),
            "run ended"
        );
        self.finish().await;
    }

    async fn finish(mut self) {
        let next = self.follow_up();
        let (state, session) = (Arc::clone(&self.state), Arc::clone(&self.session));
        let (folder, options) = (self.folder.clone(), self.options.clone());
        // Ends the run.
        drop(self);
        if let Some((text, images)) = next {
            go_on(state, session, folder, text, options, images).await;
        }
    }

    /// What was said too late for this run and shall start the next one. After a failure, or
    /// if the user has stopped Claude, it goes back to the client instead.
    fn follow_up(&mut self) -> Option<(String, Vec<String>)> {
        let is_cut_off = self.outcome.aborted || self.state.shutdown.is_cancelled();
        if self.held.is_empty() || is_cut_off || self.outcome.is_error {
            return None;
        }
        let held: Vec<_> = self.held.drain(..).map(|unread| unread.message).collect();
        self.publish_unread();
        self.continues = true;
        let texts = held.iter().map(|message| message.text.trim());
        let texts: Vec<_> = texts.filter(|text| !text.is_empty()).collect();
        let text = texts.join("\n\n");
        Some((text, held.into_iter().flat_map(|m| m.images).collect()))
    }

    async fn drive(
        &mut self,
        child: &mut Child,
        group: Option<i32>,
        prompt: String,
        mut inbox: mpsc::Receiver<Word>,
        abort: &CancellationToken,
    ) -> io::Result<ExitStatus> {
        if let Some(run) = &mut lock(&self.session.state).active {
            run.process_group = group;
        }
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(io::Error::other("no pipes"));
        };
        // Apart from reading, so that neither side can block the other.
        let (input, queue) = mpsc::unbounded_channel();
        let _ = input.send(messages::prompt_line(&prompt));
        self.input = Some(input);
        tokio::spawn(write_lines(stdin, queue));
        let stderr = tokio::spawn(read_tail(stderr));
        let (sender, mut lines) = mpsc::channel(16);
        let reader = tokio::spawn(read_lines(stdout, sender));

        let mut stops = HashMap::new();
        let mut reading = true;
        let mut status = None;
        let mut deadline: Option<Instant> = None;
        while reading || status.is_none() {
            let tasks_at = self.translator.next_task_due();
            let close_at = self.input_ends();
            tokio::select! {
                biased;
                () = abort.cancelled(), if status.is_none() && !self.outcome.aborted => {
                    self.outcome.aborted = true;
                    self.close_input();
                    signal(group, libc::SIGINT);
                    deadline = Some(Instant::now() + ABORT_GRACE);
                }
                () = at(deadline) => {
                    if status.is_some() {
                        reader.abort();
                        break;
                    }
                    tracing::warn!(session = %self.session.id, "claude ignored SIGINT; killing it");
                    signal(group, libc::SIGKILL);
                    deadline = None;
                }
                exit = child.wait(), if status.is_none() => {
                    status = Some(exit?);
                    self.close_input();
                    deadline = Some(Instant::now() + DRAIN);
                }
                () = self.flush_due() => self.flush(),
                () = at(close_at) => self.close_input(),
                Some(word) = inbox.recv() => match word {
                    Word::StopTask { key, result } => {
                        let id = self.session.open_tasks.borrow().as_ref().and_then(|open| {
                            open.iter().find(|t| t.info.key == key && matches!(t.info.kind,
                                protocol::TaskKind::Agent | protocol::TaskKind::Command))
                                .and_then(|t| t.id.clone())
                        });
                        let request = Uuid::new_v4().to_string();
                        if let (Some(id), Some(input)) = (id, &self.input)
                            && input.send(messages::stop_line(&request, &id)).is_ok()
                        {
                            stops.insert(request, result);
                        } else {
                            let _ = result.send(Err("This task is no longer running".into()));
                        }
                    }
                    Word::Said(said) => {
                        let _ = said.answer.send(self.pass_on(said.message, said.text));
                    }
                    Word::Changed { message, change, result } => {
                        let _ = result.send(self.change(&message, change));
                        if self.ending == Ending::Hurried && status.is_none() {
                            self.ending = Ending::Interrupted;
                            signal(group, libc::SIGINT);
                            deadline = Some(Instant::now() + ABORT_GRACE);
                        }
                    }
                    Word::Answered { question, answer, result } => {
                        let _ = result.send(self.answer(&question, answer));
                    }
                },
                () = at(tasks_at) => {
                    for event in self.translator.due_tasks() {
                        self.emit(Output::Event(event));
                    }
                }
                line = lines.recv(), if reading => match line {
                    Some(line) => {
                        if !stops.is_empty()
                            && let Ok(reply) = serde_json::from_slice::<serde_json::Value>(&line)
                            && reply["type"] == "control_response"
                            && let Some(id) = reply["response"]["request_id"].as_str()
                            && let Some(result) = stops.remove(id)
                        {
                            let reply = &reply["response"];
                            let _ = result.send(if reply["subtype"] == "success" { Ok(()) } else {
                                Err(reply["error"].as_str().unwrap_or("Claude could not stop this task").to_owned())
                            });
                        }
                        self.read(&line);
                        if let Some(open) = self.translator.changed_tasks() {
                            self.session.open_tasks.send_replace(Some(open));
                        }
                    }
                    None => reading = false,
                },
            }
        }
        self.flush();
        let status = status.ok_or_else(|| io::Error::other("no exit status"))?;
        let is_stopped = self.outcome.aborted || self.ending == Ending::Interrupted;
        if is_stopped {
            // Whatever the CLI left behind; the group is gone if there is nothing.
            signal(group, libc::SIGKILL);
        }
        self.outcome.is_error = self.translator.failed();
        if !status.success() && !is_stopped && !self.translator.has_shown_error() {
            let tail = timeout(Duration::from_secs(1), stderr).await;
            let tail = tail.ok().and_then(Result::ok).unwrap_or_default();
            let message = match tail.trim() {
                "" => format!("claude stopped ({status}) without an explanation"),
                tail => format!("claude stopped ({status}): {tail}"),
            };
            self.publish(ChatEvent::Error { message });
        }
        Ok(status)
    }

    fn read(&mut self, line: &[u8]) {
        // Only there to keep a connection open.
        if line.starts_with(b"{\"type\":\"keep_alive\"") {
            return;
        }
        self.heard = Instant::now();
        let had_tasks = self.translator.tasks().may_wake();
        for output in self.translator.line(line) {
            self.emit(output);
        }
        if had_tasks || self.translator.tasks().may_wake() {
            self.settled = self.heard + SETTLE;
        }
        // Commands are reported only some time after they have started.
        if self.unread.iter().any(Unread::is_urgent) {
            self.let_go();
        }
        self.follow_turn();
    }

    fn follow_turn(&mut self) {
        let is_over = self.translator.is_idle() && self.translator.has_answered();
        let has_tasks = self.translator.tasks().has_any();
        let has_unread = !self.unread.is_empty();
        let activity = self.turns.follow(is_over, has_unread, has_tasks, now_ms());
        if let Some(activity) = activity {
            self.flush();
            self.publish(ChatEvent::Activity { activity });
        }
    }

    /// When to close the input. While Claude works or a task runs, it stays open, so that
    /// Claude can still be told something. Without it a message could only end the run, and
    /// the CLI stops commands in the background a while after it is closed.
    fn input_ends(&self) -> Option<Instant> {
        // A question has no time limit, and its answer needs the input.
        if self.input.is_none() || !self.translator.is_idle() || !self.questions.is_empty() {
            return None;
        }
        let is_done = self.translator.has_answered() && self.unread.is_empty();
        let tasks = self.translator.tasks();
        if is_done && !tasks.may_wake() && !tasks.runs_any(&self.let_go) {
            return Some(self.settled);
        }
        Some(self.heard + SILENCE)
    }

    /// From here on nothing can be answered any more.
    fn close_input(&mut self) {
        self.input = None;
        for (id, outcome) in self.requests.finish() {
            self.close_question(id, outcome);
        }
        for id in self.questions.withdraw_all() {
            self.close_question(id, QuestionOutcome::Withdrawn);
        }
    }

    fn ask(&mut self, request: Request) {
        // The CLI is on its way out, or refuses it by itself, as it cannot hear an answer.
        let Some(input) = &self.input else { return };
        let agent = request
            .agent_id()
            .map(|id| self.translator.tasks().agent(id));
        match self
            .questions
            .ask(request, self.session.id, &self.folder, agent)
        {
            Ok(Some(question)) => self.show_question(question),
            Ok(None) => {}
            Err(refusal) => {
                tracing::warn!(session = %self.session.id, "refused a request of claude");
                let _ = input.send(refusal);
            }
        }
    }

    /// The question is closed by the same task that writes the answer, so there is exactly
    /// one, and it is the first that came.
    fn answer(&mut self, id: &str, answer: Answer) -> Result<(), String> {
        // Plans may be made beside a card, but edits have to wait for it.
        if self.questions.leaves_plan(id, &answer) && self.state.brain.checkout_in_use(&self.folder)
        {
            return Err(CHECKOUT_IN_USE.into());
        }
        let settled = self.questions.answer(id, answer)?;
        // Closing the input withdraws all questions, so there is one here.
        let input = self.input.as_ref().ok_or(NOT_OPEN)?;
        let sent = input.send(settled.line).is_ok();
        // Waiting for the user was no silence of the CLI.
        self.heard = Instant::now();
        self.settled = self.heard + SETTLE;
        let outcome = if sent {
            settled.outcome
        } else {
            QuestionOutcome::Withdrawn
        };
        tracing::info!(session = %self.session.id, ?outcome, "question answered");
        self.close_question(id.to_owned(), outcome);
        sent.then_some(()).ok_or_else(|| NOT_OPEN.to_owned())
    }

    pub(crate) fn show_question(&mut self, question: protocol::Question) {
        self.flush();
        let id = question.id.clone();
        let summary = questions::summary(&question);
        let by_subagent = self.quiet || question.agent.is_some();
        let title = {
            let mut state = lock(&self.session.state);
            state.publish(ChatEvent::Question {
                question: question.clone(),
            });
            state.active.as_mut().and_then(|run| {
                run.questions.push(question);
                self.session.questions_changed(&run.questions);
                run.title.clone()
            })
        };
        // A helper is quiet, but only the user can answer it.
        push::question(
            &self.state,
            &self.folder,
            self.session.id,
            &id,
            title.clone(),
        );
        self.state.notify(DashboardEvent::QuestionAsked {
            folder: self.folder.clone(),
            session_id: self.session.id.to_string(),
            question_id: id,
            title,
            summary,
            by_subagent,
        });
        // For the marks in the folder and chat lists.
        self.state.notify(DashboardEvent::FoldersChanged);
    }

    pub(crate) fn close_question(&mut self, id: String, outcome: QuestionOutcome) {
        self.flush();
        {
            let mut state = lock(&self.session.state);
            state.publish(ChatEvent::QuestionClosed {
                id: id.clone(),
                outcome,
            });
            if let Some(run) = &mut state.active {
                run.questions.retain(|open| open.id != id);
                self.session.questions_changed(&run.questions);
            }
        }
        self.state.notify(DashboardEvent::QuestionClosed {
            folder: self.folder.clone(),
            session_id: self.session.id.to_string(),
            question_id: id,
            outcome,
        });
        // For the marks in the folder and chat lists.
        self.state.notify(DashboardEvent::FoldersChanged);
    }

    pub(crate) fn queue(&mut self, said: Said) {
        // The next prompt must fit even when several messages are combined.
        let mut bytes = said.message.text.len();
        let mut images = said.message.images.len();
        for held in &self.held {
            bytes += held.message.text.len() + 2;
            images += held.message.images.len();
        }
        let result = if bytes > MAX_PROMPT_BYTES || images > protocol::MAX_PROMPT_IMAGES {
            Err("The waiting messages are too large for one prompt".into())
        } else if self.held.len() >= MAX_UNREAD {
            Err(format!("Already waiting for {MAX_UNREAD} messages"))
        } else {
            self.pass_on(said.message, said.text)
        };
        let _ = said.answer.send(result);
    }

    pub(crate) fn waiting(&self, id: &str) -> Option<&LiveMessage> {
        self.held
            .iter()
            .find(|m| m.message.id == id)
            .map(|m| &m.message)
    }

    pub(crate) fn steered(&mut self, id: &str) {
        if let Some(at) = self.held.iter().position(|m| m.message.id == id) {
            let message = self.held.remove(at).message;
            self.flush();
            self.publish(ChatEvent::LiveMessage { message });
            self.publish_unread();
        }
    }

    /// Everything up to the write happens here, in the task that also closes the input. So a
    /// message is either written before that or refused.
    fn pass_on(&mut self, mut message: LiveMessage, text: String) -> Result<(), String> {
        const CLOSED: &str =
            "Claude takes no more messages in this run; send this once it has ended";
        if self.unread.len() + self.held.len() >= MAX_UNREAD {
            return Err(format!(
                "Claude has not read the last {MAX_UNREAD} messages yet"
            ));
        }
        let Some(input) = &self.input else {
            if message.to.is_some() {
                return Err(CLOSED.into());
            }
            self.held.push(Unread {
                message,
                text,
                agent: None,
                change: None,
            });
            self.publish_unread();
            return Ok(());
        };
        let mut agent = None;
        if let Some(key) = &message.to {
            let tasks = self.translator.tasks();
            let (id, title) = tasks
                .running_agent(key)
                .ok_or("That subagent is not running, so it cannot get a message")?;
            // Claude reads nothing while it waits for a subagent.
            for call in tasks.awaited_agents() {
                let _ = input.send(messages::background_line(call));
            }
            message.to_title = Some(title.to_owned());
            agent = Some(id.to_owned());
        }
        let unread = Unread {
            message,
            text,
            agent,
            change: None,
        };
        input.send(unread.line()).map_err(|_| CLOSED)?;
        self.unread.push(unread);
        self.publish_unread();
        Ok(())
    }

    /// Whatever is wanted, the message first has to come back from the CLI: until that has
    /// confirmed it, Claude may read it any time.
    pub(crate) fn change(&mut self, id: &str, change: Change) -> Result<(), String> {
        let is_it = |unread: &Unread| unread.message.id == id;
        if let Some(at) = self.held.iter().position(is_it) {
            // The CLI does not know of it.
            match change {
                Change::Withdraw => {
                    self.held.remove(at);
                    self.flush();
                    self.publish(ChatEvent::Withdrawn { id: id.to_owned() });
                }
                Change::SendNow => {
                    self.held[at].hurry();
                    self.held[..=at].rotate_right(1);
                    if self.ending == Ending::ByItself {
                        self.ending = Ending::Hurried;
                    }
                }
            }
            self.publish_unread();
            return Ok(());
        }
        let input = self
            .input
            .as_ref()
            .ok_or("This run is ending; what Claude has not read comes back by itself")?;
        if let Some(at) = self.dropped.iter().position(is_it) {
            // This one is back already.
            let mut unread = self.dropped.remove(at);
            unread.change = Some(change);
            self.unread.push(unread);
            self.taken_back(id);
            return Ok(());
        }
        let unread = self.unread.iter_mut().find(|unread| is_it(unread));
        let unread = unread.ok_or("Claude has read this already")?;
        if change == Change::SendNow && unread.is_urgent() {
            return Ok(());
        }
        match unread.change.replace(change) {
            None => input
                .send(messages::take_back_line(id))
                .map_err(|_| "Claude has finished meanwhile".to_owned()),
            // The later one counts, except that nothing brings a removed one back.
            Some(Change::Withdraw) => {
                unread.change = Some(Change::Withdraw);
                Ok(())
            }
            Some(Change::SendNow) => Ok(()),
        }
    }

    /// The CLI does not have this message any more, and Claude has not read it.
    fn taken_back(&mut self, id: &str) {
        let Some(mut unread) = self.take_unread(id) else {
            return;
        };
        match unread.change.take() {
            Some(Change::Withdraw) => {
                self.flush();
                self.publish(ChatEvent::Withdrawn { id: id.to_owned() });
            }
            Some(Change::SendNow) => {
                // The CLI ignores an id that it has seen before.
                unread.hurry();
                self.let_go();
                if let Some(input) = &self.input {
                    let _ = input.send(unread.line());
                }
                let at = self.unread.iter().take_while(|m| m.is_urgent()).count();
                self.unread.insert(at, unread);
            }
            None => return self.dropped.push(unread),
        }
        self.publish_unread();
    }

    /// Moves what Claude waits for to the background, so that it can read. Interrupting it
    /// would be as fast, but stops all of its subagents.
    fn let_go(&mut self) {
        let Some(input) = &self.input else { return };
        for call in self.translator.tasks().awaited_calls() {
            if self.let_go.insert(call.to_owned()) {
                let _ = input.send(messages::background_line(call));
            }
        }
    }

    fn take_unread(&mut self, id: &str) -> Option<Unread> {
        let at = self.unread.iter().position(|m| m.message.id == id)?;
        Some(self.unread.remove(at))
    }

    fn save_queue(&self, messages: Option<&[LiveMessage]>) {
        if let Err(e) = self.state.active_runs.update(self.session.id, messages) {
            self.state.save_failed();
            tracing::warn!("cannot save active runs: {e}");
        }
    }

    fn publish_unread(&self) {
        let unread = self.dropped.iter().chain(&self.unread).chain(&self.held);
        let messages: Vec<_> = unread.map(|unread| unread.message.clone()).collect();
        self.save_queue(Some(&messages));
        self.publish(ChatEvent::Waiting {
            messages,
            can_change: true,
        });
    }

    fn emit(&mut self, output: Output) {
        match output {
            Output::Text(text) => {
                self.pending.push_str(&text);
                let due = self
                    .last_flush
                    .is_none_or(|last| last.elapsed() >= TEXT_INTERVAL);
                if due || self.pending.len() >= TEXT_BATCH {
                    self.flush();
                }
            }
            Output::Read(id) => {
                if let Some(Unread { message, .. }) = self.take_unread(&id) {
                    self.flush();
                    self.publish(ChatEvent::LiveMessage { message });
                    self.publish_unread();
                }
            }
            Output::Dropped(id) => self.taken_back(&id),
            Output::TakenBack(TakenBack { id, done }) => match done {
                Ok(true) => self.taken_back(&id),
                // Claude has it; the CLI may say so only later.
                Ok(false) => self.emit(Output::Read(id)),
                Err(reason) => {
                    tracing::warn!("claude cannot give messages back: {reason}");
                    let unread = self.unread.iter_mut().find(|m| m.message.id == id);
                    if let Some(unread) = unread {
                        unread.change = None;
                    }
                    let message = "This version of Claude Code cannot do that".to_owned();
                    self.session.tell(ChatEvent::ChangeRefused { id, message });
                }
            },
            Output::Ask(request) => self.ask(request),
            Output::Withdrawn(request_id) => {
                if let Some(id) = self.questions.withdraw(&request_id) {
                    self.close_question(id, QuestionOutcome::Withdrawn);
                }
            }
            // Being cut short is what the user asked for.
            Output::Event(ChatEvent::Error { .. }) if self.outcome.aborted => {}
            Output::Event(event) => {
                self.flush();
                self.publish(event);
            }
            Output::Inventory(info) => self.state.inventory.remember(&self.folder, *info),
            Output::Accounting(counts) => {
                self.state.brain.record_tokens(
                    &self.state,
                    self.session.id,
                    protocol::UsageProvider::Claude,
                    None,
                    counts,
                );
            }
            Output::ChildAccounting {
                child_id,
                total_tokens,
            } => {
                self.state.brain.record_tokens(
                    &self.state,
                    self.session.id,
                    protocol::UsageProvider::Claude,
                    Some(&child_id),
                    protocol::TokenCounts {
                        unclassified: total_tokens,
                        ..Default::default()
                    },
                );
            }
            Output::Commands(names, terminal) => {
                self.state.commands.remember(&self.folder, names, terminal)
            }
            Output::Limits(info) => {
                if let Some(usage) = self.state.update_usage(&info) {
                    self.state
                        .brain
                        .usage
                        .report_limits(protocol::UsageProvider::Claude, &usage);
                    self.flush();
                    board::wake(&self.state);
                    self.publish(ChatEvent::UsageUpdate { usage });
                }
            }
            Output::Context { model, used_tokens } => {
                let model = model.unwrap_or_default();
                self.context(model, used_tokens);
            }
            Output::Windows(windows) => {
                self.state.learn_windows(&windows);
                if let Some((model, context)) = self.context.take() {
                    let known = context.window_tokens;
                    if self.state.windows.get(&model) == known {
                        self.context = Some((model, context));
                    } else {
                        self.context(model, context.used_tokens);
                    }
                }
            }
        }
    }

    fn context(&mut self, model: String, used_tokens: u64) {
        let context = ContextUsage {
            used_tokens,
            window_tokens: self.state.windows.get(&model),
        };
        self.context = Some((model, context));
        self.flush();
        self.publish(ChatEvent::Context { context });
    }

    pub(crate) fn event(&mut self, event: ChatEvent) {
        self.emit(match event {
            ChatEvent::TextDelta { text } => Output::Text(text),
            other => Output::Event(other),
        })
    }
    pub(crate) fn flush_due(&self) -> impl Future<Output = ()> + use<> {
        at(self
            .last_flush
            .filter(|_| !self.pending.is_empty())
            .map(|last| last + TEXT_INTERVAL))
    }
    pub(crate) fn flush(&mut self) {
        if !self.pending.is_empty() {
            let text = std::mem::take(&mut self.pending);
            self.publish(ChatEvent::TextDelta { text });
            self.last_flush = Some(Instant::now());
        }
    }

    fn publish(&self, event: ChatEvent) {
        self.observe(&event);
        lock(&self.session.state).publish(event);
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.close_input();
        self.flush();
        // Nobody will read these now, so whoever wants them back gets them.
        let withdrawn = |m: &mut Unread| m.change == Some(Change::Withdraw);
        let withdrawn: Vec<_> = self.unread.extract_if(.., withdrawn).collect();
        for Unread { message, .. } in &withdrawn {
            let id = message.id.clone();
            self.publish(ChatEvent::Withdrawn { id });
        }
        if !withdrawn.is_empty() {
            self.publish_unread();
        }
        // Retire the CLI capability before releasing the run or advertising idle.
        self.access.take();
        for event in self.translator.finish_tasks(self.outcome.aborted) {
            self.publish(event);
        }
        // Before the session is free, as the next run sets it again.
        lock(&self.session.children).clear();
        self.session.open_tasks.send_replace(None);
        // The host that goes on offers what this one could not send any more.
        if !(self.outcome.aborted && self.state.retired()) {
            self.save_queue(None);
        }
        let mut ended = {
            let mut state = lock(&self.session.state);
            state.publish(ChatEvent::Done {
                is_error: self.outcome.is_error,
                aborted: self.outcome.aborted,
                duration_ms: self.started.elapsed().as_millis() as u64,
            });
            state.publish(ChatEvent::Status {
                state: RunState::Idle,
            });
            self.session
                .end_agents(self.outcome.aborted, self.outcome.is_error);
            let ended = state.active.take();
            state.live.take_if(|live| live.receiver_count() == 0);
            ended
        };
        let slot = ended.as_mut().and_then(|r| r.planning.take());
        // Its chat is deleted next, so nothing should lead there.
        let is_leaving = slot.as_ref().is_some_and(|s| s.is_closing()) && !self.outcome.is_error;
        if let Some(slot) = slot {
            slot.finish(&self.state, self.outcome.aborted, self.outcome.is_error);
        }
        let step = ended.as_mut().and_then(|r| r.card.take());
        // A step says by itself what became of it, and a helper is no news.
        let is_told = step.is_some() || self.quiet;
        if let Some(answer) = step {
            answer.finish(self.outcome.aborted, self.outcome.is_error);
        }
        board::wake(&self.state);
        if let Some(reply) = ended.as_mut().and_then(|r| r.delegated.take()) {
            reply.finish(self.outcome.aborted, self.outcome.is_error);
        }
        // Nobody asked for the end that a stopping daemon brings about.
        let is_cut_off = self.outcome.aborted && self.state.shutdown.is_cancelled();
        if (!self.outcome.aborted || is_cut_off) && !self.continues && !is_leaving {
            let is_error = self.outcome.is_error || is_cut_off;
            flags::raise(&self.state, self.session.id, is_error);
            if let Some(run) = ended.as_ref().filter(|_| !is_told) {
                let end = match (is_error, run.limited) {
                    (true, true) => RunEnd::Limit,
                    (true, false) => RunEnd::Failed,
                    (false, _) => RunEnd::Finished,
                };
                let id = self.session.id;
                crate::journal::run_ended(&self.state, &run.folder, id, run.started_ms, end);
            }
        }
        self.state.notify_session(&self.folder, self.session.id);
        if let Some(run) = ended.filter(|_| !self.continues) {
            // Not for a run the user stopped, nor while the daemon shuts down.
            if !self.quiet
                && !is_leaving
                && !self.outcome.aborted
                && !self.state.shutdown.is_cancelled()
            {
                let failed = self.outcome.is_error;
                push::run_finished(&self.state, &run.folder, self.session.id, run.title, failed);
            }
            self.state.wake.ended(self.session.id);
            self.state.notify(DashboardEvent::RunFinished {
                quiet: self.quiet || is_leaving,
                folder: run.folder,
                session_id: self.session.id.to_string(),
                run_id: run.run_id,
                is_error: self.outcome.is_error,
                aborted: self.outcome.aborted,
            });
        }
    }
}

/// Starts the next run with what was said too late for the last one. Not an `async fn`, as
/// a run is part of this and this is part of a run.
fn go_on(
    state: Shared,
    session: Arc<Session>,
    folder: String,
    text: String,
    options: RunOptions,
    images: Vec<String>,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        let started = start(
            &state,
            &session,
            folder,
            Prompt::Followup(text.clone()),
            options,
            images.clone(),
        );
        let Err(reason) = started.await else { return };
        // Somebody else may have been faster.
        if say(&state, &session, text.clone(), images, None)
            .await
            .is_err()
        {
            let message = format!("This was not sent: {reason}\n\n{text}");
            session.tell(ChatEvent::Error { message });
        }
    })
}

async fn at(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Signals every process in the group; one that is already gone is not an error.
pub fn signal(group: Option<i32>, signal: i32) {
    if let Some(group) = group.filter(|&g| g > 1) {
        // SAFETY: killpg has no memory effects.
        unsafe { libc::killpg(group, signal) };
    }
}

/// Until the queue is closed, or the CLI quits, which it explains on its own.
async fn write_lines(
    mut stdin: impl AsyncWrite + Unpin,
    mut queue: mpsc::UnboundedReceiver<String>,
) {
    while let Some(line) = queue.recv().await {
        if stdin.write_all(line.as_bytes()).await.is_err() {
            return;
        }
    }
}

async fn read_lines(stdout: impl AsyncRead + Unpin, lines: mpsc::Sender<Vec<u8>>) {
    let mut stdout = BufReader::with_capacity(64 << 10, stdout);
    loop {
        let mut line = Vec::new();
        match stdout.read_until(b'\n', &mut line).await {
            Ok(n) if n > 0 => {
                if lines.send(line).await.is_err() {
                    return;
                }
            }
            _ => return,
        }
    }
}

pub async fn read_tail(mut stderr: impl AsyncRead + Unpin) -> String {
    let mut tail = Vec::new();
    let mut chunk = [0; 4096];
    while let Ok(n @ 1..) = stderr.read(&mut chunk).await {
        tail.extend_from_slice(&chunk[..n]);
        if tail.len() > 2 * STDERR_TAIL {
            tail.drain(..tail.len() - STDERR_TAIL);
        }
    }
    let tail = &tail[tail.len().saturating_sub(STDERR_TAIL)..];
    String::from_utf8_lossy(tail).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{TaskInfo, TaskKind, TaskState};

    #[test]
    fn run_ids_strictly_increase() {
        let runner = Runner::new();
        let ids: Vec<u64> = (0..1000).map(|_| runner.next_run_id()).collect();
        assert!(ids.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(runner.last_run_id.load(Ordering::SeqCst), ids[999]);
        assert!(ids[999] < 1 << 53);
    }

    #[test]
    fn replay_is_bounded_and_keeps_order() {
        let mut replay = Replay::default();
        for seq in 1..=2000 {
            let text = "x".repeat(10_000);
            replay.push(9, seq, encode(9, seq, ChatEvent::TextDelta { text }), None);
        }
        let frames = replay.frames();
        assert!(frames.iter().map(|f| f.len()).sum::<usize>() < REPLAY_BYTES + 50_000);
        let parsed: Vec<ChatFrame> = frames
            .iter()
            .map(|f| serde_json::from_str(f.as_str()).unwrap())
            .collect();
        assert!(parsed.windows(2).all(|w| w[0].seq < w[1].seq));
        assert_eq!(parsed[1].seq, 2);
        assert!(matches!(parsed[2].event, ChatEvent::Notice { .. }));
        assert_eq!(parsed[3].seq, parsed[2].seq + 1);
        assert_eq!(parsed.last().unwrap().seq, 2000);
    }

    #[test]
    fn replay_keeps_only_the_latest_of_each_task() {
        let mut state = SessionState {
            active: Some(ActiveRun {
                run_id: 9,
                planning: None,
                card: None,
                delegated: None,
                folder: String::new(),
                title: None,
                started_ms: 0,
                transcript: None,
                transcript_len: 0,
                process_group: None,
                abort: CancellationToken::new(),
                inbox: mpsc::channel(1).0,
                questions: Vec::new(),
                limited: false,
                last_seq: 0,
                replay: Replay::default(),
            }),
            live: None,
        };
        state.publish(ChatEvent::TextStart);
        state.publish(ChatEvent::TextStart);
        for i in 0..5000 {
            for key in ["a", "b"] {
                state.publish(ChatEvent::Task {
                    task: TaskInfo {
                        key: key.into(),
                        kind: TaskKind::Agent,
                        title: String::new(),
                        agent_type: None,
                        model: None,
                        state: TaskState::Running,
                        background: false,
                        activity: None,
                        tool_count: i,
                        started_at_ms: None,
                        ended_at_ms: None,
                    },
                });
            }
            let text = if i < 10 {
                "x".repeat(2 << 20)
            } else {
                "y".into()
            };
            state.publish(ChatEvent::TextDelta { text });
        }
        let run = state.active.unwrap();
        let frames: Vec<ChatFrame> = run
            .replay
            .frames()
            .iter()
            .map(|f| serde_json::from_str(f.as_str()).unwrap())
            .collect();
        assert!(frames.windows(2).all(|w| w[0].seq < w[1].seq));
        assert_eq!(frames.last().unwrap().seq, run.last_seq);
        let counts: Vec<u32> = frames
            .iter()
            .filter_map(|f| match &f.event {
                ChatEvent::Task { task } => Some(task.tool_count),
                _ => None,
            })
            .collect();
        assert_eq!(counts, [4999, 4999]);
        assert!(matches!(frames[2].event, ChatEvent::Notice { .. }));
    }

    #[test]
    fn unused_sessions_are_dropped() {
        let runner = Runner::new();
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let held = runner.session(a);
        drop(runner.session(b));
        assert!(Arc::ptr_eq(&held, &runner.session(a)));
        assert_eq!(lock(&runner.sessions).len(), 1);
    }
}
