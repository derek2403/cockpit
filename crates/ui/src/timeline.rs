//! Merges paged history and live chat frames into one list of entries.
//!
//! Entries keep their identity when a finished run moves from the socket to the
//! history, so the page neither flickers nor loses expanded rows. Text and tool state
//! are signals: a text delta updates one entry and leaves the list alone.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Deref;
use std::sync::Arc;

use leptos::prelude::*;
use protocol::{
    ChatEvent, ChatFrame, ContextUsage, HistoryBody, HistoryItem, HistoryPage, LiveMessage,
    Question, QuestionOutcome, RunState, TaskInfo, TaskState, UsageSnapshot,
};
use serde_json::Value;

use crate::attachments::signature;

#[derive(Clone)]
pub struct Entry(Arc<EntryData>);

pub struct EntryData {
    pub key: u64,
    pub at_ms: Option<u64>,
    pub body: Body,
}

#[cfg(test)]
impl Entry {
    pub fn sample(key: u64, body: Body) -> Self {
        let at_ms = None;
        Self(Arc::new(EntryData { key, at_ms, body }))
    }
}

impl Deref for Entry {
    type Target = EntryData;
    fn deref(&self) -> &EntryData {
        &self.0
    }
}

pub enum Body {
    User {
        text: String,
        /// How many images are in the message itself.
        images: u32,
        /// Ids of uploaded images.
        uploads: Vec<String>,
        /// The title of the subagent that Claude passed it on to.
        to: Option<String>,
    },
    Assistant(Prose),
    Tool(ToolCall),
    /// How long Claude thought, in milliseconds. The transcript may correct it.
    Thought(ArcRwSignal<u64>),
    Notice(String),
    Error(String),
}

#[derive(Clone)]
pub struct Prose {
    pub text: ArcRwSignal<String>,
    pub streaming: ArcRwSignal<bool>,
}

#[derive(Clone)]
pub struct ToolCall {
    pub name: String,
    pub input: Arc<Value>,
    pub status: ArcRwSignal<ToolStatus>,
    /// Calls made by a subagent that this call started; only known while it runs.
    pub steps: ArcRwSignal<Vec<Step>>,
    /// The subagent, workflow or background command that this call started.
    pub task: ArcRwSignal<Option<TaskInfo>>,
    pub times: ArcRwSignal<Times>,
}

/// When a call started and ended, as far as known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Times {
    pub started_ms: Option<u64>,
    pub ended_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    Running,
    Ok,
    Error,
    /// The transcript has no result, for example after an abort.
    Unknown,
}

impl ToolCall {
    /// Tracks the status.
    pub fn state(&self) -> ToolState {
        self.status.with(|status| match status {
            ToolStatus::Running => ToolState::Running,
            ToolStatus::Finished(outcome) if outcome.is_error => ToolState::Error,
            ToolStatus::Finished(_) => ToolState::Ok,
            ToolStatus::Unknown => ToolState::Unknown,
        })
    }

    /// How many lines the result has, once there is one.
    pub fn output_lines(&self) -> Option<usize> {
        self.status.with(|status| match status {
            ToolStatus::Finished(outcome) => Some(outcome.lines),
            _ => None,
        })
    }

    /// How long the call took, or has been running. Asks for the time, and so follows
    /// the clock, only while it runs.
    pub fn elapsed(&self, now: impl FnOnce() -> u64) -> Option<u64> {
        let Times {
            started_ms,
            ended_ms,
        } = self.times.get();
        let started = started_ms?;
        let until = match ended_ms {
            Some(ended) => ended,
            None if self.state() == ToolState::Running => now(),
            None => return None,
        };
        Some(until.saturating_sub(started))
    }
}

#[derive(Clone, PartialEq)]
pub enum ToolStatus {
    Running,
    Finished(Arc<Outcome>),
    /// The transcript has no result, for example after an abort.
    Unknown,
}

#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub pictures: Vec<String>,
    pub content: String,
    pub is_error: bool,
    pub truncated: bool,
    /// Lines of `content`, without empty ones at the end.
    pub lines: usize,
}

impl Outcome {
    fn new(content: String, pictures: Vec<String>, is_error: bool, truncated: bool) -> Self {
        Self {
            pictures,
            lines: content.trim_end().lines().count(),
            content,
            is_error,
            truncated,
        }
    }
}

#[derive(Clone)]
pub struct Step {
    pub id: String,
    pub name: String,
    pub input: Arc<Value>,
    pub is_error: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finished {
    pub limited: bool,
    pub is_error: bool,
    pub aborted: bool,
    pub duration_ms: u64,
}

fn usage_limit(error: &str) -> bool {
    let error = error.to_lowercase().replace('’', "'");
    [
        "usage limit",
        "you've hit your limit",
        "you've hit your session limit",
        "you've hit your weekly limit",
        "claude ai usage limit",
        "limit reached · resets",
        "out of extra usage",
    ]
    .iter()
    .any(|s| error.contains(s))
}

#[test]
fn only_usage_failures_offer_to_continue() {
    assert!(usage_limit("The Codex usage limit has been reached."));
    assert!(usage_limit("You’ve hit your session limit · resets soon"));
    assert!(!usage_limit("Context limit exceeded"));
    assert!(!usage_limit("Too many requests"));
}

/// What the caller has to react to after feeding the timeline.
#[derive(Debug, Default, PartialEq)]
pub struct Changes {
    /// Entries were added, removed or replaced.
    pub structure: bool,
    /// [`Timeline::tasks`], [`Timeline::replied`] or [`Timeline::context`] differ from before.
    pub tasks: bool,
    pub replied: bool,
    pub context: bool,
    /// Prompts that are now known to have reached the daemon.
    pub prompts: Vec<String>,
    /// The same for messages said during a run; each is reported once.
    pub messages: Vec<LiveMessage>,
    /// [`Timeline::waiting`] differs from before.
    pub waiting: bool,
    /// Messages that the run ended without reading.
    pub unread: Vec<LiveMessage>,
    /// The ids of messages that were taken back, and of those that Claude has read.
    pub withdrawn: Vec<String>,
    pub read: Vec<String>,
    /// Messages that stay as they are: the id and why.
    pub unchanged: Vec<(String, String)>,
    /// [`Timeline::questions`] differs from before.
    pub questions: bool,
    /// Questions that were on screen and are closed now. The end of a run is not reported.
    pub closed: Vec<(String, QuestionOutcome)>,
    /// Answers that did not count: the id of the question and why.
    pub refused: Vec<(String, String)>,
    /// Errors outside any run: the prompt was not accepted.
    pub rejections: Vec<String>,
    pub finished: Option<Finished>,
    pub usage: Option<UsageSnapshot>,
}

struct Slot {
    id: String,
    /// `None` for tool results, which show inside the call they belong to.
    entry: Option<Entry>,
}

struct Live {
    run: u64,
    entry: Entry,
    /// The id, if it is a message said during the run.
    message: Option<String>,
}

fn message_body(message: LiveMessage) -> Body {
    let to = message.to.map(|_| {
        let title = message.to_title.filter(|title| !title.is_empty());
        title.unwrap_or_else(|| "a subagent".into())
    });
    Body::User {
        text: message.text,
        images: 0,
        uploads: message.images,
        to,
    }
}

/// Takes the entry that the transcript has reached.
fn take_retired(retired: &mut VecDeque<Live>, at: usize) -> Entry {
    let mut skipped = retired.split_off(at);
    std::mem::swap(retired, &mut skipped);
    let entry = retired.pop_front().expect("within the list").entry;
    // The transcript has moved past thoughts that it does not mention.
    skipped.retain(|live| !matches!(live.entry.body, Body::Thought(_)));
    skipped.append(retired);
    *retired = skipped;
    entry
}

struct Task {
    info: TaskInfo,
    /// The run that last reported on it over the socket; `None` if the transcript did.
    run: Option<u64>,
}

fn is_over(task: &TaskInfo) -> bool {
    matches!(
        task.state,
        TaskState::Completed | TaskState::Failed | TaskState::Stopped
    )
}

/// `newer` with what only `older` knows. The state is taken as a whole from `newer`.
fn fill_in(mut newer: TaskInfo, older: &TaskInfo) -> TaskInfo {
    fn earliest(a: Option<u64>, b: Option<u64>) -> Option<u64> {
        a.into_iter().chain(b).min()
    }
    if newer.title.is_empty() {
        newer.title.clone_from(&older.title);
    }
    newer.agent_type = newer.agent_type.or_else(|| older.agent_type.clone());
    newer.model = newer.model.or_else(|| older.model.clone());
    newer.background |= older.background;
    // One that was started again counts from its latest start.
    if !is_restart(&newer, older) {
        newer.tool_count = newer.tool_count.max(older.tool_count);
        newer.started_at_ms = earliest(newer.started_at_ms, older.started_at_ms);
        if is_over(&newer) {
            newer.ended_at_ms = newer.ended_at_ms.or(older.ended_at_ms);
        }
    }
    newer
}

/// Whether `task` started after `other` had ended.
fn is_restart(task: &TaskInfo, other: &TaskInfo) -> bool {
    task.started_at_ms
        .zip(other.ended_at_ms)
        .is_some_and(|(start, end)| is_over(other) && start > end)
}

/// Joins two reports from the transcript, `late` being the one read later. A task that
/// is over stays over, unless it verifiably started again.
fn join(known: &TaskInfo, late: TaskInfo) -> TaskInfo {
    let known_wins = match (is_over(known), is_over(&late)) {
        (true, false) => !is_restart(&late, known),
        (false, true) => is_restart(known, &late),
        _ => false,
    };
    if known_wins {
        fill_in(known.clone(), &late)
    } else {
        fill_in(late, known)
    }
}

#[derive(Clone, Copy)]
struct CutShort {
    run: u64,
    aborted: bool,
}

impl CutShort {
    /// Whether an entry stays although the transcript does not have it. A stopped run
    /// keeps all the reader saw; a failed one its prompt, as the failure is reported
    /// in the transcript's own words.
    fn keeps(self, live: &Live) -> bool {
        self.run == live.run && (self.aborted || matches!(live.entry.body, Body::User { .. }))
    }
}

#[derive(Default)]
pub struct Timeline {
    history: Vec<Slot>,
    live: Vec<Live>,
    loaded: bool,
    prev_cursor: Option<u64>,

    /// Frames wait here between connecting and the history response.
    buffer: Option<Vec<ChatFrame>>,
    completed_run: Option<u64>,
    last_applied: Option<(u64, u64)>,
    /// Lowest and highest run id seen on the current connection.
    connection_runs: Option<(u64, u64)>,
    running: bool,
    /// The last run seen to end early. The transcript may lack what it showed.
    cut_short: Option<CutShort>,

    open_text: Option<Prose>,
    tools: HashMap<String, ToolCall>,
    /// Results whose call is on a page that has not been loaded yet.
    orphans: HashMap<String, (Arc<Outcome>, Option<u64>)>,
    /// Subagent call id to the top-level call that shows it.
    step_owner: HashMap<String, ToolCall>,
    /// In the order they started.
    tasks: Vec<Task>,
    /// The model in use, and the run that said so if it came over the socket. A run names
    /// it before it has an answer.
    model: Option<(String, Option<u64>)>,
    /// The same for the model that wrote the last reply.
    replied: Option<(String, Option<u64>)>,
    /// The same for how full the context is.
    context: Option<(ContextUsage, Option<u64>)>,
    /// Messages that Claude has not read yet.
    waiting: Vec<LiveMessage>,
    can_change: bool,
    /// What Claude waits for, the oldest first.
    questions: Vec<Question>,
    /// Ids of all messages seen so far, read or not.
    messages: HashSet<String>,
    next_key: u64,
}

impl Timeline {
    pub fn entries(&self) -> Vec<Entry> {
        let history = self.history.iter().filter_map(|slot| slot.entry.as_ref());
        history
            .chain(self.live.iter().map(|live| &live.entry))
            .cloned()
            .collect()
    }

    pub fn running(&self) -> bool {
        self.running
    }

    pub fn tasks(&self) -> Vec<TaskInfo> {
        self.tasks.iter().map(|task| task.info.clone()).collect()
    }

    /// The model that wrote the last reply.
    pub fn replied(&self) -> Option<String> {
        self.replied.as_ref().map(|(model, _)| model.clone())
    }

    pub fn context(&self) -> Option<ContextUsage> {
        self.context.map(|(context, _)| context)
    }

    pub fn waiting(&self) -> Vec<LiveMessage> {
        self.waiting.clone()
    }

    /// Whether the daemon can take back what waits.
    pub fn can_change(&self) -> bool {
        self.can_change
    }

    pub fn questions(&self) -> Vec<Question> {
        self.questions.clone()
    }

    fn asked(&mut self, question: Question, changes: &mut Changes) {
        if self.questions.iter().all(|known| known.id != question.id) {
            self.questions.push(question);
            changes.questions = true;
        }
    }

    fn answered(&mut self, id: String, outcome: QuestionOutcome, changes: &mut Changes) {
        let before = self.questions.len();
        self.questions.retain(|question| question.id != id);
        if self.questions.len() != before {
            changes.questions = true;
            changes.closed.push((id, outcome));
        }
    }

    /// Reports a message that was not known before.
    fn arrived(&mut self, message: &LiveMessage, changes: &mut Changes) {
        let is_new = self.messages.insert(message.id.clone());
        // One that is to be read at once gets another id.
        let known = message.was.as_ref();
        if is_new && !known.is_some_and(|was| self.messages.contains(was)) {
            changes.messages.push(message.clone());
        }
    }

    fn read(&mut self, message: &LiveMessage, changes: &mut Changes) {
        changes.read.push(message.id.clone());
        let before = self.waiting.len();
        self.waiting.retain(|waiting| waiting.id != message.id);
        changes.waiting |= self.waiting.len() != before;
    }

    fn set_model(&mut self, model: String, run: Option<u64>, changes: &mut Changes) {
        if self.model.as_ref().map(|(known, _)| known) != Some(&model) {
            // Another model has another window.
            if self.model.is_some()
                && let Some((context, _)) = &mut self.context
                && context.window_tokens.take().is_some()
            {
                changes.context = true;
            }
        }
        self.model = Some((model, run));
    }

    fn set_replied(&mut self, model: String, run: Option<u64>, changes: &mut Changes) {
        changes.replied |= self.replied.as_ref().map(|(known, _)| known) != Some(&model);
        self.replied = Some((model, run));
    }

    /// The size of the window may be missing until a run ends; it stays what it was.
    fn set_context(&mut self, mut new: ContextUsage, run: Option<u64>, changes: &mut Changes) {
        let known = self.context();
        new.window_tokens = new
            .window_tokens
            .or(known.and_then(|known| known.window_tokens));
        changes.context |= known != Some(new);
        self.context = Some((new, run));
    }

    /// Whether a page that ends with the last completed run cannot contain this run: it
    /// is newer and known to this connection. Anything older was finished while
    /// disconnected, or by a daemon that has since restarted.
    fn is_ahead(&self, run: u64) -> bool {
        let low = self.connection_runs.map(|(low, _)| low);
        Some(run) > self.completed_run && low.is_some_and(|low| run >= low)
    }

    pub fn key_for(&self, id: &str) -> Option<u64> {
        self.history
            .iter()
            .find(|s| s.id == id)?
            .entry
            .as_ref()
            .map(|entry| entry.key)
    }

    pub fn id_for(&self, key: u64) -> Option<String> {
        self.history
            .iter()
            .find(|s| s.entry.as_ref().is_some_and(|entry| entry.key == key))
            .map(|s| s.id.clone())
    }

    pub fn prev_cursor(&self) -> Option<u64> {
        self.prev_cursor
    }

    /// A socket (re)connected: hold its frames until [`Self::merge_tail`].
    pub fn connected(&mut self) {
        self.buffer = Some(Vec::new());
        self.connection_runs = None;
    }

    /// `now_ms` dates what the frame reports. Frames that have to wait may be a replay of
    /// something older, so they get no date.
    pub fn receive(&mut self, frame: ChatFrame, now_ms: Option<u64>) -> Changes {
        let mut changes = Changes::default();
        if frame.run_id != 0 {
            let run = frame.run_id;
            let (low, high) = self.connection_runs.unwrap_or((run, run));
            self.connection_runs = Some((low.min(run), high.max(run)));
        }
        match &mut self.buffer {
            Some(buffer) => buffer.push(frame),
            None => self.apply(frame, now_ms, &mut changes),
        }
        changes
    }

    /// Applies what is buffered although history could not be loaded.
    pub fn release(&mut self) -> Changes {
        let mut changes = Changes::default();
        for frame in self.buffer.take().unwrap_or_default() {
            self.apply(frame, None, &mut changes);
        }
        changes
    }

    /// Takes the newest history page, on first load, after reconnecting and when the
    /// transcript changed on disk.
    pub fn merge_tail(&mut self, page: HistoryPage) -> Changes {
        let mut changes = Changes {
            structure: true,
            ..Changes::default()
        };
        self.completed_run = self.completed_run.max(page.completed_run_id);
        let completed = self.completed_run;

        // Live output stays only if this page cannot contain it.
        let newest = self.live.last().map(|live| live.run);
        let mut retired = VecDeque::new();
        let mut kept = Vec::new();
        for live in std::mem::take(&mut self.live) {
            if self.is_ahead(live.run) {
                kept.push(live);
            } else {
                retired.push_back(live);
            }
        }
        self.live = kept;

        let overlap = page
            .items
            .first()
            .and_then(|first| self.history.iter().position(|slot| slot.id == first.id));
        let mut known = std::mem::take(&mut self.history);
        let tail = known.split_off(overlap.unwrap_or(0));
        if overlap.is_some() {
            self.history = known;
        } else {
            self.prev_cursor = page.prev_cursor;
        }
        if let Some(model) = page.model {
            if !matches!(self.replied, Some((_, Some(run))) if self.is_ahead(run)) {
                self.set_replied(model.clone(), None, &mut changes);
            }
            if !matches!(self.model, Some((_, Some(run))) if self.is_ahead(run)) {
                self.set_model(model, None, &mut changes);
            }
        }
        if let Some(context) = page.context
            && !matches!(self.context, Some((_, Some(run))) if self.is_ahead(run))
        {
            self.set_context(context, None, &mut changes);
        }

        let mut reusable: HashMap<String, Slot> = tail
            .into_iter()
            .map(|slot| (slot.id.clone(), slot))
            .collect();
        for item in page.items {
            // Its state may differ although the record is known.
            if let HistoryBody::Task { task } = &item.body {
                changes.tasks |= self.recorded(task.clone());
            }
            if let HistoryBody::LiveMessage { message } = &item.body {
                self.arrived(message, &mut changes);
                self.read(message, &mut changes);
            }
            let slot = match reusable.remove(&item.id) {
                Some(slot) => slot,
                None => {
                    if let (true, HistoryBody::User { text, images, .. }) =
                        (self.loaded, &item.body)
                    {
                        changes.prompts.push(signature(text, images));
                    }
                    self.slot(item, &mut retired)
                }
            };
            self.history.push(slot);
        }
        self.loaded = true;

        // The latest run keeps what the transcript does not have.
        let mut unrecorded: Vec<Live> = retired
            .into_iter()
            .filter(|live| newest == Some(live.run))
            .filter(|live| {
                matches!(live.entry.body, Body::Error(_))
                    || self.cut_short.is_some_and(|cut| cut.keeps(live))
            })
            .collect();
        unrecorded.append(&mut self.live);
        self.live = unrecorded;

        if self
            .connection_runs
            .is_some_and(|(_, high)| completed >= Some(high))
        {
            self.stop(&mut changes);
        }
        for frame in self.buffer.take().unwrap_or_default() {
            self.apply(frame, None, &mut changes);
        }
        changes
    }

    /// Adds the page before `cursor`, unless the list has moved on since it was requested.
    pub fn prepend(&mut self, cursor: u64, page: HistoryPage) -> Changes {
        let mut changes = Changes::default();
        if self.prev_cursor != Some(cursor) {
            return changes;
        }
        changes.structure = true;
        self.prev_cursor = page.prev_cursor;
        let known: HashSet<String> = self.history.iter().map(|slot| slot.id.clone()).collect();
        let mut older = Vec::with_capacity(page.items.len());
        let mut reports = Vec::new();
        for item in page.items {
            if known.contains(&item.id) {
                continue;
            }
            if let HistoryBody::Task { task } = &item.body {
                reports.push(task.clone());
            }
            older.push(self.slot(item, &mut VecDeque::new()));
        }
        self.history.splice(0..0, older);
        changes.tasks = self.recorded_earlier(reports);
        changes
    }

    /// Takes a report from the newest page, which is later than what is known, except
    /// for tasks of a run that the page does not contain.
    fn recorded(&mut self, task: TaskInfo) -> bool {
        let Some(at) = self.tasks.iter().position(|t| t.info.key == task.key) else {
            return self.put_task(None, task, None);
        };
        let known = &self.tasks[at];
        let (info, run) = match known.run {
            Some(run) if self.is_ahead(run) => (fill_in(known.info.clone(), &task), known.run),
            _ => (join(&known.info, task), None),
        };
        self.put_task(Some(at), info, run)
    }

    /// Takes the reports of a page that precedes all known ones.
    fn recorded_earlier(&mut self, reports: Vec<TaskInfo>) -> bool {
        let mut page: Vec<TaskInfo> = Vec::new();
        for task in reports {
            match page.iter_mut().find(|known| known.key == task.key) {
                Some(known) => *known = join(known, task),
                None => page.push(task),
            }
        }
        let mut changed = false;
        for task in page {
            let at = self.tasks.iter().position(|t| t.info.key == task.key);
            let (info, run) = match at.map(|at| &self.tasks[at]) {
                Some(known) if known.run.is_some() => {
                    (fill_in(known.info.clone(), &task), known.run)
                }
                Some(known) => (join(&task, known.info.clone()), None),
                None => (task, None),
            };
            changed |= self.put_task(at, info, run);
        }
        changed
    }

    /// Stores a task, shows it in the row that started it and keeps the order.
    fn put_task(&mut self, at: Option<usize>, info: TaskInfo, run: Option<u64>) -> bool {
        if let Some(at) = at {
            let known = &mut self.tasks[at];
            known.run = run;
            if known.info == info {
                return false;
            }
            known.info = info.clone();
        } else {
            self.tasks.push(Task {
                info: info.clone(),
                run,
            });
        }
        // Stable, so that tasks without a time stay where they were reported.
        self.tasks.sort_by_key(|task| {
            let TaskInfo {
                started_at_ms,
                ended_at_ms,
                ..
            } = task.info;
            started_at_ms.or(ended_at_ms).unwrap_or(u64::MAX)
        });
        if let Some(call) = self.tools.get(&info.key) {
            call.task.set(Some(info));
        }
        true
    }

    fn slot(&mut self, item: HistoryItem, retired: &mut VecDeque<Live>) -> Slot {
        let HistoryItem {
            id,
            timestamp_ms,
            body,
        } = item;
        let body = match body {
            HistoryBody::ToolResult {
                pictures,
                tool_use_id,
                content,
                is_error,
                truncated,
            } => {
                let outcome = Outcome::new(content, pictures, is_error, truncated);
                self.settle(tool_use_id, outcome, timestamp_ms);
                return Slot { id, entry: None };
            }
            // Taken by the caller, who knows how recent it is.
            HistoryBody::Task { .. } => return Slot { id, entry: None },
            HistoryBody::LiveMessage { message } => {
                return self.said(id, timestamp_ms, message, retired);
            }
            body => body,
        };
        let same = |live: &Live| match (&live.entry.body, &body) {
            (
                Body::User {
                    text: a,
                    uploads: x,
                    ..
                },
                HistoryBody::User {
                    text: b, images: y, ..
                },
            ) => a.trim() == b.trim() && x == y,
            (Body::Notice(a), HistoryBody::Notice { text: b }) => a.trim() == b.trim(),
            (Body::Assistant(prose), HistoryBody::Assistant { text }) => {
                let cut_short = self.cut_short.is_some_and(|cut| cut.run == live.run);
                prose.text.with_untracked(|shown| {
                    let (shown, text) = (shown.trim(), text.trim());
                    shown == text
                        || cut_short && (text.starts_with(shown) || shown.starts_with(text))
                })
            }
            (Body::Tool(call), HistoryBody::ToolUse { tool_use_id, .. }) => self
                .tools
                .get(tool_use_id)
                .is_some_and(|known| Arc::ptr_eq(&known.input, &call.input)),
            // Measured in different places, the durations differ a little.
            (Body::Thought(_), HistoryBody::Thought { .. }) => true,
            _ => false,
        };
        if let Some(at) = retired.iter().position(same) {
            let entry = take_retired(retired, at);
            match (&entry.body, body) {
                (Body::Assistant(prose), HistoryBody::Assistant { text }) => {
                    if prose
                        .text
                        .with_untracked(|shown| shown.trim() != text.trim())
                    {
                        prose.text.set(text);
                    }
                    prose.finish();
                }
                (Body::Thought(shown), HistoryBody::Thought { duration_ms }) => {
                    if shown.get_untracked() != duration_ms {
                        shown.set(duration_ms);
                    }
                }
                (Body::Tool(call), _) if timestamp_ms.is_some() => {
                    // The transcript's own times, also for the end that follows.
                    call.times.set(Times {
                        started_ms: timestamp_ms,
                        ended_ms: None,
                    });
                }
                _ => {}
            }
            return Slot {
                id,
                entry: Some(entry),
            };
        }
        let body = match body {
            HistoryBody::User {
                text,
                image_count,
                images,
            } => Body::User {
                text,
                images: image_count,
                uploads: images,
                to: None,
            },
            HistoryBody::Assistant { text } => Body::Assistant(Prose::new(text, false)),
            HistoryBody::ToolUse {
                tool_use_id,
                name,
                input,
            } => {
                let status = ToolStatus::Unknown;
                Body::Tool(self.call(tool_use_id, name, input, status, timestamp_ms))
            }
            HistoryBody::Thought { duration_ms } => Body::Thought(ArcRwSignal::new(duration_ms)),
            HistoryBody::Notice { text } => Body::Notice(text),
            HistoryBody::ToolResult { .. }
            | HistoryBody::Task { .. }
            | HistoryBody::LiveMessage { .. } => {
                unreachable!("handled above")
            }
        };
        let entry = self.entry(timestamp_ms, body);
        Slot {
            id,
            entry: Some(entry),
        }
    }

    /// A message from the transcript, which may be on screen from the run already.
    fn said(
        &mut self,
        id: String,
        at_ms: Option<u64>,
        message: LiveMessage,
        retired: &mut VecDeque<Live>,
    ) -> Slot {
        let shown = retired
            .iter()
            .position(|live| live.message.as_ref() == Some(&message.id));
        let entry = match shown {
            Some(at) => take_retired(retired, at),
            None => self.entry(at_ms, message_body(message)),
        };
        Slot {
            id,
            entry: Some(entry),
        }
    }

    fn entry(&mut self, at_ms: Option<u64>, body: Body) -> Entry {
        self.next_key += 1;
        Entry(Arc::new(EntryData {
            key: self.next_key,
            at_ms,
            body,
        }))
    }

    fn call(
        &mut self,
        id: String,
        name: String,
        input: Value,
        status: ToolStatus,
        started_ms: Option<u64>,
    ) -> ToolCall {
        let (status, ended_ms) = match self.orphans.remove(&id) {
            Some((outcome, at_ms)) => (ToolStatus::Finished(outcome), at_ms),
            None => (status, None),
        };
        let task = self.tasks.iter().find(|task| task.info.key == id);
        let call = ToolCall {
            name,
            input: Arc::new(input),
            status: ArcRwSignal::new(status),
            steps: ArcRwSignal::new(Vec::new()),
            task: ArcRwSignal::new(task.map(|task| task.info.clone())),
            times: ArcRwSignal::new(Times {
                started_ms,
                ended_ms,
            }),
        };
        self.tools.insert(id, call.clone());
        call
    }

    fn settle(&mut self, id: String, outcome: Outcome, at_ms: Option<u64>) {
        match self.tools.get(&id) {
            Some(call) => {
                if !matches!(call.status.get_untracked(), ToolStatus::Finished(_)) {
                    call.status.set(ToolStatus::Finished(Arc::new(outcome)));
                }
                if at_ms.is_some() && call.times.with_untracked(|times| times.ended_ms != at_ms) {
                    call.times.update(|times| times.ended_ms = at_ms);
                }
            }
            None => {
                self.orphans.insert(id, (Arc::new(outcome), at_ms));
            }
        }
    }

    fn apply(&mut self, frame: ChatFrame, now_ms: Option<u64>, changes: &mut Changes) {
        let ChatFrame { run_id, seq, event } = frame;
        if run_id == 0 {
            match event {
                ChatEvent::Status { state } => match state {
                    RunState::Running => self.running = true,
                    RunState::Idle => self.stop(changes),
                },
                ChatEvent::Error { message } => changes.rejections.push(message),
                ChatEvent::AnswerRefused { id, message } => changes.refused.push((id, message)),
                ChatEvent::ChangeRefused { id, message } => changes.unchanged.push((id, message)),
                ChatEvent::Question { question } => self.asked(question, changes),
                ChatEvent::QuestionClosed { id, outcome } => self.answered(id, outcome, changes),
                ChatEvent::UsageUpdate { usage } => changes.usage = Some(usage),
                ChatEvent::Notice { text } => {
                    let run = self.live.last().map_or(0, |live| live.run);
                    self.push(run, Body::Notice(text), changes);
                }
                _ => {}
            }
            return;
        }
        if let ChatEvent::UserMessage { text, images } = &event {
            changes.prompts.push(signature(text, images));
        }
        match &event {
            ChatEvent::Waiting { messages, .. } => {
                for message in messages {
                    self.arrived(message, changes);
                }
            }
            ChatEvent::LiveMessage { message } => self.arrived(message, changes),
            _ => {}
        }
        if Some(run_id) <= self.completed_run || Some((run_id, seq)) <= self.last_applied {
            return;
        }
        self.last_applied = Some((run_id, seq));

        match event {
            ChatEvent::Status {
                state: RunState::Running,
            } => {
                self.running = true;
                // Left from a run that ended out of sight.
                self.drop_questions(changes);
            }
            ChatEvent::Status {
                state: RunState::Idle,
            } => self.stop(changes),
            ChatEvent::UserMessage { text, images } => self.push(
                run_id,
                Body::User {
                    text,
                    images: 0,
                    uploads: images,
                    to: None,
                },
                changes,
            ),
            ChatEvent::TextStart => self.close_text(),
            ChatEvent::TextDelta { text } => match &self.open_text {
                Some(prose) => prose.text.update(|t| t.push_str(&text)),
                None => {
                    let prose = Prose::new(text, true);
                    self.open_text = Some(prose.clone());
                    self.push(run_id, Body::Assistant(prose), changes);
                }
            },
            ChatEvent::ToolUse {
                id,
                name,
                input,
                parent_tool_use_id,
            } => {
                let owner = parent_tool_use_id
                    .and_then(|parent| {
                        self.step_owner
                            .get(&parent)
                            .or_else(|| self.tools.get(&parent))
                    })
                    .cloned();
                if let Some(owner) = owner {
                    let step = Step {
                        id: id.clone(),
                        name,
                        input: Arc::new(input),
                        is_error: None,
                    };
                    owner.steps.update(|steps| steps.push(step));
                    self.step_owner.insert(id, owner);
                } else if !self.tools.contains_key(&id) {
                    self.close_text();
                    let call = self.call(id, name, input, ToolStatus::Running, now_ms);
                    self.push(run_id, Body::Tool(call), changes);
                }
            }
            ChatEvent::ToolResult {
                pictures,
                tool_use_id,
                content,
                is_error,
                truncated,
                ..
            } => {
                if let Some(owner) = self.step_owner.get(&tool_use_id) {
                    owner.steps.update(|steps| {
                        if let Some(step) = steps.iter_mut().find(|step| step.id == tool_use_id) {
                            step.is_error = Some(is_error);
                        }
                    });
                } else {
                    let outcome = Outcome::new(content, pictures, is_error, truncated);
                    self.settle(tool_use_id, outcome, now_ms);
                }
            }
            // See `status`.
            ChatEvent::Activity { .. } => {}
            ChatEvent::Model { model } => self.set_model(model, Some(run_id), changes),
            ChatEvent::Context { context } => {
                // Sent once a request has been answered.
                if let Some((model, Some(run))) = &self.model
                    && *run == run_id
                {
                    self.set_replied(model.clone(), Some(run_id), changes);
                }
                self.set_context(context, Some(run_id), changes);
            }
            ChatEvent::Thought { duration_ms } => {
                self.close_text();
                let thought = Body::Thought(ArcRwSignal::new(duration_ms));
                self.push(run_id, thought, changes);
            }
            ChatEvent::Task { task } => {
                // Frames arrive in order, so this is the current state.
                let at = self.tasks.iter().position(|t| t.info.key == task.key);
                let info = match at {
                    Some(at) => fill_in(task, &self.tasks[at].info),
                    None => task,
                };
                changes.tasks |= self.put_task(at, info, Some(run_id));
            }
            ChatEvent::UsageUpdate { usage } => changes.usage = Some(usage),
            ChatEvent::Waiting {
                messages,
                can_change,
            } => {
                changes.waiting |= self.waiting != messages;
                self.waiting = messages;
                self.can_change = can_change;
            }
            ChatEvent::Withdrawn { id } => {
                let before = self.waiting.len();
                self.waiting.retain(|waiting| waiting.id != id);
                changes.waiting |= self.waiting.len() != before;
                changes.withdrawn.push(id);
            }
            ChatEvent::ChangeRefused { .. } => {}
            ChatEvent::LiveMessage { message } => {
                self.read(&message, changes);
                let id = message.id.clone();
                self.push(run_id, message_body(message), changes);
                if let Some(live) = self.live.last_mut() {
                    live.message = Some(id);
                }
            }
            // Not part of the conversation.
            ChatEvent::Working { .. } => {}
            ChatEvent::Question { question } => self.asked(question, changes),
            ChatEvent::QuestionClosed { id, outcome } => self.answered(id, outcome, changes),
            // Never part of a run.
            ChatEvent::AnswerRefused { .. } => {}
            ChatEvent::Notice { text } => self.push(run_id, Body::Notice(text), changes),
            ChatEvent::Error { message } => {
                self.close_text();
                self.push(run_id, Body::Error(message), changes);
            }
            ChatEvent::Done {
                is_error,
                aborted,
                duration_ms,
            } => {
                self.settle_run(changes);
                if is_error || aborted {
                    self.cut_short = Some(CutShort {
                        run: run_id,
                        aborted,
                    });
                }
                let limited = is_error && !aborted && self.live.iter().rev().take_while(|live|live.run==run_id)
                    .any(|live|matches!(&live.entry.body, Body::Error(error) if usage_limit(error)));
                changes.finished = Some(Finished {
                    limited,
                    is_error,
                    aborted,
                    duration_ms,
                });
            }
        }
    }

    fn push(&mut self, run: u64, body: Body, changes: &mut Changes) {
        let entry = self.entry(None, body);
        self.live.push(Live {
            run,
            entry,
            message: None,
        });
        changes.structure = true;
    }

    fn close_text(&mut self) {
        if let Some(prose) = self.open_text.take() {
            prose.finish();
        }
    }

    fn stop(&mut self, changes: &mut Changes) {
        self.running = false;
        self.settle_run(changes);
        self.drop_questions(changes);
        changes.waiting |= !self.waiting.is_empty();
        changes.unread.append(&mut self.waiting);
    }

    fn drop_questions(&mut self, changes: &mut Changes) {
        changes.questions |= !self.questions.is_empty();
        self.questions.clear();
    }

    /// No more output is coming: nothing may keep looking busy.
    fn settle_run(&mut self, changes: &mut Changes) {
        self.close_text();
        for call in self.tools.values() {
            if matches!(call.status.get_untracked(), ToolStatus::Running) {
                call.status.set(ToolStatus::Unknown);
            }
        }
        // The daemon reports how they ended; this is for when that did not arrive.
        for at in 0..self.tasks.len() {
            let Task { info, run } = &self.tasks[at];
            if run.is_some() && info.state == TaskState::Running {
                let (mut info, run) = (info.clone(), *run);
                info.state = TaskState::Unknown;
                info.activity = None;
                changes.tasks |= self.put_task(Some(at), info, run);
            }
        }
    }
}

impl Prose {
    fn new(text: String, streaming: bool) -> Self {
        Self {
            text: ArcRwSignal::new(text),
            streaming: ArcRwSignal::new(streaming),
        }
    }

    fn finish(&self) {
        if self.streaming.get_untracked() {
            self.streaming.set(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame(run_id: u64, seq: u64, event: ChatEvent) -> ChatFrame {
        ChatFrame { run_id, seq, event }
    }
    fn status(state: RunState) -> ChatEvent {
        ChatEvent::Status { state }
    }
    fn delta(text: &str) -> ChatEvent {
        ChatEvent::TextDelta { text: text.into() }
    }
    fn prompt(text: &str) -> ChatEvent {
        ChatEvent::UserMessage {
            text: text.into(),
            images: vec![],
        }
    }
    fn tool(id: &str, parent: Option<&str>) -> ChatEvent {
        ChatEvent::ToolUse {
            id: id.into(),
            name: "Bash".into(),
            input: json!({"command": id}),
            parent_tool_use_id: parent.map(Into::into),
        }
    }
    fn result(id: &str) -> ChatEvent {
        ChatEvent::ToolResult {
            pictures: vec![],
            tool_use_id: id.into(),
            content: "out".into(),
            is_error: false,
            truncated: false,
            parent_tool_use_id: None,
        }
    }
    const DONE: ChatEvent = ChatEvent::Done {
        is_error: false,
        aborted: false,
        duration_ms: 5,
    };

    fn item(id: &str, body: HistoryBody) -> HistoryItem {
        HistoryItem {
            id: id.into(),
            timestamp_ms: None,
            body,
        }
    }
    fn user(id: &str) -> HistoryItem {
        item(
            id,
            HistoryBody::User {
                text: id.into(),
                image_count: 0,
                images: vec![],
            },
        )
    }
    fn said(id: &str, text: &str) -> HistoryItem {
        item(id, HistoryBody::Assistant { text: text.into() })
    }
    fn used(id: &str, tool: &str) -> HistoryItem {
        let input = json!({"command": tool});
        item(
            id,
            HistoryBody::ToolUse {
                tool_use_id: tool.into(),
                name: "Bash".into(),
                input,
            },
        )
    }
    fn returned(id: &str, tool: &str) -> HistoryItem {
        let (content, is_error, truncated) = ("disk".into(), false, false);
        item(
            id,
            HistoryBody::ToolResult {
                pictures: vec![],
                tool_use_id: tool.into(),
                content,
                is_error,
                truncated,
            },
        )
    }
    fn page(
        items: Vec<HistoryItem>,
        prev_cursor: Option<u64>,
        completed_run_id: Option<u64>,
    ) -> HistoryPage {
        HistoryPage {
            agent: Default::default(),
            session_id: "s".into(),
            items,
            prev_cursor,
            completed_run_id,
            model: None,
            context: None,
        }
    }

    fn show(t: &Timeline) -> String {
        let entry = |e: &Entry| match &e.body {
            Body::User { text, to, .. } => match to {
                Some(to) => format!("U>{to}:{text}"),
                None => format!("U:{text}"),
            },
            Body::Assistant(p) => {
                format!(
                    "A:{}{}",
                    p.text.get_untracked(),
                    if p.streaming.get_untracked() { "~" } else { "" }
                )
            }
            Body::Tool(c) => match c.status.get_untracked() {
                ToolStatus::Running => "T:run".into(),
                ToolStatus::Unknown => "T:?".into(),
                ToolStatus::Finished(o) => format!("T:{}", o.content),
            },
            Body::Thought(ms) => format!("H:{}", ms.get_untracked()),
            Body::Notice(n) => format!("N:{n}"),
            Body::Error(e) => format!("E:{e}"),
        };
        t.entries().iter().map(entry).collect::<Vec<_>>().join(" ")
    }
    fn keys(t: &Timeline) -> Vec<u64> {
        t.entries().iter().map(|e| e.key).collect()
    }
    fn feed(t: &mut Timeline, run: u64, events: Vec<ChatEvent>) {
        for (seq, event) in events.into_iter().enumerate() {
            t.receive(frame(run, seq as u64 + 1, event), None);
        }
    }
    fn idle_with(items: Vec<HistoryItem>) -> Timeline {
        let mut t = Timeline::default();
        t.connected();
        t.receive(frame(0, 0, status(RunState::Idle)), None);
        t.merge_tail(page(items, None, None));
        t
    }

    fn message(id: &str, text: &str) -> LiveMessage {
        LiveMessage {
            id: id.into(),
            text: text.into(),
            images: vec![],
            to: None,
            to_title: None,
            was: None,
        }
    }
    fn waiting(messages: &[LiveMessage]) -> ChatEvent {
        ChatEvent::Waiting {
            messages: messages.to_vec(),
            can_change: true,
        }
    }
    fn read(message: &LiveMessage) -> ChatEvent {
        ChatEvent::LiveMessage {
            message: message.clone(),
        }
    }
    fn ids(messages: &[LiveMessage]) -> Vec<&str> {
        messages.iter().map(|m| m.id.as_str()).collect()
    }

    #[test]
    fn waiting_messages_can_change() {
        let mut t = idle_with(vec![]);
        feed(&mut t, 1, vec![status(RunState::Running), prompt("p")]);
        let (a, b) = (message("m1", "a"), message("m2", "b"));
        t.receive(frame(1, 3, waiting(&[a.clone(), b.clone()])), None);
        assert!(t.can_change());
        let id = "m1".to_owned();
        let changes = t.receive(frame(1, 4, ChatEvent::Withdrawn { id }), None);
        assert!(changes.waiting && changes.withdrawn == ["m1"]);
        assert_eq!(ids(&t.waiting()), ["m2"]);
        // To be read at once: the same message, so it did not arrive again.
        let mut now = message("m3", "b");
        now.was = Some("m2".into());
        let changes = t.receive(frame(1, 5, waiting(std::slice::from_ref(&now))), None);
        assert!(changes.waiting && changes.messages.is_empty());
        let changes = t.receive(frame(1, 6, read(&now)), None);
        assert_eq!(
            (changes.read, t.waiting().len()),
            (vec!["m3".to_owned()], 0)
        );
        let (id, message) = ("m1".to_owned(), "gone".to_owned());
        let refused = ChatEvent::ChangeRefused { id, message };
        let changes = t.receive(frame(0, 0, refused), None);
        assert_eq!(changes.unchanged, [("m1".into(), "gone".into())]);
    }

    #[test]
    fn messages_wait_until_read_and_stay_the_same_entry() {
        let mut t = idle_with(vec![]);
        // The same words twice are two messages.
        let (a, mut b) = (message("m1", "go on"), message("m2", "go on"));
        b.to = Some("t1".into());
        b.to_title = Some("Look".into());
        let start = vec![status(RunState::Running), prompt("p"), delta("one")];
        feed(&mut t, 1, start);
        let changes = t.receive(frame(1, 4, waiting(std::slice::from_ref(&a))), None);
        assert!(changes.waiting && !changes.structure);
        assert_eq!(ids(&changes.messages), ["m1"]);
        let changes = t.receive(frame(1, 5, waiting(&[a.clone(), b.clone()])), None);
        assert_eq!(ids(&changes.messages), ["m2"]);
        let changes = t.receive(frame(1, 6, read(&a)), None);
        assert!(changes.messages.is_empty() && changes.structure);
        assert_eq!(ids(&t.waiting()), ["m2"]);
        t.receive(frame(1, 7, waiting(std::slice::from_ref(&b))), None);
        for (seq, event) in [ChatEvent::TextStart, delta("two"), read(&b), DONE]
            .into_iter()
            .enumerate()
        {
            t.receive(frame(1, 8 + seq as u64, event), None);
        }
        assert_eq!(show(&t), "U:p A:one U:go on A:two U>Look:go on");
        let before = keys(&t);
        let live = |id: &str, m: &LiveMessage| {
            let message = m.clone();
            item(id, HistoryBody::LiveMessage { message })
        };
        let items = vec![
            user("p"),
            said("x", "one"),
            live("y", &a),
            said("z", "two"),
            live("w", &b),
        ];
        let changes = t.merge_tail(page(items, None, Some(1)));
        assert_eq!(keys(&t), before);
        assert!(changes.messages.is_empty());
    }

    #[test]
    fn a_reconnect_neither_doubles_nor_loses_messages() {
        let mut t = idle_with(vec![]);
        let (a, b) = (message("m1", "a"), message("m2", "b"));
        let mut events = vec![
            status(RunState::Running),
            prompt("p"),
            waiting(&[a.clone(), b.clone()]),
        ];
        feed(&mut t, 1, events.clone());
        t.connected();
        events.extend([read(&a), waiting(std::slice::from_ref(&b))]);
        feed(&mut t, 1, events.clone());
        let changes = t.merge_tail(page(vec![], None, None));
        assert!(changes.messages.is_empty());
        assert_eq!((show(&t).as_str(), t.waiting().len()), ("U:p U:a", 1));

        // Read and finished while the connection was down.
        t.connected();
        t.receive(frame(0, 0, status(RunState::Idle)), None);
        let live = |m: &LiveMessage| {
            let message = m.clone();
            item(&m.id, HistoryBody::LiveMessage { message })
        };
        let changes = t.merge_tail(page(vec![user("p"), live(&a), live(&b)], None, Some(1)));
        assert_eq!(show(&t), "U:p U:a U:b");
        assert!(t.waiting().is_empty() && changes.waiting && changes.unread.is_empty());
    }

    fn question(id: &str) -> Question {
        Question {
            save_rule: None,
            id: id.into(),
            session_id: "s".into(),
            folder: "f".into(),
            asked_at_ms: 1,
            tool_use_id: None,
            agent: None,
            elsewhere: None,
            about: protocol::About::Plan {
                plan: String::new(),
                others: Default::default(),
            },
        }
    }
    fn asks(id: &str) -> ChatEvent {
        let question = question(id);
        ChatEvent::Question { question }
    }
    fn closes(id: &str) -> ChatEvent {
        let outcome = QuestionOutcome::Allowed;
        ChatEvent::QuestionClosed {
            id: id.into(),
            outcome,
        }
    }

    #[test]
    fn questions_are_open_until_closed_or_the_run_is_over() {
        let open = |t: &Timeline| -> Vec<String> {
            let questions = t.questions().into_iter();
            questions.map(|q| q.id).collect()
        };
        let mut t = idle_with(vec![]);
        let start = vec![status(RunState::Running), prompt("p"), asks("a"), asks("b")];
        feed(&mut t, 1, start);
        assert_eq!(open(&t), ["a", "b"]);
        let changes = t.receive(frame(1, 5, closes("a")), None);
        assert!(changes.questions && !changes.structure);
        assert_eq!(changes.closed, [("a".into(), QuestionOutcome::Allowed)]);
        // Unknown here, as this device came later.
        let changes = t.receive(frame(1, 6, closes("x")), None);
        assert!(!changes.questions && changes.closed.is_empty());
        let message = "too late".to_owned();
        let id = "a".to_owned();
        let changes = t.receive(frame(0, 0, ChatEvent::AnswerRefused { id, message }), None);
        assert_eq!(changes.refused, [("a".into(), "too late".into())]);

        // Reconnecting repeats what is open and brings what was missed.
        t.connected();
        for (seq, event) in [
            (1, status(RunState::Running)),
            (2, prompt("p")),
            (4, asks("b")),
            (7, asks("c")),
        ] {
            t.receive(frame(1, seq, event), None);
        }
        t.merge_tail(page(vec![], None, None));
        assert_eq!(open(&t), ["b", "c"]);

        let changes = t.receive(frame(1, 8, DONE), None);
        assert!(!changes.questions);
        let changes = t.receive(frame(1, 9, status(RunState::Idle)), None);
        assert!(changes.questions && changes.closed.is_empty());
        assert!(open(&t).is_empty());

        // The run that asked ended while the connection was down, and another began.
        feed(
            &mut t,
            2,
            vec![status(RunState::Running), prompt("q"), asks("d")],
        );
        t.connected();
        feed(&mut t, 3, vec![status(RunState::Running), prompt("r")]);
        t.merge_tail(page(vec![], None, Some(2)));
        assert!(open(&t).is_empty() && t.running());
    }

    #[test]
    fn a_message_confirmed_only_by_the_transcript_is_reported() {
        let mut t = idle_with(vec![]);
        t.connected();
        t.receive(frame(0, 0, status(RunState::Idle)), None);
        let message = message("m1", "a");
        let items = vec![user("p"), item("x", HistoryBody::LiveMessage { message })];
        let changes = t.merge_tail(page(items, None, Some(1)));
        assert_eq!(ids(&changes.messages), ["m1"]);
    }

    #[test]
    fn what_a_run_did_not_read_is_handed_back() {
        let mut t = idle_with(vec![]);
        let events = vec![
            status(RunState::Running),
            prompt("p"),
            waiting(&[message("m1", "a")]),
            DONE,
        ];
        feed(&mut t, 1, events);
        let changes = t.receive(frame(1, 5, status(RunState::Idle)), None);
        assert_eq!(ids(&changes.unread), ["m1"]);
        assert!(changes.waiting && t.waiting().is_empty());
    }

    #[test]
    fn frames_wait_for_history_and_completed_runs_are_dropped() {
        let mut t = Timeline::default();
        t.connected();
        feed(
            &mut t,
            4,
            vec![
                status(RunState::Running),
                prompt("old"),
                delta("old answer"),
                DONE,
            ],
        );
        feed(
            &mut t,
            5,
            vec![status(RunState::Running), prompt("new"), delta("hel")],
        );
        assert_eq!(show(&t), "");
        t.merge_tail(page(
            vec![user("old"), said("a", "old answer")],
            None,
            Some(4),
        ));
        assert_eq!(show(&t), "U:old A:old answer U:new A:hel~");
        t.receive(frame(5, 4, delta("lo")), None);
        assert_eq!(show(&t), "U:old A:old answer U:new A:hello~");
        assert!(t.running());
    }

    #[test]
    fn a_run_that_ended_before_the_history_response_does_not_stay_running() {
        let mut t = Timeline::default();
        t.connected();
        feed(&mut t, 4, vec![status(RunState::Running), prompt("q")]);
        t.merge_tail(page(vec![user("q"), said("a", "x")], None, Some(4)));
        assert!(!t.running());
        t.receive(frame(4, 3, delta("x")), None);
        assert_eq!(show(&t), "U:q A:x");
    }

    #[test]
    fn replay_after_reconnect_applies_only_newer_frames() {
        let mut t = idle_with(vec![user("a")]);
        let events = || {
            vec![
                status(RunState::Running),
                prompt("q"),
                ChatEvent::TextStart,
                delta("one "),
            ]
        };
        feed(&mut t, 7, events());
        t.connected();
        feed(&mut t, 7, events());
        t.receive(frame(7, 5, delta("two")), None);
        t.merge_tail(page(vec![user("a")], None, Some(6)));
        assert_eq!(show(&t), "U:a U:q A:one two~");
        t.receive(frame(7, 5, delta("two")), None);
        t.receive(frame(6, 99, delta("late")), None);
        assert_eq!(show(&t), "U:a U:q A:one two~");
    }

    #[test]
    fn a_run_that_finished_while_disconnected_comes_from_history_once() {
        let mut t = idle_with(vec![user("a")]);
        feed(
            &mut t,
            7,
            vec![status(RunState::Running), prompt("q"), delta("par")],
        );
        t.connected();
        t.receive(frame(0, 0, status(RunState::Idle)), None);
        let changes = t.merge_tail(page(
            vec![user("a"), user("q"), said("x", "partial")],
            None,
            Some(7),
        ));
        assert_eq!(show(&t), "U:a U:q A:partial");
        assert_eq!(changes.prompts, ["q"]);
        assert!(!t.running());
    }

    #[test]
    fn a_restarted_daemon_knows_no_completed_run() {
        let mut t = idle_with(vec![]);
        feed(
            &mut t,
            7,
            vec![
                status(RunState::Running),
                prompt("q"),
                delta("hi"),
                DONE,
                status(RunState::Idle),
            ],
        );
        t.connected();
        t.receive(frame(0, 0, status(RunState::Idle)), None);
        t.merge_tail(page(vec![user("q"), said("x", "hi")], None, None));
        assert_eq!(show(&t), "U:q A:hi");
    }

    #[test]
    fn a_finished_run_moves_to_history_without_changing_identity() {
        let mut t = idle_with(vec![user("a")]);
        feed(
            &mut t,
            7,
            vec![
                status(RunState::Running),
                prompt("q"),
                delta("hi"),
                tool("t1", None),
                result("t1"),
                DONE,
            ],
        );
        let before = keys(&t);
        assert_eq!(show(&t), "U:a U:q A:hi T:out");
        t.merge_tail(page(
            vec![
                user("a"),
                user("q"),
                said("x", "hi"),
                used("y", "t1"),
                returned("z", "t1"),
            ],
            None,
            Some(7),
        ));
        assert_eq!(show(&t), "U:a U:q A:hi T:out");
        assert_eq!(keys(&t), before);
    }

    #[test]
    fn a_stale_page_keeps_output_it_does_not_have() {
        let mut t = idle_with(vec![user("a")]);
        feed(
            &mut t,
            7,
            vec![status(RunState::Running), prompt("q"), delta("hi"), DONE],
        );
        feed(&mut t, 8, vec![status(RunState::Running), prompt("r")]);
        t.merge_tail(page(vec![user("a")], None, Some(6)));
        assert_eq!(show(&t), "U:a U:q A:hi U:r");
        t.merge_tail(page(
            vec![user("a"), user("q"), said("x", "hi")],
            None,
            Some(7),
        ));
        assert_eq!(show(&t), "U:a U:q A:hi U:r");
        assert!(t.running());
    }

    #[test]
    fn run_zero_always_applies() {
        let mut t = idle_with(vec![]);
        feed(&mut t, 7, vec![status(RunState::Running), prompt("q")]);
        let changes = t.receive(
            frame(
                0,
                0,
                ChatEvent::Error {
                    message: "busy".into(),
                },
            ),
            None,
        );
        assert_eq!(changes.rejections, ["busy"]);
        assert!(!changes.structure && t.running());
    }

    #[test]
    fn the_latest_error_survives_a_refresh() {
        let mut t = idle_with(vec![]);
        feed(
            &mut t,
            7,
            vec![
                prompt("q"),
                ChatEvent::Error {
                    message: "no".into(),
                },
                DONE,
            ],
        );
        t.merge_tail(page(vec![user("q")], None, Some(7)));
        assert_eq!(show(&t), "U:q E:no");
        feed(&mut t, 8, vec![prompt("r"), DONE]);
        t.merge_tail(page(vec![user("q"), user("r")], None, Some(8)));
        assert_eq!(show(&t), "U:q U:r");
    }

    #[test]
    fn a_stopped_run_keeps_what_the_transcript_lacks() {
        const STOPPED: ChatEvent = ChatEvent::Done {
            is_error: false,
            aborted: true,
            duration_ms: 1,
        };
        // Stopped before the CLI had recorded anything.
        let mut t = idle_with(vec![user("a")]);
        feed(&mut t, 7, vec![prompt("q"), STOPPED]);
        for _ in 0..2 {
            t.merge_tail(page(vec![user("a")], None, Some(7)));
            assert_eq!(show(&t), "U:a U:q");
        }
        feed(&mut t, 8, vec![prompt("r"), DONE]);
        t.merge_tail(page(vec![user("a"), user("r")], None, Some(8)));
        assert_eq!(show(&t), "U:a U:r");

        // Stopped mid-sentence: what was recorded may be longer or shorter.
        for recorded in ["one tw", "one two three"] {
            let mut t = idle_with(vec![]);
            feed(&mut t, 7, vec![prompt("q"), delta("one two"), STOPPED]);
            let before = keys(&t);
            t.merge_tail(page(vec![user("q"), said("s", recorded)], None, Some(7)));
            assert_eq!(show(&t), format!("U:q A:{recorded}"));
            assert_eq!(keys(&t), before);
        }
    }

    #[test]
    fn a_failed_run_keeps_only_its_unrecorded_prompt() {
        let mut t = idle_with(vec![]);
        let failed = ChatEvent::Done {
            is_error: true,
            aborted: false,
            duration_ms: 1,
        };
        feed(&mut t, 7, vec![prompt("q"), delta("API error"), failed]);
        t.merge_tail(page(vec![], None, Some(7)));
        assert_eq!(show(&t), "U:q");
    }

    #[test]
    fn unfinished_work_settles_when_the_run_ends() {
        let mut t = idle_with(vec![]);
        feed(
            &mut t,
            7,
            vec![status(RunState::Running), tool("t1", None), delta("x")],
        );
        assert_eq!(show(&t), "T:run A:x~");
        let changes = t.receive(
            frame(
                7,
                9,
                ChatEvent::Done {
                    is_error: false,
                    aborted: true,
                    duration_ms: 1,
                },
            ),
            None,
        );
        assert!(changes.finished.unwrap().aborted);
        assert_eq!(show(&t), "T:? A:x");
    }

    #[test]
    fn text_blocks_are_separate_and_empty_ones_invisible() {
        let mut t = idle_with(vec![]);
        feed(
            &mut t,
            7,
            vec![
                ChatEvent::TextStart,
                delta("a"),
                delta("b"),
                ChatEvent::TextStart,
                delta("c"),
            ],
        );
        assert_eq!(show(&t), "A:ab A:c~");
        feed(&mut t, 8, vec![ChatEvent::TextStart, tool("t", None)]);
        assert_eq!(show(&t), "A:ab A:c T:run");
    }

    #[test]
    fn deltas_do_not_change_the_structure() {
        let mut t = idle_with(vec![]);
        assert!(t.receive(frame(7, 1, delta("a")), None).structure);
        assert_eq!(t.receive(frame(7, 2, delta("b")), None), Changes::default());
    }

    #[test]
    fn subagent_calls_nest_under_the_call_that_started_them() {
        let mut t = idle_with(vec![]);
        feed(
            &mut t,
            7,
            vec![
                tool("task", None),
                tool("s1", Some("task")),
                tool("s2", Some("s1")),
                result("s1"),
            ],
        );
        assert_eq!(show(&t), "T:run");
        let entries = t.entries();
        let Body::Tool(call) = &entries[0].body else {
            panic!()
        };
        let steps: Vec<_> = call
            .steps
            .get_untracked()
            .iter()
            .map(|s| (s.id.clone(), s.is_error))
            .collect();
        assert_eq!(steps, [("s1".into(), Some(false)), ("s2".into(), None)]);
    }

    #[test]
    fn older_pages_prepend_and_pair_results_across_the_boundary() {
        let mut t = Timeline::default();
        t.connected();
        t.merge_tail(page(vec![returned("r", "t1"), user("b")], Some(100), None));
        assert_eq!(show(&t), "U:b");
        let changes = t.prepend(50, page(vec![user("x")], None, None));
        assert_eq!(changes, Changes::default());
        let changes = t.prepend(100, page(vec![user("a"), used("u", "t1")], Some(40), None));
        assert!(changes.structure);
        assert_eq!(show(&t), "U:a T:disk U:b");
        assert_eq!(t.prev_cursor(), Some(40));
    }

    #[test]
    fn a_tail_refresh_keeps_older_pages_only_when_it_connects_to_them() {
        let mut t = Timeline::default();
        t.connected();
        t.merge_tail(page(vec![user("c"), user("d")], Some(100), None));
        t.prepend(100, page(vec![user("a"), user("b")], Some(40), None));
        let before = keys(&t);
        t.merge_tail(page(vec![user("d"), user("e")], Some(120), None));
        assert_eq!(show(&t), "U:a U:b U:c U:d U:e");
        assert_eq!(keys(&t)[..4], before[..]);
        assert_eq!(t.prev_cursor(), Some(40));
        t.merge_tail(page(vec![user("y"), user("z")], Some(900), None));
        assert_eq!(show(&t), "U:y U:z");
        assert_eq!(t.prev_cursor(), Some(900));
    }

    #[test]
    fn a_result_written_later_reaches_the_existing_row() {
        let mut t = idle_with(vec![used("u", "t1")]);
        assert_eq!(show(&t), "T:?");
        let before = keys(&t);
        t.merge_tail(page(vec![used("u", "t1"), returned("r", "t1")], None, None));
        assert_eq!((show(&t).as_str(), keys(&t)), ("T:disk", before));
    }

    #[test]
    fn released_frames_apply_without_history() {
        let mut t = Timeline::default();
        t.connected();
        feed(&mut t, 7, vec![status(RunState::Running), prompt("q")]);
        assert_eq!(t.release().prompts, ["q"]);
        assert_eq!(show(&t), "U:q");
        t.merge_tail(page(vec![user("a")], None, Some(6)));
        assert_eq!(show(&t), "U:a U:q");
    }

    #[test]
    fn history_that_comes_late_after_a_reconnect_adds_nothing_twice() {
        let mut t = Timeline::default();
        t.connected();
        t.merge_tail(page(vec![user("a")], None, Some(6)));
        let start = [status(RunState::Running), prompt("q"), delta("par")];
        feed(&mut t, 7, start.to_vec());
        // The replay goes on from what was shown, and the run ends before history is there.
        t.connected();
        let rest = [delta("tial"), DONE, status(RunState::Idle)];
        feed(&mut t, 7, start.into_iter().chain(rest).collect());
        assert!(t.running());
        t.release();
        assert!(!t.running());
        let shown = show(&t);
        let keys: Vec<_> = t.entries().iter().map(|entry| entry.key).collect();
        t.merge_tail(page(
            vec![user("a"), user("q"), said("r", "partial")],
            None,
            Some(7),
        ));
        assert_eq!(show(&t), shown);
        assert_eq!(t.entries().iter().map(|e| e.key).collect::<Vec<_>>(), keys);
    }

    fn task(key: &str, state: TaskState, start: Option<u64>, end: Option<u64>) -> TaskInfo {
        TaskInfo {
            key: key.into(),
            kind: protocol::TaskKind::Agent,
            title: key.into(),
            agent_type: None,
            model: None,
            state,
            background: false,
            activity: None,
            tool_count: 0,
            started_at_ms: start,
            ended_at_ms: end,
        }
    }
    fn reports(id: &str, task: TaskInfo) -> HistoryItem {
        item(id, HistoryBody::Task { task })
    }
    fn task_frame(task: TaskInfo) -> ChatEvent {
        ChatEvent::Task { task }
    }
    fn tasks(t: &Timeline) -> Vec<(String, TaskState)> {
        t.tasks().into_iter().map(|t| (t.key, t.state)).collect()
    }
    fn call_of(t: &Timeline, at: usize) -> ToolCall {
        match &t.entries()[at].body {
            Body::Tool(call) => call.clone(),
            _ => panic!("no tool"),
        }
    }
    use TaskState::{Completed, Running, Stopped, Unknown};

    #[test]
    fn tasks_show_in_the_row_that_started_them_and_in_order() {
        let mut t = idle_with(vec![]);
        let frames = vec![
            // Either may come first.
            task_frame(task("b", Running, Some(20), None)),
            tool("b", None),
            tool("a", None),
            task_frame(task("a", Running, Some(10), None)),
        ];
        feed(&mut t, 7, frames);
        assert_eq!(tasks(&t), [("a".into(), Running), ("b".into(), Running)]);
        for (at, key) in [(0, "b"), (1, "a")] {
            let shown = call_of(&t, at).task.get_untracked().unwrap();
            assert_eq!(shown.key, key);
        }
        let end = task("b", Completed, None, Some(50));
        let changes = t.receive(frame(7, 9, task_frame(end.clone())), None);
        assert!(changes.tasks && !changes.structure);
        let shown = call_of(&t, 0).task.get_untracked().unwrap();
        assert_eq!(
            (shown.state, shown.started_at_ms, shown.ended_at_ms),
            (Completed, Some(20), Some(50))
        );
        let again = t.receive(frame(7, 10, task_frame(end)), None);
        assert!(!again.tasks, "nothing new");
    }

    #[test]
    fn a_finished_task_never_runs_again_from_an_older_report() {
        // The end is on the newer page, the start on the older one.
        let mut t = Timeline::default();
        t.connected();
        let end = reports("e", task("a", Completed, None, Some(50)));
        t.merge_tail(page(vec![end.clone()], Some(100), None));
        let start = reports("s", task("a", Running, Some(10), None));
        assert!(
            t.prepend(100, page(vec![used("u", "a"), start], None, None))
                .tasks
        );
        assert_eq!(tasks(&t), [("a".into(), Completed)]);
        let shown = call_of(&t, 0).task.get_untracked().unwrap();
        assert_eq!(
            (shown.started_at_ms, shown.ended_at_ms),
            (Some(10), Some(50))
        );

        // A page that was read before the task ended arrives after the frame.
        let mut t = idle_with(vec![]);
        let live = [Running, Completed].map(|s| task_frame(task("a", s, Some(10), Some(50))));
        feed(&mut t, 7, live.to_vec());
        let stale = reports("s", task("a", Running, Some(10), None));
        t.merge_tail(page(vec![stale.clone()], None, Some(6)));
        assert_eq!(tasks(&t), [("a".into(), Completed)]);
        t.merge_tail(page(vec![stale], None, Some(7)));
        assert_eq!(tasks(&t), [("a".into(), Completed)]);
    }

    #[test]
    fn a_task_that_was_started_again_runs() {
        let mut t = idle_with(vec![reports("e", task("a", Completed, Some(10), Some(50)))]);
        let again = reports("s", task("a", Running, Some(60), None));
        t.merge_tail(page(vec![again], None, None));
        assert_eq!(tasks(&t), [("a".into(), Running)]);
        assert_eq!(t.tasks()[0].started_at_ms, Some(60));
    }

    #[test]
    fn tasks_do_not_outlive_their_run() {
        let mut t = idle_with(vec![]);
        let running = task_frame(task("a", Running, Some(10), None));
        feed(&mut t, 7, vec![status(RunState::Running), running]);
        let changes = t.receive(frame(7, 9, DONE), None);
        assert!(changes.tasks);
        assert_eq!(tasks(&t), [("a".into(), Unknown)]);
        // The transcript knows better.
        let end = reports("e", task("a", Stopped, Some(10), Some(30)));
        assert!(t.merge_tail(page(vec![end], None, Some(7))).tasks);
        assert_eq!(tasks(&t), [("a".into(), Stopped)]);
    }

    fn thought(id: &str, duration_ms: u64) -> HistoryItem {
        item(id, HistoryBody::Thought { duration_ms })
    }
    fn thinks(duration_ms: u64) -> ChatEvent {
        ChatEvent::Thought { duration_ms }
    }

    #[test]
    fn thoughts_move_to_history_once_and_in_order() {
        let mut t = idle_with(vec![]);
        feed(
            &mut t,
            7,
            vec![
                prompt("q"),
                thinks(1_000),
                delta("hi"),
                thinks(2_000),
                tool("t1", None),
                DONE,
            ],
        );
        let before = keys(&t);
        assert_eq!(show(&t), "U:q H:1000 A:hi H:2000 T:?");
        t.merge_tail(page(
            vec![
                user("q"),
                thought("a", 1_010),
                said("b", "hi"),
                thought("c", 1_990),
                used("d", "t1"),
            ],
            None,
            Some(7),
        ));
        assert_eq!(show(&t), "U:q H:1010 A:hi H:1990 T:?");
        assert_eq!(keys(&t), before);
    }

    #[test]
    fn thoughts_the_transcript_lacks_do_not_shift_the_others() {
        let stopped = ChatEvent::Done {
            is_error: false,
            aborted: true,
            duration_ms: 1,
        };
        let mut t = idle_with(vec![]);
        feed(
            &mut t,
            7,
            vec![
                prompt("q"),
                thinks(1),
                delta("a"),
                thinks(2),
                tool("t1", None),
                thinks(3),
                stopped,
            ],
        );
        let before = keys(&t);
        let recorded = vec![user("q"), said("b", "a"), thought("c", 2), used("d", "t1")];
        t.merge_tail(page(recorded, None, Some(7)));
        assert_eq!(show(&t), "U:q A:a H:2 T:? H:3");
        assert_eq!(
            keys(&t),
            [before[0], before[2], before[3], before[4], before[5]]
        );
    }

    fn filled(used_tokens: u64, window_tokens: Option<u64>) -> ContextUsage {
        ContextUsage {
            used_tokens,
            window_tokens,
        }
    }

    #[test]
    fn context_and_model_come_from_the_newest_source() {
        let with = |model: &str, context, completed| HistoryPage {
            model: Some(model.into()),
            context: Some(context),
            ..page(vec![], Some(100), completed)
        };
        let mut t = Timeline::default();
        t.connected();
        let changes = t.merge_tail(with("opus", filled(10, Some(200)), Some(6)));
        assert!(changes.context && changes.replied);
        // An older page says nothing about now.
        let changes = t.prepend(100, with("haiku", filled(5, Some(9)), None));
        assert!(!changes.context && !changes.replied);
        assert_eq!(t.context(), Some(filled(10, Some(200))));

        // The size of the window is only repeated at the end of a run.
        let context = |context| ChatEvent::Context { context };
        assert!(
            t.receive(frame(7, 1, context(filled(20, None))), None)
                .context
        );
        assert_eq!(t.context(), Some(filled(20, Some(200))));
        assert!(
            !t.receive(frame(7, 2, context(filled(20, None))), None)
                .context
        );
        // A page from before that run is out of date.
        assert!(
            !t.merge_tail(with("opus", filled(10, None), Some(6)))
                .context
        );
        assert_eq!(t.context(), Some(filled(20, Some(200))));

        // Another model has another window.
        let model = ChatEvent::Model {
            model: "sonnet".into(),
        };
        let changes = t.receive(frame(7, 3, model), None);
        assert!(changes.context);
        assert_eq!(t.context(), Some(filled(20, None)));
        // It has not answered yet.
        assert!(!changes.replied);
        assert_eq!(t.replied().as_deref(), Some("opus"));
        t.merge_tail(with("opus", filled(10, None), Some(6)));
        let changes = t.receive(frame(7, 4, context(filled(25, None))), None);
        assert!(changes.replied);
        assert_eq!(t.replied().as_deref(), Some("sonnet"));
        t.merge_tail(with("opus", filled(10, None), Some(6)));
        assert_eq!(t.replied().as_deref(), Some("sonnet"));
        t.merge_tail(with("sonnet", filled(30, Some(1_000)), Some(7)));
        assert_eq!(t.context(), Some(filled(30, Some(1_000))));
        // A page without a reply in it, such as after a very long result.
        t.merge_tail(page(vec![], None, Some(7)));
        assert_eq!(t.context(), Some(filled(30, Some(1_000))));
    }

    #[test]
    fn calls_know_their_state_lines_and_times() {
        let mut t = idle_with(vec![]);
        t.receive(frame(7, 1, tool("t1", None)), Some(1_000));
        let call = call_of(&t, 0);
        let facts = |call: &ToolCall| untrack(|| (call.state(), call.output_lines()));
        let took = |call: &ToolCall| untrack(|| call.elapsed(|| 5_000));
        assert_eq!(facts(&call), (ToolState::Running, None));
        assert_eq!(took(&call), Some(4_000));
        let returned_at = ChatEvent::ToolResult {
            pictures: vec![],
            tool_use_id: "t1".into(),
            content: "a\n\nb\n\n".into(),
            is_error: true,
            truncated: false,
            parent_tool_use_id: None,
        };
        t.receive(frame(7, 2, returned_at), Some(3_000));
        assert_eq!(facts(&call), (ToolState::Error, Some(3)));
        assert_eq!(took(&call), Some(2_000));

        // The transcript has its own times, and the row stays the same.
        let at = |ms, item| HistoryItem {
            timestamp_ms: Some(ms),
            ..item
        };
        t.receive(frame(7, 3, DONE), Some(3_000));
        t.merge_tail(page(
            vec![at(900, used("u", "t1")), at(2_950, returned("r", "t1"))],
            None,
            Some(7),
        ));
        assert_eq!(took(&call), Some(2_050));
        assert_eq!(facts(&call), (ToolState::Error, Some(3)));

        // Replayed frames do not tell when it was.
        t.connected();
        t.receive(frame(8, 1, tool("t2", None)), Some(9_000));
        t.release();
        let call = call_of(&t, 1);
        assert_eq!((facts(&call).0, took(&call)), (ToolState::Running, None));
        t.receive(frame(8, 2, result("t2")), Some(9_500));
        assert_eq!(took(&call), None);
        // Nor does a call without a result ever end.
        let t = idle_with(vec![at(5, used("u", "t3"))]);
        let call = call_of(&t, 0);
        assert_eq!((facts(&call).0, took(&call)), (ToolState::Unknown, None));
    }
}
