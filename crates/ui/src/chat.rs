//! One open session: its socket, history paging, scroll position and layout.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{
    Answer, ChatCommand, ChatEvent, ChatFrame, ContextUsage, HistoryPage, LiveMessage, Question,
    QuestionOutcome, RunOptions, TaskInfo, WorkingTask,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::Element;

use crate::api::{self, Failure, Link, LinkEvent};
use crate::attachments::signature;
use crate::chunks::{Chunk, Chunks};
use crate::composer::Composer;
use crate::dom::{copy_text, is_hidden, now_ms, on_resize, on_wake, sleep, storage};
use crate::entry::EntryView;
use crate::icons::{Glyph, Icon};
use crate::settings::choices;
use crate::state::{Cockpit, Connection, use_cockpit};
use crate::status::{Doing, StatusLine};
use crate::tasks::takes_messages;
use crate::timeline::{Changes, Entry, Finished, Timeline};

const FIRST_FRAME_MS: u32 = 1_500;
/// Marks groups of rows that the stylesheet lets the browser skip.
const RESTING: &str = "data-resting";
const REFRESH_GAP_MS: u32 = 700;
/// How long new groups get to be laid out before they may rest.
const REST_AFTER_MS: u32 = 250;
const PROMPT_TIMEOUT_MS: u32 = 15_000;
/// How long a replayed run may take to mention a message, which can be far down in it.
const REPLAY_MS: u32 = 5_000;
/// Longer than the daemon gives a stopped run to wind down.
const STOP_TIMEOUT_MS: u32 = 8_000;
/// The CLI answers at once, also while a tool runs.
const CHANGE_TIMEOUT_MS: u32 = 4_000;
/// How long live output waits for the history that precedes it.
const HISTORY_WAIT_MS: u32 = 4_000;
const HIDDEN_FLUSH_MS: u32 = 250;
/// How long the news stays that another device has answered.
const NEWS_MS: u32 = 6_000;
const AT_BOTTOM_PX: i32 = 48;
const LOAD_OLDER_PX: i32 = 400;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Loading,
    Ready,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Older {
    None,
    Available,
    Loading,
    Failed,
}

/// The subagent that the prompt box writes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aim {
    pub key: String,
    pub title: String,
}

/// What is on its way to the daemon and not yet confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pending {
    Prompt(String),
    Message(Option<String>, String),
}

impl Pending {
    fn is_among(&self, changes: &Changes) -> bool {
        match self {
            Self::Prompt(sent) => changes.prompts.iter().any(|p| p.trim() == sent.trim()),
            Self::Message(to, sent) => changes.messages.iter().any(|message| {
                message.to == *to && signature(&message.text, &message.images).trim() == sent.trim()
            }),
        }
    }
}

/// What the user has chosen for a message that Claude has not read yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wanted {
    Edit(LiveMessage),
    Remove,
    SendNow,
}

#[derive(Clone, Copy)]
pub struct Chat {
    pub codex: RwSignal<bool>,
    cockpit: Cockpit,
    session: StoredValue<String>,
    folder: StoredValue<String>,
    /// The run options last loaded or saved. Anything else was chosen by the user.
    known_choice: StoredValue<RunOptions>,
    pub entries: RwSignal<Vec<Entry>>,
    /// The same entries, as they are rendered.
    chunks: RwSignal<Vec<Chunk>>,
    /// Subagents, workflows and background commands, in the order they started.
    pub tasks: RwSignal<Vec<TaskInfo>>,
    /// Those that are at work now, as the daemon sees it.
    pub working: RwSignal<Vec<WorkingTask>>,
    /// The model that wrote the last reply; none before the first.
    pub replied: RwSignal<Option<String>>,
    /// How full the context window is, once known.
    pub context: RwSignal<Option<ContextUsage>>,
    pub phase: RwSignal<Phase>,
    pub older: RwSignal<Older>,
    pub connected: RwSignal<bool>,
    pub running: RwSignal<bool>,
    pub doing: Doing,
    pub stopping: RwSignal<bool>,
    pub finished: RwSignal<Option<Finished>>,
    /// A prompt is on its way and not yet confirmed.
    pub sending: RwSignal<bool>,
    /// Why the last prompt was not accepted.
    pub rejected: RwSignal<Option<String>>,
    /// Counts accepted prompts; the composer clears itself when it changes.
    pub accepted: RwSignal<u32>,
    pub keep_draft: StoredValue<bool>,
    /// The same for messages sent while Claude works.
    pub delivered: RwSignal<u32>,
    /// Messages that Claude has not read yet.
    pub waiting: RwSignal<Vec<LiveMessage>>,
    /// Whether the daemon can take back what waits.
    pub can_change: RwSignal<bool>,
    /// What this device wants of messages that wait, by id, until it is settled.
    pub wanted: RwSignal<HashMap<String, Wanted>>,
    /// Taken back to be edited; the composer puts it into the prompt box.
    pub to_edit: RwSignal<Vec<LiveMessage>>,
    /// Sent from here but never read; the composer takes them back.
    pub unread: RwSignal<Vec<LiveMessage>>,
    /// A command that the composer puts before the text in the prompt box.
    pub insert: RwSignal<Option<String>>,
    /// What Claude waits for, the oldest first.
    pub questions: RwSignal<Vec<Question>>,
    /// The last answer that did not count: the id of the question and why.
    pub refused: RwSignal<Option<(String, String)>>,
    pub aim: RwSignal<Option<Aim>>,
    pub children: RwSignal<Vec<TaskInfo>>,
    pub child_messages: RwSignal<HashMap<String, crate::child::Pending>>,
    /// Something that happened to the text in the prompt box.
    pub note: RwSignal<Option<String>>,
    /// Another Claude process has the session open.
    pub elsewhere: Memo<bool>,
    pub field: NodeRef<html::Textarea>,
    pub at_bottom: RwSignal<bool>,
    scroller: NodeRef<html::Div>,
    list: NodeRef<html::Div>,
    inner: StoredValue<Rc<RefCell<Inner>>, LocalStorage>,
}

#[derive(Default)]
struct Inner {
    timeline: Timeline,
    chunks: Chunks,
    link: Option<Link>,
    queue: Vec<ChatFrame>,
    flush_scheduled: bool,
    /// Identifies the current tail request; answers to earlier ones are dropped.
    request: u32,
    loading: bool,
    load_again: bool,
    /// The history request of the current connection has been made.
    synced: bool,
    pending: Option<Pending>,
    /// The questions answered on this device.
    answered: HashSet<String>,
    /// The connection dropped while `pending` was unconfirmed.
    pending_lost: bool,
    /// Counts requests to stop, so that a late timeout only affects its own.
    stops: u32,
    /// Follow new output.
    stick: bool,
    last_top: i32,
    rest_scheduled: bool,
    width: i32,
}

impl Chat {
    fn new(cockpit: Cockpit, folder: String, session: String) -> Self {
        let id = session.clone();
        let elsewhere = Memo::new(move |_| {
            cockpit.sessions.with(|sessions| {
                let mut list = sessions.value.iter().flatten();
                list.any(|s| s.session_id == id && s.open_elsewhere)
            })
        });
        Self {
            cockpit,
            codex: RwSignal::new(false),
            session: StoredValue::new(session),
            folder: StoredValue::new(folder),
            known_choice: StoredValue::default(),
            entries: RwSignal::default(),
            chunks: RwSignal::default(),
            tasks: RwSignal::default(),
            working: RwSignal::default(),
            replied: RwSignal::new(None),
            context: RwSignal::new(None),
            phase: RwSignal::new(Phase::Loading),
            older: RwSignal::new(Older::None),
            connected: RwSignal::new(false),
            running: RwSignal::new(false),
            doing: Doing::new(),
            stopping: RwSignal::new(false),
            finished: RwSignal::new(None),
            sending: RwSignal::new(false),
            rejected: RwSignal::new(None),
            accepted: RwSignal::new(0),
            keep_draft: StoredValue::new(false),
            delivered: RwSignal::new(0),
            waiting: RwSignal::default(),
            can_change: RwSignal::new(false),
            wanted: RwSignal::default(),
            to_edit: RwSignal::default(),
            unread: RwSignal::default(),
            insert: RwSignal::new(None),
            questions: RwSignal::default(),
            refused: RwSignal::new(None),
            aim: RwSignal::new(None),
            children: RwSignal::default(),
            child_messages: RwSignal::default(),
            note: RwSignal::new(None),
            elsewhere,
            field: NodeRef::new(),
            at_bottom: RwSignal::new(true),
            scroller: NodeRef::new(),
            list: NodeRef::new(),
            inner: StoredValue::new_local(Rc::new(RefCell::new(Inner {
                stick: true,
                ..Inner::default()
            }))),
        }
    }

    pub fn is_session(self, id: &str) -> bool {
        self.session
            .try_with_value(|session| session == id)
            .unwrap_or(false)
    }

    /// `None` once the session has been left; late responses end here.
    fn with<T>(self, f: impl FnOnce(&mut Inner) -> T) -> Option<T> {
        let inner = self.inner.try_get_value()?;
        let mut inner = inner.borrow_mut();
        Some(f(&mut inner))
    }

    pub fn link(self) -> Option<Link> {
        self.with(|inner| inner.link.clone()).flatten()
    }

    fn start(self) {
        let path = format!(
            "/ws/chat/{}",
            crate::route::encode(&self.session.get_value())
        );
        let link = self.cockpit.settings.with_value(|settings| {
            Link::open(settings, &path, true, move |_, event| self.on_link(event))
        });
        self.with(|inner| inner.link = Some(link.clone()));
        let link = StoredValue::new_local(link);
        on_cleanup(move || link.with_value(Link::close));
        on_wake(move |force| {
            self.flush();
            link.with_value(|link| link.kick(force));
        });
    }

    fn on_link(self, event: LinkEvent) {
        match event {
            LinkEvent::Open => {
                self.connected.set(true);
                self.doing.connected();
                self.stopping.set(false);
                let request = self.with(|inner| {
                    inner.queue.clear();
                    inner.timeline.connected();
                    inner.synced = false;
                    inner.request
                });
                spawn_local(async move {
                    sleep(FIRST_FRAME_MS).await;
                    if self.with(|inner| !inner.synced && Some(inner.request) == request)
                        == Some(true)
                    {
                        self.sync();
                    }
                });
            }
            LinkEvent::Text(text) => {
                let Ok(frame) = serde_json::from_str::<ChatFrame>(&text) else {
                    return;
                };
                self.doing.note(&frame);
                if let ChatEvent::Working { tasks } = frame.event {
                    self.working.set(tasks);
                    return;
                }
                // The first frame proves the daemon has subscribed this socket, so
                // nothing can fall between the history response and the live frames.
                let first = self.with(|inner| {
                    inner.queue.push(frame);
                    !inner.synced
                });
                if first == Some(true) {
                    self.sync();
                }
                self.schedule_flush();
            }
            LinkEvent::Binary(_) => {}
            LinkEvent::Down { .. } => {
                self.connected.set(false);
                // The request to stop may not have arrived; the replay will tell.
                self.stopping.set(false);
                self.with(|inner| inner.pending_lost = inner.pending.is_some());
                // Still show what is on disk when only the socket is unavailable.
                if self.phase.get_untracked() == Phase::Loading {
                    self.load_tail();
                }
            }
        }
    }

    fn sync(self) {
        self.with(|inner| {
            inner.synced = true;
            inner.loading = false;
        });
        self.load_tail();
        let request = self.with(|inner| inner.request);
        spawn_local(async move {
            sleep(HISTORY_WAIT_MS).await;
            // After a network loss the request can hang on a dead connection of the
            // browser. A chat already on screen goes on without it; history merges later.
            if request.is_some()
                && self.with(|inner| inner.request) == request
                && self.phase.get_untracked() == Phase::Ready
            {
                self.flush();
                self.feed(Timeline::release);
            }
        });
    }

    pub fn retry(self) {
        self.phase.set(Phase::Loading);
        self.load_tail();
    }

    /// The transcript changed. During a run of ours that is our own output.
    pub fn disk_changed(self) {
        if !self.running.get_untracked() {
            self.load_tail();
        }
    }

    fn load_tail(self) {
        let request = self.with(|inner| {
            if inner.loading {
                inner.load_again = true;
                return None;
            }
            inner.loading = true;
            inner.load_again = false;
            inner.request += 1;
            Some(inner.request)
        });
        let Some(request) = request.flatten() else {
            return;
        };
        let settings = self.cockpit.settings.get_value();
        let session = self.session.get_value();
        spawn_local(async move {
            let result = api::history(&settings, &session, None).await;
            if self.with(|inner| inner.request == request) != Some(true) {
                return;
            }
            // Frames that arrived before the response go first.
            self.flush();
            self.take_tail(session, result);
            sleep(REFRESH_GAP_MS).await;
            let again = self.with(|inner| {
                let current = inner.request == request;
                if current {
                    inner.loading = false;
                }
                current && inner.load_again
            });
            if again == Some(true) {
                self.load_tail();
            }
        });
    }

    fn take_tail(self, session_id: String, result: Result<HistoryPage, Failure>) {
        let page = match result {
            Ok(page) => page,
            // A new chat has no transcript until its first prompt.
            Err(Failure::NotFound) => HistoryPage {
                agent: Default::default(),
                session_id,
                items: vec![],
                prev_cursor: None,
                completed_run_id: None,
                model: None,
                context: None,
            },
            Err(failure) => {
                self.cockpit.check(&failure);
                self.feed(Timeline::release);
                if self.phase.get_untracked() == Phase::Loading {
                    self.phase.set(Phase::Failed(failure.message()));
                }
                return;
            }
        };
        self.keep_position();
        self.codex.set(page.agent == protocol::Agent::Codex);
        self.feed(|timeline| timeline.merge_tail(page));
        if self.phase.get_untracked() != Phase::Ready && self.entries.with_untracked(Vec::is_empty)
        {
            self.start_from_last_choice();
        }
        self.phase.set(Phase::Ready);
        self.update_older();
        let message = self.with(|inner| {
            let attempt = inner.link.as_ref().map(Link::attempt);
            let lost = inner.pending.clone().filter(|_| inner.pending_lost);
            lost.filter(|lost| matches!(lost, Pending::Message(..)))
                .map(|lost| (lost, attempt))
        });
        let Some((message, attempt)) = message.flatten() else {
            return self.give_up();
        };
        spawn_local(async move {
            sleep(REPLAY_MS).await;
            let same = self.with(|inner| {
                inner.pending.as_ref() == Some(&message)
                    && inner.link.as_ref().map(Link::attempt) == attempt
            });
            if same == Some(true) && self.connected.get_untracked() {
                self.give_up();
            }
        });
    }

    /// Whatever was on its way when the connection dropped has not arrived.
    fn give_up(self) {
        let lost = self.with(|inner| {
            std::mem::take(&mut inner.pending_lost) && inner.pending.take().is_some()
        });
        if lost == Some(true) {
            self.sending.set(false);
            self.rejected.set(Some(
                "The connection dropped before delivery. Your text is still here.".into(),
            ));
        }
    }

    // How to run prompts. A chat keeps its own choice; without one it follows the user's
    // agent settings, except that a new chat starts from what was used last.

    fn follow_choice(self) {
        let session = self.session.get_value();
        self.show_choice(choices::of(&session).unwrap_or_default());
        // Remember the defaults we last applied. Changing a role or renaming
        // the cluster should not undo an override in this chat.
        Effect::new(move |_| {
            let id = self.session.get_value();
            let Some(member) = self.cockpit.brain.member(&id) else {
                return;
            };
            let key = format!("brain.{id}");
            let previous = choices::of(&key);
            if previous.as_ref() == Some(&member.options) {
                return;
            }
            choices::save(&key, &member.options);
            if self.known_choice.get_value() == self.cockpit.choice.get_untracked()
                && let Some(choice) = cluster_choice(choices::of(&id), previous, member.options)
            {
                choices::save(&id, &choice);
                self.show_choice(choice);
            }
        });
        Effect::new(move || {
            let mut choice = self.cockpit.choice.get();
            if self.phase.get() != Phase::Ready {
                return;
            }
            let offered = if self.codex.get() {
                self.cockpit
                    .codex_models
                    .with(|models| models.as_ref().map(|m| choices::codex(choice.clone(), m)))
            } else {
                self.cockpit.options.with(|options| {
                    options
                        .as_ref()
                        .map(|o| choices::offered(choice.clone(), o))
                })
            };
            if let Some(offered) = offered
                && offered != choice
            {
                self.cockpit.choice.set(offered.clone());
                choice = offered;
            }
            if self.known_choice.with_value(|known| *known != choice) {
                choices::save(&session, &choice);
                self.known_choice.set_value(choice);
            }
        });
    }

    fn start_from_last_choice(self) {
        let chosen = self
            .known_choice
            .with_value(|known| *known != self.cockpit.choice.get_untracked());
        if !chosen
            && self
                .session
                .with_value(|session| choices::of(session))
                .is_none()
            && let Some(last) = choices::last(self.codex.get_untracked())
        {
            self.show_choice(last);
        }
    }

    fn show_choice(self, choice: RunOptions) {
        self.known_choice.set_value(choice.clone());
        self.cockpit.choice.set(choice);
    }

    fn update_older(self) {
        let more = self.with(|inner| inner.timeline.prev_cursor().is_some()) == Some(true);
        self.older
            .set(if more { Older::Available } else { Older::None });
    }

    pub fn load_older(self) {
        if !matches!(self.older.get_untracked(), Older::Available | Older::Failed) {
            return;
        }
        let Some(cursor) = self.with(|inner| inner.timeline.prev_cursor()).flatten() else {
            return;
        };
        self.older.set(Older::Loading);
        let settings = self.cockpit.settings.get_value();
        let session = self.session.get_value();
        spawn_local(async move {
            let result = api::history(&settings, &session, Some(cursor)).await;
            if self.is_gone() {
                return;
            }
            match result {
                Ok(page) => {
                    self.keep_position();
                    self.feed(|timeline| timeline.prepend(cursor, page));
                    self.update_older();
                }
                Err(failure) => {
                    self.cockpit.check(&failure);
                    self.older.set(Older::Failed);
                }
            }
        });
    }

    fn is_gone(self) -> bool {
        self.with(|_| ()).is_none()
    }

    /// Frames are applied once per painted frame, however fast they arrive.
    fn schedule_flush(self) {
        if self.with(|inner| std::mem::replace(&mut inner.flush_scheduled, true)) != Some(false) {
            return;
        }
        if is_hidden() {
            // Animation frames stop in background tabs.
            spawn_local(async move {
                sleep(HIDDEN_FLUSH_MS).await;
                self.flush();
            });
        } else {
            request_animation_frame(move || self.flush());
        }
    }

    fn flush(self) {
        let queue = self.with(|inner| {
            inner.flush_scheduled = false;
            std::mem::take(&mut inner.queue)
        });
        if let Some(queue) = queue.filter(|queue| !queue.is_empty()) {
            self.feed(|timeline| {
                let mut all = Changes::default();
                let now = Some(now_ms());
                for frame in queue {
                    let changes = timeline.receive(frame, now);
                    all.structure |= changes.structure;
                    all.tasks |= changes.tasks;
                    all.replied |= changes.replied;
                    all.context |= changes.context;
                    all.waiting |= changes.waiting;
                    all.questions |= changes.questions;
                    all.closed.extend(changes.closed);
                    all.refused.extend(changes.refused);
                    all.prompts.extend(changes.prompts);
                    all.messages.extend(changes.messages);
                    all.unread.extend(changes.unread);
                    all.withdrawn.extend(changes.withdrawn);
                    all.read.extend(changes.read);
                    all.unchanged.extend(changes.unchanged);
                    all.rejections.extend(changes.rejections);
                    all.finished = changes.finished.or(all.finished);
                    all.usage = changes.usage.or(all.usage);
                }
                all
            });
        }
    }

    fn feed(self, f: impl FnOnce(&mut Timeline) -> Changes) {
        let Some((changes, entries, tasks, replied, context, waiting, questions, running)) = self
            .with(|inner| {
                let timeline = &mut inner.timeline;
                let changes = f(timeline);
                let entries = changes.structure.then(|| timeline.entries());
                let tasks = changes.tasks.then(|| timeline.tasks());
                let replied = changes.replied.then(|| timeline.replied());
                let context = changes.context.then(|| timeline.context());
                let waiting = changes.waiting.then(|| timeline.waiting());
                let questions = changes.questions.then(|| timeline.questions());
                (
                    changes,
                    entries,
                    tasks,
                    replied,
                    context,
                    waiting,
                    questions,
                    timeline.running(),
                )
            })
        else {
            return;
        };
        if let Some(entries) = entries {
            let chunks = self.with(|inner| inner.chunks.update(&entries));
            self.entries.set(entries);
            if let Some(chunks) = chunks.flatten() {
                self.chunks.set(chunks);
            }
            self.rest_groups();
        }
        if let Some(tasks) = tasks {
            self.tasks.set(tasks);
        }
        if let Some(replied) = replied {
            self.replied.set(replied);
        }
        if let Some(context) = context {
            self.context.set(context);
        }
        if let Some(usage) = changes.usage.clone() {
            self.cockpit.usage.set(usage);
        }
        if changes.finished.is_some() {
            self.finished.set(changes.finished);
        }
        if let Some(waiting) = waiting {
            self.waiting.set(waiting);
            let can_change = self.with(|inner| inner.timeline.can_change());
            self.can_change.set(can_change == Some(true));
        }
        self.settle_wanted(&changes);
        if let Some(questions) = questions {
            self.questions.set(questions);
        }
        self.report_closed(&changes.closed);
        for (id, reason) in &changes.refused {
            // Then its end is news on this device, too.
            self.with(|inner| inner.answered.remove(id));
            let open = self
                .questions
                .with_untracked(|open| open.iter().any(|question| question.id == *id));
            if open {
                self.refused.set(Some((id.clone(), reason.clone())));
            } else {
                self.tell(format!("Your answer did not count: {reason}"));
            }
        }
        self.confirm(&changes);
        self.take_back(changes.unread);
        if self.running.get_untracked() != running {
            self.running.set(running);
            self.stopping.set(false);
            if running {
                self.finished.set(None);
            } else {
                storage::set(&self.sent_key(), "");
                // Exchange the streamed entries for the ones on disk.
                self.load_tail();
                self.cockpit.refresh_sessions();
            }
        }
    }

    fn confirm(self, changes: &Changes) {
        let accepted = self.with(|inner| {
            let pending = inner.pending.as_ref()?;
            if pending.is_among(changes) {
                return Some((inner.pending.take()?, true));
            }
            if changes.rejections.is_empty() {
                return None;
            }
            Some((inner.pending.take()?, false))
        });
        if let Some((pending, accepted)) = accepted.flatten() {
            self.sending.set(false);
            match pending {
                _ if !accepted => {}
                Pending::Prompt(_) => self.accepted.update(|n| *n += 1),
                Pending::Message(..) => {
                    self.remember_sent(&changes.messages);
                    self.delivered.update(|n| *n += 1);
                }
            }
        }
        if let Some(reason) = changes.rejections.last() {
            self.rejected.set(Some(reason.clone()));
        }
    }

    /// Another device was faster, or Claude has given up on it.
    fn report_closed(self, closed: &[(String, QuestionOutcome)]) {
        let news = closed.iter().rfind(|(id, _)| {
            self.with(|inner| inner.answered.contains(id.as_str())) == Some(false)
        });
        let Some((_, outcome)) = news else { return };
        let news = match outcome {
            QuestionOutcome::Allowed => "Allowed on another device",
            QuestionOutcome::Denied => "Denied on another device",
            QuestionOutcome::Withdrawn => "That question is not open here any more",
        };
        self.tell(news.to_owned());
    }

    fn tell(self, news: String) {
        self.note.set(Some(news.clone()));
        spawn_local(async move {
            sleep(NEWS_MS).await;
            let _ = self.note.try_maybe_update(|note| {
                let same = note.as_ref() == Some(&news);
                if same {
                    *note = None;
                }
                (same, ())
            });
        });
    }

    /// Whether the answer is on its way. Until it is confirmed the question stays.
    pub fn answer(self, id: String, answer: Answer) -> bool {
        self.refused.set(None);
        let command = ChatCommand::Answer {
            id: id.clone(),
            answer,
        };
        if !self.send_command(&command) {
            return false;
        }
        self.with(|inner| inner.answered.insert(id.clone()));
        spawn_local(async move {
            sleep(PROMPT_TIMEOUT_MS).await;
            let is_open = self
                .questions
                .try_with_untracked(|open| open.iter().any(|question| question.id == id));
            let is_refused = self
                .refused
                .try_with_untracked(|refused| refused.as_ref().is_some_and(|(of, _)| *of == id));
            // No answer at all: the socket is dead without having noticed.
            if is_open == Some(true)
                && is_refused == Some(false)
                && let Some(link) = self.link()
            {
                link.kick(true);
            }
        });
        true
    }

    // The ids of messages sent from this device, so that only it takes back unread ones.
    // Kept in `localStorage`, as iPadOS often discards the page during a long run.

    fn sent_key(self) -> String {
        self.session
            .with_value(|session| format!("cockpit.sent.{session}"))
    }

    fn remember_sent(self, messages: &[LiveMessage]) {
        let key = self.sent_key();
        let mut ids = storage::get(&key).unwrap_or_default();
        for message in messages {
            ids += &message.id;
            ids.push('\n');
        }
        storage::set(&key, &ids);
    }

    fn take_back(self, mut unread: Vec<LiveMessage>) {
        if unread.is_empty() {
            return;
        }
        let sent = storage::get(&self.sent_key()).unwrap_or_default();
        unread.retain(|message| {
            let is_it = |id| id == message.id || Some(id) == message.was.as_deref();
            sent.lines().any(is_it)
        });
        if !unread.is_empty() {
            self.unread.set(unread);
        }
    }

    // The queue. A message counts as taken back only once the daemon says so: until then
    // Claude may read it, and it must not be sent twice.

    pub fn change_waiting(self, id: String, wanted: Wanted) {
        let command = match wanted {
            Wanted::Edit(_) | Wanted::Remove => ChatCommand::Withdraw { id: id.clone() },
            Wanted::SendNow => ChatCommand::SendNow { id: id.clone() },
        };
        if !self.send_command(&command) {
            self.tell(format!("Not connected to {}.", crate::host::current().name));
            return;
        }
        self.wanted.update(|all| {
            all.insert(id.clone(), wanted);
        });
        spawn_local(async move {
            // Without a connection nothing can be known. The replay after it tells the rest.
            loop {
                sleep(CHANGE_TIMEOUT_MS).await;
                match self.connected.try_get_untracked() {
                    None => return,
                    Some(true) => break,
                    Some(false) => {}
                }
            }
            sleep(CHANGE_TIMEOUT_MS).await;
            let left = self.wanted.try_maybe_update(|all| {
                let left = all.remove(&id);
                (left.is_some(), left)
            });
            let Some(Some(wanted)) = left else { return };
            let waits = |all: &Vec<LiveMessage>| all.iter().any(|message| message.id == id);
            match wanted {
                _ if self.waiting.with_untracked(waits) => {
                    self.tell("That did not work. Try again.".into());
                }
                // The run is over and its answer was missed. Rather twice than lost.
                Wanted::Edit(message) => {
                    self.to_edit.update(|all| all.push(message));
                    self.note
                        .set(Some("This may already have been read".into()));
                }
                _ => {}
            }
        });
    }

    fn settle_wanted(self, changes: &Changes) {
        if self.wanted.with_untracked(HashMap::is_empty) {
            return;
        }
        let take = |id: &String| {
            self.wanted.try_maybe_update(|all| {
                let wanted = all.remove(id);
                (wanted.is_some(), wanted)
            })
        };
        for id in &changes.withdrawn {
            if let Some(Some(Wanted::Edit(message))) = take(id) {
                self.to_edit.update(|all| all.push(message));
            }
        }
        for id in &changes.read {
            if let Some(Some(Wanted::Edit(_) | Wanted::Remove)) = take(id) {
                self.tell("This has already been read".into());
            }
        }
        for (id, reason) in &changes.unchanged {
            if let Some(Some(_)) = take(id) {
                self.tell(reason.clone());
            }
        }
        // One that is to be read at once has another id by now, and what the run left unread
        // comes back by itself.
        let gone = |id: &String| {
            let is_it = |message: &LiveMessage| message.was.as_ref() == Some(id);
            self.waiting.with_untracked(|all| all.iter().any(is_it))
                || changes.unread.iter().any(|message| message.id == *id)
        };
        let settled = self.wanted.with_untracked(|all| {
            all.keys()
                .filter(|id| gone(id))
                .cloned()
                .collect::<Vec<_>>()
        });
        for id in &settled {
            take(id);
        }
    }

    /// Whether a message is on its way back into the prompt box.
    pub fn is_fetching(self) -> bool {
        self.wanted
            .with(|all| all.values().any(|wanted| matches!(wanted, Wanted::Edit(_))))
    }

    /// Whether Claude can pass something on to this subagent. Tracks the answer.
    pub fn reaches(self, key: &str) -> bool {
        let is_open = |task: &TaskInfo| task.key == key && takes_messages(task);
        self.running.get() && self.tasks.with(|tasks| tasks.iter().any(is_open))
    }

    /// Says something to Claude, or through it to a subagent, during a run.
    pub fn message(self, text: String, images: Vec<String>, to: Option<String>) {
        let pending = Pending::Message(to.clone(), signature(&text, &images));
        self.deliver(&ChatCommand::Message { text, images, to }, pending);
    }

    pub fn send(self, text: String, images: Vec<String>) {
        let pending = Pending::Prompt(signature(&text, &images));
        let options = self.cockpit.choice.get_untracked();
        let command = ChatCommand::Prompt {
            folder: self.folder.get_value(),
            text,
            options: options.clone(),
            images,
        };
        if self.deliver(&command, pending) {
            self.session
                .with_value(|session| choices::used(session, &options, self.codex.get_untracked()));
            self.jump_to_latest();
        }
    }

    fn deliver(self, command: &ChatCommand, pending: Pending) -> bool {
        self.rejected.set(None);
        if !self.send_command(command) {
            self.rejected.set(Some(format!(
                "Not connected to {}.",
                crate::host::current().name
            )));
            return false;
        }
        self.sending.set(true);
        self.with(|inner| {
            inner.pending = Some(pending.clone());
            inner.pending_lost = false;
        });
        spawn_local(async move {
            sleep(PROMPT_TIMEOUT_MS).await;
            // No answer at all: the socket is dead without having noticed.
            let stuck = self.with(|inner| {
                inner
                    .link
                    .clone()
                    .filter(|_| inner.pending.as_ref() == Some(&pending))
            });
            if let Some(link) = stuck.flatten() {
                link.kick(true);
            }
        });
        true
    }

    pub fn stop(self) {
        if !self.send_command(&ChatCommand::Abort) {
            return;
        }
        self.stopping.set(true);
        let stop = self.with(|inner| {
            inner.stops += 1;
            inner.stops
        });
        spawn_local(async move {
            sleep(STOP_TIMEOUT_MS).await;
            let current = self.with(|inner| inner.stops);
            if current.is_none() || current != stop || !self.stopping.get_untracked() {
                return;
            }
            // The run should have ended by now: the socket is dead without having noticed.
            self.stopping.set(false);
            if let Some(link) = self.link() {
                link.kick(true);
            }
        });
    }

    fn send_command(self, command: &ChatCommand) -> bool {
        let Ok(json) = serde_json::to_string(command) else {
            return false;
        };
        self.link().is_some_and(|link| link.send_text(&json))
    }

    // Scrolling. The view sticks to the bottom until the reader scrolls up; otherwise
    // the entry at the top of the view stays where it is while the list changes.

    pub fn item_id(self, key: u64) -> Option<String> {
        self.with(|inner| inner.timeline.id_for(key)).flatten()
    }

    fn follow_match(self) {
        let jump = crate::library::library().jump;
        Effect::new(move || {
            let Some((session, item)) = jump.get() else {
                return;
            };
            if !self.is_session(&session) || self.phase.get() != Phase::Ready {
                return;
            }
            self.entries.track();
            if let Some(key) = self.with(|inner| inner.timeline.key_for(&item)).flatten() {
                jump.set(None);
                self.release_bottom();
                request_animation_frame(move || {
                    if self.is_gone() {
                        return;
                    }
                    if let Some(row) = document().get_element_by_id(&format!("message-{key}")) {
                        row.scroll_into_view();
                        let _ = row.set_attribute("data-found", "");
                        spawn_local(async move {
                            sleep(3000).await;
                            let _ = row.remove_attribute("data-found");
                        });
                    }
                });
            } else {
                match self.older.get() {
                    Older::Available => self.load_older(),
                    Older::Loading => (),
                    _ => {
                        jump.set(None);
                        self.rejected.set(Some(
                            "Could not find that message. Try the search again.".into(),
                        ));
                    }
                }
            }
        });
    }

    pub fn jump_to_latest(self) {
        self.with(|inner| inner.stick = true);
        self.settle_scroll();
    }

    /// Expanding a row should not scroll it away.
    pub fn release_bottom(self) {
        self.with(|inner| inner.stick = false);
    }

    fn settle_scroll(self) {
        let Some(scroller) = self.scroller.get_untracked() else {
            return;
        };
        let bottom = scroller.scroll_height() - scroller.client_height();
        if self.with(|inner| inner.stick) == Some(true) {
            scroller.set_scroll_top(bottom);
        }
        let top = scroller.scroll_top();
        self.with(|inner| inner.last_top = top);
        self.set_at_bottom(bottom - top <= AT_BOTTOM_PX);
        if bottom <= 0 && self.older.get_untracked() == Older::Available {
            self.load_older();
        }
    }

    fn set_at_bottom(self, at_bottom: bool) {
        if self.at_bottom.get_untracked() != at_bottom {
            self.at_bottom.set(at_bottom);
        }
    }

    fn on_scroll(self) {
        let Some(scroller) = self.scroller.get_untracked() else {
            return;
        };
        let top = scroller.scroll_top();
        let at_bottom = scroller.scroll_height() - scroller.client_height() - top <= AT_BOTTOM_PX;
        let moved_up = self.with(|inner| {
            let moved_up = top < inner.last_top;
            inner.last_top = top;
            if at_bottom {
                inner.stick = true;
            } else if moved_up {
                inner.stick = false;
            }
            moved_up
        });
        self.set_at_bottom(at_bottom);
        if moved_up == Some(true)
            && top < LOAD_OLDER_PX
            && self.older.get_untracked() == Older::Available
        {
            self.load_older();
        }
    }

    /// Lets the browser skip groups out of view, which keeps long chats fast in Safari. Only
    /// after they have been laid out once: it then knows their height, and nothing jumps.
    fn rest_groups(self) {
        if self.with(|inner| std::mem::replace(&mut inner.rest_scheduled, true)) != Some(false) {
            return;
        }
        spawn_local(async move {
            sleep(REST_AFTER_MS).await;
            self.with(|inner| inner.rest_scheduled = false);
            let Some(list) = self.list.try_get_untracked().flatten() else {
                return;
            };
            // Nothing is laid out in a background tab.
            if is_hidden() {
                return;
            }
            let groups = list.children();
            // The last one may be growing.
            for group in (0..groups.length().saturating_sub(1)).filter_map(|i| groups.item(i)) {
                if !group.has_attribute(RESTING) {
                    let _ = group.set_attribute(RESTING, "");
                }
            }
        });
    }

    /// Another width means other heights.
    fn on_resize(self) {
        if let Some(list) = self.list.get_untracked() {
            let width = list.client_width();
            let before = self.with(|inner| std::mem::replace(&mut inner.width, width));
            if before.is_some_and(|before| before != 0 && before != width) {
                let groups = list.children();
                for group in (0..groups.length()).filter_map(|i| groups.item(i)) {
                    let _ = group.remove_attribute(RESTING);
                }
                self.rest_groups();
            }
        }
        self.settle_scroll();
    }

    /// Call before changing entries above the view; restores the offset before paint.
    fn keep_position(self) {
        if self.with(|inner| inner.stick) != Some(false) {
            return;
        }
        let (Some(scroller), Some(list)) =
            (self.scroller.get_untracked(), self.list.get_untracked())
        else {
            return;
        };
        let top = scroller.get_bounding_client_rect().top();
        let first_in_view = |parent: &Element| {
            let children = parent.children();
            (0..children.length())
                .filter_map(|i| children.item(i))
                .find(|child| child.get_bounding_client_rect().bottom() > top)
        };
        let Some(anchor) = first_in_view(&list).and_then(|chunk| first_in_view(&chunk)) else {
            return;
        };
        let before = anchor.get_bounding_client_rect().top();
        request_animation_frame(move || {
            if anchor.is_connected() {
                let shift = anchor.get_bounding_client_rect().top() - before;
                scroller.set_scroll_top(scroller.scroll_top() + shift.round() as i32);
                self.with(|inner| inner.last_top = scroller.scroll_top());
            }
        });
    }
}

/// Copy buttons are part of rendered Markdown, so one listener serves them all.
pub fn on_copy_click(event: ev::MouseEvent) {
    let target = event
        .target()
        .and_then(|target| target.dyn_into::<Element>().ok());
    let Some(button) = target.and_then(|t| t.closest("button[data-copy]").ok().flatten()) else {
        return;
    };
    let code = button
        .closest(".code")
        .ok()
        .flatten()
        .and_then(|b| b.query_selector("pre").ok().flatten());
    let Some(text) = code.and_then(|code| code.text_content()) else {
        return;
    };
    copy_text(text, move |copied| {
        button.set_text_content(Some(if copied { "Copied" } else { "Copy failed" }));
        spawn_local(async move {
            sleep(1_500).await;
            button.set_text_content(Some("Copy"));
        });
    });
}

#[component]
pub fn ChatView(folder: String, session: String) -> impl IntoView {
    let files = expect_context::<crate::files::Files>();
    let picture = RwSignal::new(None);
    let place = StoredValue::new((folder.clone(), session.clone()));
    let click = move |event: ev::MouseEvent| {
        if let Some(target) = event.target().and_then(|t| t.dyn_into::<Element>().ok())
            && let Ok(Some(button)) = target.closest("button[data-file]")
            && let Some(path) = button.get_attribute("data-file")
        {
            event.prevent_default();
            if crate::attachments::is_picture(&path) {
                picture.set(Some(path));
            } else if protocol::is_document(&path) {
                let (folder, session) = place.get_value();
                files.open_named_page(folder, session, path);
            } else {
                files.open_reference(&path);
            }
        } else {
            on_copy_click(event);
        }
    };
    let cockpit = use_cockpit();
    let chat = Chat::new(cockpit, folder.clone(), session.clone());
    provide_context(chat);
    cockpit.chat.set_value(Some(chat));
    on_cleanup(move || {
        let _ = cockpit.chat.try_update_value(|current| {
            if current.is_some_and(|current| current.session == chat.session) {
                *current = None;
            }
        });
    });
    chat.follow_choice();
    chat.follow_match();
    // A tree click can switch sessions. Wait for the matching chat and
    // its agent identity before opening its child's transcript.
    Effect::new(move || {
        if chat.phase.get() == Phase::Ready
            && let Some((id, stack)) = cockpit.brain.open_child.get()
            && chat.is_session(&id)
            && cockpit
                .route
                .with(|route| route.session.as_ref() == Some(&id))
        {
            cockpit.brain.open_child.set(None);
            chat.children.set(stack);
        }
    });
    chat.start();

    Effect::new(move || {
        if let (Some(scroller), Some(list)) = (chat.scroller.get(), chat.list.get()) {
            on_resize(&[&scroller, &list], move || chat.on_resize());
        }
    });

    let is_empty = move || chat.phase.get() == Phase::Ready && chat.entries.with(Vec::is_empty);

    view! {
        <section class="chat" aria-label="Chat">
            <For each=move ||chat.children.get() key=|task|task.key.clone() let:task>
                <crate::child::ChildView chat=chat task=task />
            </For>
            <div class="view">
                <div class="scroller" node_ref=chat.scroller role="region" aria-label="Conversation" tabindex="0" on:scroll=move |_| chat.on_scroll()>
                    <div class="column">
                        <div class="older">
                            {move || match chat.older.get() {
                                Older::None => ().into_any(),
                                Older::Loading => view! { <span class="muted">"Loading earlier messages\u{2026}"</span> }.into_any(),
                                state => view! {
                                    <button type="button" class="button is-quiet" on:click=move |_| chat.load_older()>
                                        {if state == Older::Failed { "Could not load. Try again" } else { "Load earlier messages" }}
                                    </button>
                                }.into_any(),
                            }}
                        </div>
                        {move || match chat.phase.get() {
                            Phase::Loading => view! {
                                <div class="skeleton" aria-hidden="true"><i></i><i></i><i></i></div>
                            }.into_any(),
                            Phase::Failed(reason) => view! {
                                <div class="empty">
                                    <h2>"This chat could not be loaded"</h2>
                                    <p>{reason}<crate::host::OfflineLink /></p>
                                    <button type="button" class="button" on:click=move |_| chat.retry()>"Try again"</button>
                                </div>
                            }.into_any(),
                            Phase::Ready => ().into_any(),
                        }}
                        <Show when=is_empty>
                            <div class="empty">
                                <h2>"New chat in " {chat.folder.get_value()}</h2>
                                <p>{move || if chat.codex.get() { "Codex" } else { "Claude Code" }} " starts in this folder when you send the first message."</p>
                            </div>
                        </Show>
                        <div class="entries" node_ref=chat.list on:click=click>
                            <For each=move || chat.chunks.get() key=|chunk| chunk.id let:chunk>
                                <div
                                    class="chunk"
                                    class:is-led={let line = chunk.line.clone(); move || line.get().0}
                                    class:is-followed=move || chunk.line.get().1
                                >
                                    <For each=move || chunk.rows.get() key=|entry| entry.key let:entry>
                                        <EntryView entry=entry primary=true />
                                    </For>
                                </div>
                            </For>
                        </div>
                        <StatusLine chat=chat />
                    </div>
                </div>
                <Show when=move || !chat.at_bottom.get()>
                    <button type="button" class="jump" on:click=move |_| chat.jump_to_latest()>
                        <Icon glyph=Glyph::ArrowDown /> "Latest"
                    </button>
                </Show>
            </div>
            <crate::attachments::NamedPicture folder=folder.clone() session=session.clone() wanted=picture />
            <Composer
                chat=chat
                folder=folder
                session=session
                online=Signal::derive(move || cockpit.connection.get() == Connection::Online)
            />
        </section>
    }
}

fn cluster_choice(
    local: Option<RunOptions>,
    previous: Option<RunOptions>,
    defaults: RunOptions,
) -> Option<RunOptions> {
    let Some(mut local) = local else {
        return Some(defaults);
    };
    let previous = previous.unwrap_or_default();
    if previous.model == defaults.model && previous.effort == defaults.effort {
        return None;
    }
    local.model = defaults.model;
    local.effort = defaults.effort;
    Some(local)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_changes_keep_chat_overrides_until_the_defaults_change() {
        let saved = RunOptions {
            model: Some("sonnet".into()),
            effort: Some("low".into()),
            ..Default::default()
        };
        let mut local = RunOptions {
            model: Some("opus".into()),
            ask_first: true,
            plan: true,
            ..Default::default()
        };
        // Attaching an existing chat or changing a role.
        assert_eq!(
            cluster_choice(Some(local.clone()), None, RunOptions::default()),
            None
        );
        assert_eq!(
            cluster_choice(Some(local.clone()), Some(saved.clone()), saved.clone()),
            None
        );
        // Configuring its lead from another device.
        let choice = cluster_choice(
            Some(local.clone()),
            Some(RunOptions::default()),
            saved.clone(),
        );
        local.model.clone_from(&saved.model);
        local.effort.clone_from(&saved.effort);
        assert_eq!(choice, Some(local));
        assert_eq!(cluster_choice(None, None, saved.clone()), Some(saved));
    }
}
