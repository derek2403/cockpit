//! Runs `claude -p` on demand and fans its output out to the attached sockets.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::extract::ws::Utf8Bytes;
use protocol::{ChatEvent, ChatFrame, ContextUsage, DashboardEvent, RunOptions, RunState};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{broadcast, mpsc},
    time::{Instant, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    config::{Config, scrubbed_env},
    folders, live, options, prompts,
    state::{AppState, Shared, lock, now_ms},
    stream::{Output, Translator},
    transcript::{self, IMAGE_TITLE, title_from_prompt},
    uploads,
};

const MAX_PROMPT: usize = 1 << 20;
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

pub struct Runner {
    sessions: Mutex<HashMap<Uuid, Arc<Session>>>,
    /// Starts at the clock, so ids also increase across restarts.
    last_run_id: AtomicU64,
}

pub struct Session {
    pub id: Uuid,
    /// Held while a prompt is being checked, so two cannot start together.
    starting: tokio::sync::Mutex<()>,
    state: Mutex<SessionState>,
}

#[derive(Default)]
struct SessionState {
    active: Option<ActiveRun>,
    live: Option<broadcast::Sender<Frame>>,
}

struct ActiveRun {
    run_id: u64,
    folder: String,
    title: Option<String>,
    started_ms: u64,
    /// Transcript as it was before this run.
    transcript: Option<PathBuf>,
    transcript_len: u64,
    process_group: Option<i32>,
    abort: CancellationToken,
    last_seq: u64,
    replay: Replay,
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
}

impl Runner {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::default(),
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
                starting: Default::default(),
                state: Default::default(),
            })
        }))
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

    pub fn active_folders(&self) -> HashSet<String> {
        self.collect_active(|_, run| Some(run.folder.clone()))
            .into_iter()
            .collect()
    }

    pub fn active_in(&self, folder: &str) -> Vec<ActiveSession> {
        self.collect_active(|id, run| {
            (run.folder == folder).then(|| ActiveSession {
                id,
                title: run.title.clone(),
                started_ms: run.started_ms,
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

    pub fn is_active(&self) -> bool {
        lock(&self.state).active.is_some()
    }
}

impl SessionState {
    fn publish(&mut self, event: ChatEvent) {
        let Some(run) = &mut self.active else { return };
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

/// Starts a run, or says why not.
pub async fn start(
    state: &Shared,
    session: &Arc<Session>,
    folder: String,
    text: String,
    options: RunOptions,
    images: Vec<String>,
) -> Result<(), String> {
    if text.trim().is_empty() && images.is_empty() {
        return Err("The prompt is empty".into());
    }
    if text.len() > MAX_PROMPT {
        return Err("The prompt is larger than 1 MB".into());
    }
    options::check(&options)?;
    if state.shutdown.is_cancelled() {
        return Err("The daemon is shutting down".into());
    }
    let _starting = session.starting.lock().await;
    if session.is_active() {
        return Err("This session is already answering a prompt".into());
    }
    let (cwd, transcript, files) = {
        let (state, folder, id) = (Arc::clone(state), folder.clone(), session.id);
        let images = images.clone();
        tokio::task::spawn_blocking(move || {
            let (cwd, transcript) = check(&state, &folder, id)?;
            let files = uploads::resolve(&state.config.state_dir, &images)?;
            Ok::<_, String>((cwd, transcript, files))
        })
        .await
        .map_err(|_| "Internal error".to_owned())??
    };

    let abort = state.shutdown.child_token();
    {
        let mut session_state = lock(&session.state);
        session_state.active = Some(ActiveRun {
            run_id: state.runner.next_run_id(),
            folder: folder.clone(),
            title: title_from_prompt(&text).or((!images.is_empty()).then(|| IMAGE_TITLE.into())),
            started_ms: now_ms(),
            transcript_len: transcript.as_deref().map_or(0, file_len),
            transcript: transcript.clone(),
            process_group: None,
            abort: abort.clone(),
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
    }
    let run = Run {
        state: Arc::clone(state),
        session: Arc::clone(session),
        folder,
        started: Instant::now(),
        outcome: Outcome {
            is_error: true,
            aborted: false,
        },
        pending: String::new(),
        last_flush: None,
        translator: Translator::default(),
        context: None,
    };
    state.notify_session(&run.folder, session.id);
    prompts::record(state, &text);
    let mut command = command(
        &state.config,
        session.id,
        &cwd,
        transcript.is_some(),
        &options,
    );
    uploads::allow(&mut command, &state.config.state_dir);
    let text = uploads::prompt(text, &files);
    state.tasks.spawn(run.execute(command, text, abort));
    Ok(())
}

/// Resolves the folder and makes sure the session may run there. Blocking.
fn check(state: &AppState, folder: &str, id: Uuid) -> Result<(PathBuf, Option<PathBuf>), String> {
    let config = &state.config;
    let cwd = folders::resolve(&config.watch_root, folder)
        .ok_or_else(|| "There is no such folder".to_owned())?;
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
    if let Some(path) = &transcript
        && !transcript::has_messages(path).map_err(|e| format!("Cannot read this chat: {e}"))?
    {
        return Err(
            "This chat was stopped before Claude saved anything, so it cannot be continued; \
             start a new chat"
                .into(),
        );
    }
    let open_elsewhere = live::list(&config.live_sessions_dir(), &[])
        .iter()
        .any(|s| s.session_id == id.to_string());
    if open_elsewhere {
        return Err(
            "This session is open in another Claude Code window; close it there first".into(),
        );
    }
    Ok((cwd, transcript))
}

/// `options` must have passed [`options::check`].
fn command(config: &Config, id: Uuid, cwd: &Path, resume: bool, options: &RunOptions) -> Command {
    let mut command = Command::new(&config.claude_bin);
    for key in scrubbed_env() {
        command.env_remove(key);
    }
    // `claude` may be a script run by the `node` beside it, which launchd's PATH lacks.
    if let Some(bin_dir) = config.claude_bin.parent() {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::iter::once(bin_dir.to_path_buf()).chain(std::env::split_paths(&path));
        if let Ok(path) = std::env::join_paths(dirs) {
            command.env("PATH", path);
        }
    }
    if config.claude_dir_is_custom {
        command.env("CLAUDE_CONFIG_DIR", &config.claude_dir);
    }
    command
        .arg("-p")
        .arg(if resume { "--resume" } else { "--session-id" })
        .arg(id.to_string())
        .args([
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
        ]);
    if let Some(model) = &options.model {
        command.args(["--model", model]);
    }
    if let Some(effort) = &options.effort {
        command.args(["--effort", effort]);
    }
    let mode = if options.plan {
        Some("plan")
    } else {
        config.permission_mode.as_deref()
    };
    if let Some(mode) = mode {
        command.args(["--permission-mode", mode]);
    }
    command
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    command
}

struct Outcome {
    is_error: bool,
    aborted: bool,
}

/// The task driving one CLI process. Dropping it ends the run, so not even a panic can
/// leave a session marked as running.
struct Run {
    state: Shared,
    session: Arc<Session>,
    folder: String,
    started: Instant,
    outcome: Outcome,
    /// Text not yet sent.
    pending: String,
    last_flush: Option<Instant>,
    translator: Translator,
    /// The model and the last sent use of its context window.
    context: Option<(String, ContextUsage)>,
}

impl Run {
    async fn execute(mut self, mut command: Command, prompt: String, abort: CancellationToken) {
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                let program = command.as_std().get_program().to_string_lossy();
                self.publish(ChatEvent::Error {
                    message: format!("Cannot start {program}: {e}"),
                });
                return;
            }
        };
        tracing::info!(session = %self.session.id, folder = %self.folder, "run started");
        let group = child.id().map(|pid| pid as i32);
        match self.drive(&mut child, group, prompt, &abort).await {
            Ok(status) => {
                self.outcome.is_error |= !status.success();
                if self.outcome.aborted {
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
    }

    async fn drive(
        &mut self,
        child: &mut Child,
        group: Option<i32>,
        prompt: String,
        abort: &CancellationToken,
    ) -> io::Result<ExitStatus> {
        if let Some(run) = &mut lock(&self.session.state).active {
            run.process_group = group;
        }
        let (Some(mut stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(io::Error::other("no pipes"));
        };
        // Apart from reading, so that neither side can block the other.
        tokio::spawn(async move {
            // A CLI that quits early reports why on its own.
            let _ = stdin.write_all(prompt.as_bytes()).await;
        });
        let stderr = tokio::spawn(read_tail(stderr));
        let (sender, mut lines) = mpsc::channel(16);
        let reader = tokio::spawn(read_lines(stdout, sender));

        let mut reading = true;
        let mut status = None;
        let mut deadline: Option<Instant> = None;
        while reading || status.is_none() {
            let flush_at = self
                .last_flush
                .filter(|_| !self.pending.is_empty())
                .map(|last| last + TEXT_INTERVAL);
            let tasks_at = self.translator.next_task_due();
            tokio::select! {
                biased;
                () = abort.cancelled(), if status.is_none() && !self.outcome.aborted => {
                    self.outcome.aborted = true;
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
                    deadline = Some(Instant::now() + DRAIN);
                }
                () = at(flush_at) => self.flush(),
                () = at(tasks_at) => {
                    for event in self.translator.due_tasks() {
                        self.emit(Output::Event(event));
                    }
                }
                line = lines.recv(), if reading => match line {
                    Some(line) => {
                        for output in self.translator.line(&line) {
                            self.emit(output);
                        }
                    }
                    None => reading = false,
                },
            }
        }
        self.flush();
        let status = status.ok_or_else(|| io::Error::other("no exit status"))?;
        if self.outcome.aborted {
            // Whatever the CLI left behind; the group is gone if there is nothing.
            signal(group, libc::SIGKILL);
        }
        self.outcome.is_error = self.translator.failed();
        if !status.success() && !self.outcome.aborted && !self.translator.has_shown_error() {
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
            // Being cut short is what the user asked for.
            Output::Event(ChatEvent::Error { .. }) if self.outcome.aborted => {}
            Output::Event(event) => {
                self.flush();
                self.publish(event);
            }
            Output::Limits(info) => {
                if let Some(usage) = self.state.update_usage(&info) {
                    self.flush();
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

    fn flush(&mut self) {
        if !self.pending.is_empty() {
            let text = std::mem::take(&mut self.pending);
            self.publish(ChatEvent::TextDelta { text });
            self.last_flush = Some(Instant::now());
        }
    }

    fn publish(&self, event: ChatEvent) {
        lock(&self.session.state).publish(event);
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.flush();
        for event in self.translator.finish_tasks(self.outcome.aborted) {
            self.publish(event);
        }
        let ended = {
            let mut state = lock(&self.session.state);
            state.publish(ChatEvent::Done {
                is_error: self.outcome.is_error,
                aborted: self.outcome.aborted,
                duration_ms: self.started.elapsed().as_millis() as u64,
            });
            state.publish(ChatEvent::Status {
                state: RunState::Idle,
            });
            let ended = state.active.take();
            state.live.take_if(|live| live.receiver_count() == 0);
            ended
        };
        self.state.notify_session(&self.folder, self.session.id);
        if let Some(run) = ended {
            self.state.notify(DashboardEvent::RunFinished {
                folder: run.folder,
                session_id: self.session.id.to_string(),
                run_id: run.run_id,
                is_error: self.outcome.is_error,
                aborted: self.outcome.aborted,
            });
        }
    }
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

async fn read_tail(mut stderr: impl AsyncRead + Unpin) -> String {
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
                folder: String::new(),
                title: None,
                started_ms: 0,
                transcript: None,
                transcript_len: 0,
                process_group: None,
                abort: CancellationToken::new(),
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
