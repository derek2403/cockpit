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
    ChatEvent, ChatFrame, HistoryBody, HistoryItem, HistoryPage, RunState, UsageSnapshot,
};
use serde_json::Value;

#[derive(Clone)]
pub struct Entry(Arc<EntryData>);

pub struct EntryData {
    pub key: u64,
    pub at_ms: Option<u64>,
    pub body: Body,
}

impl Deref for Entry {
    type Target = EntryData;
    fn deref(&self) -> &EntryData {
        &self.0
    }
}

pub enum Body {
    User { text: String, images: u32 },
    Assistant(Prose),
    Tool(ToolCall),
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
    pub content: String,
    pub is_error: bool,
    pub truncated: bool,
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
    pub is_error: bool,
    pub aborted: bool,
    pub duration_ms: u64,
}

/// What the caller has to react to after feeding the timeline.
#[derive(Debug, Default, PartialEq)]
pub struct Changes {
    /// Entries were added, removed or replaced.
    pub structure: bool,
    /// Prompts that are now known to have reached the daemon.
    pub prompts: Vec<String>,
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
    orphans: HashMap<String, Arc<Outcome>>,
    /// Subagent call id to the top-level call that shows it.
    step_owner: HashMap<String, ToolCall>,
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

    pub fn prev_cursor(&self) -> Option<u64> {
        self.prev_cursor
    }

    /// A socket (re)connected: hold its frames until [`Self::merge_tail`].
    pub fn connected(&mut self) {
        self.buffer = Some(Vec::new());
        self.connection_runs = None;
    }

    pub fn receive(&mut self, frame: ChatFrame) -> Changes {
        let mut changes = Changes::default();
        if frame.run_id != 0 {
            let run = frame.run_id;
            let (low, high) = self.connection_runs.unwrap_or((run, run));
            self.connection_runs = Some((low.min(run), high.max(run)));
        }
        match &mut self.buffer {
            Some(buffer) => buffer.push(frame),
            None => self.apply(frame, &mut changes),
        }
        changes
    }

    /// Applies what is buffered although history could not be loaded.
    pub fn release(&mut self) -> Changes {
        let mut changes = Changes::default();
        for frame in self.buffer.take().unwrap_or_default() {
            self.apply(frame, &mut changes);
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

        // Live output stays only if this page cannot contain it: its run is newer than
        // the last completed one and is known to this connection. Anything older was
        // finished while disconnected, or by a daemon that has since restarted.
        let low = self.connection_runs.map(|(low, _)| low);
        let newest = self.live.last().map(|live| live.run);
        let mut retired = VecDeque::new();
        let mut kept = Vec::new();
        for live in std::mem::take(&mut self.live) {
            let ahead = Some(live.run) > completed && low.is_some_and(|low| live.run >= low);
            if ahead {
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
        let mut reusable: HashMap<String, Slot> = tail
            .into_iter()
            .map(|slot| (slot.id.clone(), slot))
            .collect();
        for item in page.items {
            let slot = match reusable.remove(&item.id) {
                Some(slot) => slot,
                None => {
                    if let (true, HistoryBody::User { text, .. }) = (self.loaded, &item.body) {
                        changes.prompts.push(text.clone());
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
            self.stop();
        }
        for frame in self.buffer.take().unwrap_or_default() {
            self.apply(frame, &mut changes);
        }
        changes
    }

    /// Adds the page before `cursor` and returns how many visible entries it held, or
    /// `None` if the list has moved on since it was requested.
    pub fn prepend(&mut self, cursor: u64, page: HistoryPage) -> Option<usize> {
        if self.prev_cursor != Some(cursor) {
            return None;
        }
        self.prev_cursor = page.prev_cursor;
        let known: HashSet<String> = self.history.iter().map(|slot| slot.id.clone()).collect();
        let items = page
            .items
            .into_iter()
            .filter(|item| !known.contains(&item.id));
        let older: Vec<Slot> = items
            .collect::<Vec<_>>()
            .into_iter()
            .map(|item| self.slot(item, &mut VecDeque::new()))
            .collect();
        let visible = older.iter().filter(|slot| slot.entry.is_some()).count();
        self.history.splice(0..0, older);
        Some(visible)
    }

    fn slot(&mut self, item: HistoryItem, retired: &mut VecDeque<Live>) -> Slot {
        let HistoryItem {
            id,
            timestamp_ms,
            body,
        } = item;
        let body = match body {
            HistoryBody::ToolResult {
                tool_use_id,
                content,
                is_error,
                truncated,
            } => {
                self.settle(
                    tool_use_id,
                    Outcome {
                        content,
                        is_error,
                        truncated,
                    },
                );
                return Slot { id, entry: None };
            }
            body => body,
        };
        let same = |live: &Live| match (&live.entry.body, &body) {
            (Body::User { text: a, .. }, HistoryBody::User { text: b, .. })
            | (Body::Notice(a), HistoryBody::Notice { text: b }) => a.trim() == b.trim(),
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
            _ => false,
        };
        if let Some(Live { entry, .. }) = retired
            .iter()
            .position(same)
            .and_then(|at| retired.remove(at))
        {
            if let (Body::Assistant(prose), HistoryBody::Assistant { text }) = (&entry.body, body) {
                if prose
                    .text
                    .with_untracked(|shown| shown.trim() != text.trim())
                {
                    prose.text.set(text);
                }
                prose.finish();
            }
            return Slot {
                id,
                entry: Some(entry),
            };
        }
        let body = match body {
            HistoryBody::User { text, image_count } => Body::User {
                text,
                images: image_count,
            },
            HistoryBody::Assistant { text } => Body::Assistant(Prose::new(text, false)),
            HistoryBody::ToolUse {
                tool_use_id,
                name,
                input,
            } => Body::Tool(self.call(tool_use_id, name, input, ToolStatus::Unknown)),
            HistoryBody::Notice { text } => Body::Notice(text),
            // Not shown yet.
            HistoryBody::Thought { .. } | HistoryBody::Task { .. } => {
                return Slot { id, entry: None };
            }
            HistoryBody::ToolResult { .. } => unreachable!("handled above"),
        };
        let entry = self.entry(timestamp_ms, body);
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

    fn call(&mut self, id: String, name: String, input: Value, status: ToolStatus) -> ToolCall {
        let status = self
            .orphans
            .remove(&id)
            .map_or(status, ToolStatus::Finished);
        let call = ToolCall {
            name,
            input: Arc::new(input),
            status: ArcRwSignal::new(status),
            steps: ArcRwSignal::new(Vec::new()),
        };
        self.tools.insert(id, call.clone());
        call
    }

    fn settle(&mut self, id: String, outcome: Outcome) {
        match self.tools.get(&id) {
            Some(call) => {
                if !matches!(call.status.get_untracked(), ToolStatus::Finished(_)) {
                    call.status.set(ToolStatus::Finished(Arc::new(outcome)));
                }
            }
            None => {
                self.orphans.insert(id, Arc::new(outcome));
            }
        }
    }

    fn apply(&mut self, frame: ChatFrame, changes: &mut Changes) {
        let ChatFrame { run_id, seq, event } = frame;
        if run_id == 0 {
            match event {
                ChatEvent::Status { state } => match state {
                    RunState::Running => self.running = true,
                    RunState::Idle => self.stop(),
                },
                ChatEvent::Error { message } => changes.rejections.push(message),
                ChatEvent::UsageUpdate { usage } => changes.usage = Some(usage),
                ChatEvent::Notice { text } => {
                    let run = self.live.last().map_or(0, |live| live.run);
                    self.push(run, Body::Notice(text), changes);
                }
                _ => {}
            }
            return;
        }
        if let ChatEvent::UserMessage { text } = &event {
            changes.prompts.push(text.clone());
        }
        if Some(run_id) <= self.completed_run || Some((run_id, seq)) <= self.last_applied {
            return;
        }
        self.last_applied = Some((run_id, seq));

        match event {
            ChatEvent::Status {
                state: RunState::Running,
            } => self.running = true,
            ChatEvent::Status {
                state: RunState::Idle,
            } => self.stop(),
            ChatEvent::UserMessage { text } => {
                self.push(run_id, Body::User { text, images: 0 }, changes)
            }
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
                    let call = self.call(id, name, input, ToolStatus::Running);
                    self.push(run_id, Body::Tool(call), changes);
                }
            }
            ChatEvent::ToolResult {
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
                    self.settle(
                        tool_use_id,
                        Outcome {
                            content,
                            is_error,
                            truncated,
                        },
                    );
                }
            }
            ChatEvent::UsageUpdate { usage } => changes.usage = Some(usage),
            // Not shown yet.
            ChatEvent::Model { .. }
            | ChatEvent::Context { .. }
            | ChatEvent::Thought { .. }
            | ChatEvent::Task { .. } => {}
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
                self.settle_run();
                if is_error || aborted {
                    self.cut_short = Some(CutShort {
                        run: run_id,
                        aborted,
                    });
                }
                changes.finished = Some(Finished {
                    is_error,
                    aborted,
                    duration_ms,
                });
            }
        }
    }

    fn push(&mut self, run: u64, body: Body, changes: &mut Changes) {
        let entry = self.entry(None, body);
        self.live.push(Live { run, entry });
        changes.structure = true;
    }

    fn close_text(&mut self) {
        if let Some(prose) = self.open_text.take() {
            prose.finish();
        }
    }

    fn stop(&mut self) {
        self.running = false;
        self.settle_run();
    }

    /// No more output is coming: nothing may keep looking busy.
    fn settle_run(&mut self) {
        self.close_text();
        for call in self.tools.values() {
            if matches!(call.status.get_untracked(), ToolStatus::Running) {
                call.status.set(ToolStatus::Unknown);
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
        ChatEvent::UserMessage { text: text.into() }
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
            Body::User { text, .. } => format!("U:{text}"),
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
            t.receive(frame(run, seq as u64 + 1, event));
        }
    }
    fn idle_with(items: Vec<HistoryItem>) -> Timeline {
        let mut t = Timeline::default();
        t.connected();
        t.receive(frame(0, 0, status(RunState::Idle)));
        t.merge_tail(page(items, None, None));
        t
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
        t.receive(frame(5, 4, delta("lo")));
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
        t.receive(frame(4, 3, delta("x")));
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
        t.receive(frame(7, 5, delta("two")));
        t.merge_tail(page(vec![user("a")], None, Some(6)));
        assert_eq!(show(&t), "U:a U:q A:one two~");
        t.receive(frame(7, 5, delta("two")));
        t.receive(frame(6, 99, delta("late")));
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
        t.receive(frame(0, 0, status(RunState::Idle)));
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
        t.receive(frame(0, 0, status(RunState::Idle)));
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
        let changes = t.receive(frame(
            0,
            0,
            ChatEvent::Error {
                message: "busy".into(),
            },
        ));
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
        let changes = t.receive(frame(
            7,
            9,
            ChatEvent::Done {
                is_error: false,
                aborted: true,
                duration_ms: 1,
            },
        ));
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
        assert!(t.receive(frame(7, 1, delta("a"))).structure);
        assert_eq!(t.receive(frame(7, 2, delta("b"))), Changes::default());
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
        assert_eq!(t.prepend(50, page(vec![user("x")], None, None)), None);
        assert_eq!(
            t.prepend(100, page(vec![user("a"), used("u", "t1")], Some(40), None)),
            Some(2)
        );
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
}
