//! What happened while nobody was looking: runs that ended and chats that began to wait.
//! Kept here, so that a device that was away can ask for it. The file has names and titles
//! only, never what was said in a chat.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    routing::get,
};
use protocol::{
    Agent, ChatRef, DashboardEvent, Happened, JournalEntry, Notices, QuestionOutcome, RunEnd,
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::{Receiver, error::RecvError};
use uuid::Uuid;

use crate::{
    folders,
    routes::{Reply, blocking, parsed},
    state::{AppState, Shared, lock, now_ms, read_private, write_private},
};

/// The oldest go first.
const MAX_ENTRIES: usize = 400;
const KEEP_MS: u64 = 14 * 24 * 60 * 60 * 1000;
/// Of one chat, so that one that runs all day does not push out the others.
const MAX_OF_ONE: usize = 8;

/// `journal.json` in the state directory.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Saved {
    /// In the order in which they were noted.
    entries: Vec<JournalEntry>,
    /// The commit that was installed on each kind of host when it last started.
    installed: BTreeMap<String, String>,
    notices: Notices,
}

pub struct Journal {
    path: PathBuf,
    saved: Mutex<Saved>,
    writer: Mutex<()>,
}

/// What an entry is about, for [`MAX_OF_ONE`].
fn subject(what: &Happened) -> Option<String> {
    match what {
        Happened::Run { chat, .. } => Some(format!("run {}", chat.session_id)),
        Happened::Question { chat, .. } => Some(format!("question {}", chat.session_id)),
        _ => None,
    }
}

impl Journal {
    pub fn load(state_dir: &Path) -> Self {
        let path = state_dir.join("journal.json");
        let mut saved: Saved = read_private(&path);
        saved.trim(now_ms());
        Self {
            saved: Mutex::new(saved),
            path,
            writer: Mutex::default(),
        }
    }

    fn add(&self, at_ms: u64, what: Happened) {
        let mut saved = lock(&self.saved);
        saved.entries.push(JournalEntry {
            at_ms,
            what,
            needs_you: false,
        });
        saved.trim(at_ms);
    }

    /// Returns whether the question is in here.
    fn close_question(&self, id: &str, at_ms: u64, was_answered: bool) -> bool {
        let mut saved = lock(&self.saved);
        let open = saved
            .entries
            .iter_mut()
            .rev()
            .find_map(|entry| match &mut entry.what {
                Happened::Question {
                    question_id,
                    closed_ms: closed_ms @ None,
                    answered,
                    ..
                } if question_id == id => Some((closed_ms, answered)),
                _ => None,
            });
        let Some((closed_ms, answered)) = open else {
            return false;
        };
        *closed_ms = Some(at_ms);
        *answered = was_answered;
        true
    }

    /// What was noted after `since_ms`, the newest first.
    fn since(&self, since_ms: u64) -> Vec<JournalEntry> {
        let saved = lock(&self.saved);
        let newer = saved.entries.iter().filter(|entry| entry.at_ms > since_ms);
        let mut entries: Vec<_> = newer.cloned().collect();
        // What was noted last is last, also if the clock was set back in between.
        entries.reverse();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.at_ms));
        entries
    }

    /// Blocking.
    fn persist(&self) -> std::io::Result<()> {
        let _writer = lock(&self.writer);
        let saved = lock(&self.saved).clone();
        write_private(&self.path, &serde_json::to_vec(&saved)?)
    }
}

impl Saved {
    fn trim(&mut self, now: u64) {
        let oldest = now.saturating_sub(KEEP_MS);
        self.entries.retain(|entry| entry.at_ms >= oldest);
        if let Some(subject) = self.entries.last().and_then(|last| subject(&last.what)) {
            let same = |entry: &JournalEntry| subject_is(&entry.what, &subject);
            let mut extra = self.entries.iter().filter(|e| same(e)).count();
            self.entries.retain(|entry| {
                let goes = extra > MAX_OF_ONE && same(entry);
                extra -= usize::from(goes);
                !goes
            });
        }
        let extra = self.entries.len().saturating_sub(MAX_ENTRIES);
        self.entries.drain(..extra);
    }
}

fn subject_is(what: &Happened, wanted: &str) -> bool {
    subject(what).as_deref() == Some(wanted)
}

fn persist(state: &AppState) {
    if let Err(e) = state.journal.persist() {
        state.save_failed();
        tracing::warn!("cannot save {}: {e}", state.journal.path.display());
    }
}

/// Notes something and saves it, without holding anything up.
fn note(state: &Shared, make: impl FnOnce(&AppState) -> Option<Happened> + Send + 'static) {
    let (shared, at_ms) = (Arc::clone(state), now_ms());
    state.tasks.spawn_blocking(move || {
        if let Some(what) = make(&shared) {
            shared.journal.add(at_ms, what);
            persist(&shared);
        }
    });
}

/// A chat as the journal keeps it: with the name that somebody gave it, if any. Blocking.
fn chat(state: &AppState, folder: &str, id: Uuid) -> ChatRef {
    let session_id = id.to_string();
    let agent = state.chats.get(id).map(|chat| chat.agent);
    let task = state.brain.place(&session_id);
    let named = || {
        let path = folders::find_transcript(&state.config.projects_dir(), id)?;
        state.transcripts.name(&path).ok()?
    };
    ChatRef {
        folder: folder.to_owned(),
        title: match &task {
            Some(task) => Some(task.cluster.clone()),
            None => named(),
        },
        session_id,
        agent: agent.unwrap_or_default(),
        task,
    }
}

/// The title that the list of chats shows now. It is not kept, as it can be the beginning
/// of a prompt. Blocking.
fn listed_title(state: &AppState, chat: &ChatRef, id: Uuid) -> Option<String> {
    if chat.agent == Agent::Codex {
        let rows = state.codex_index.rows(&chat.folder);
        let row = rows
            .into_iter()
            .find(|row| row.session_id == chat.session_id);
        return row.map(|row| row.title);
    }
    let path = folders::find_transcript(&state.config.projects_dir(), id)?;
    state.transcripts.summary(&path).ok()?.title
}

/// Call at the end of a run that is news: not one that the user stopped, and not one of
/// a helper.
pub(crate) fn run_ended(state: &Shared, folder: &str, id: Uuid, started_ms: u64, end: RunEnd) {
    let folder = folder.to_owned();
    let duration_ms = now_ms().saturating_sub(started_ms);
    note(state, move |state| {
        Some(Happened::Run {
            chat: chat(state, &folder, id),
            end,
            duration_ms,
        })
    });
}

/// Whether an error of a run says that the usage limit of the agent is used up. As the page
/// tells it, in `timeline.rs`.
pub(crate) fn is_usage_limit(error: &str) -> bool {
    let error = error.to_lowercase().replace('\u{2019}', "'");
    [
        "usage limit",
        "you've hit your limit",
        "you've hit your session limit",
        "you've hit your weekly limit",
        "claude ai usage limit",
        "limit reached \u{b7} resets",
        "out of extra usage",
    ]
    .iter()
    .any(|words| error.contains(words))
}

/// Follows what the pages are told, as questions come from several places. One after the
/// other, so that the end of a question finds its beginning.
async fn keep(state: Shared, mut events: Receiver<DashboardEvent>) {
    loop {
        let event = tokio::select! {
            () = state.shutdown.cancelled() => return,
            event = events.recv() => match event {
                Ok(event) => event,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            },
        };
        let (shared, at_ms) = (Arc::clone(&state), now_ms());
        let noted = match event {
            DashboardEvent::QuestionAsked {
                folder,
                session_id,
                question_id,
                ..
            } => tokio::task::spawn_blocking(move || {
                let Some(id) = folders::parse_session_id(&session_id) else {
                    return;
                };
                let what = Happened::Question {
                    chat: chat(&shared, &folder, id),
                    question_id,
                    closed_ms: None,
                    answered: false,
                };
                shared.journal.add(at_ms, what);
                persist(&shared);
            }),
            DashboardEvent::QuestionClosed {
                question_id,
                outcome,
                ..
            } => tokio::task::spawn_blocking(move || {
                let answered = outcome != QuestionOutcome::Withdrawn;
                if shared.journal.close_question(&question_id, at_ms, answered) {
                    persist(&shared);
                }
            }),
            _ => continue,
        };
        let _ = noted.await;
    }
}

/// Call once, before anything runs.
pub(crate) fn begin(state: &Shared) {
    let events = state.events.subscribe();
    state.tasks.spawn(keep(Arc::clone(state), events));
}

#[derive(Deserialize)]
struct Since {
    since: Option<u64>,
}

/// `GET /api/journal?since=<ms>`
async fn list(
    State(state): State<Shared>,
    query: Result<Query<Since>, QueryRejection>,
) -> Reply<Vec<JournalEntry>> {
    let since = parsed(query)?.since.unwrap_or_default();
    blocking(move || Json(answer(&state, since))).await
}

/// The entries as they are now: with the present titles, and whether they still need the
/// user. Blocking.
fn answer(state: &AppState, since_ms: u64) -> Vec<JournalEntry> {
    let open: HashSet<String> = state.opened.usable().into_iter().map(|f| f.name).collect();
    let mut entries = state.journal.since(since_ms);
    entries.retain(|entry| folder(&entry.what).is_none_or(|folder| open.contains(folder)));
    let mut chats: HashMap<String, ChatRef> = HashMap::new();
    // Only the last run of a chat has a flag.
    let mut ran = HashSet::new();
    for entry in &mut entries {
        match &mut entry.what {
            Happened::Run { chat, .. } => {
                let Some(id) = present(state, &mut chats, chat) else {
                    continue;
                };
                let is_last = ran.insert(id);
                entry.needs_you = is_last && state.flags.get(id).is_some();
            }
            Happened::Question {
                chat,
                question_id,
                closed_ms,
                ..
            } => {
                let Some(id) = present(state, &mut chats, chat) else {
                    continue;
                };
                entry.needs_you = closed_ms.is_none() && still_asks(state, id, question_id);
            }
            _ => {}
        }
    }
    entries
}

/// The folder that has to be open for an entry to be of use.
fn folder(what: &Happened) -> Option<&str> {
    match what {
        Happened::Run { chat, .. } | Happened::Question { chat, .. } => Some(&chat.folder),
        _ => None,
    }
}

/// Brings a chat up to date, and gives its id.
fn present(
    state: &AppState,
    known: &mut HashMap<String, ChatRef>,
    chat: &mut ChatRef,
) -> Option<Uuid> {
    let id = folders::parse_session_id(&chat.session_id)?;
    let now = known.entry(chat.session_id.clone()).or_insert_with(|| {
        let mut now = chat.clone();
        // One that has left its task keeps what it was called then.
        if let Some(task) = state.brain.place(&chat.session_id) {
            now.title = Some(task.cluster.clone());
            now.task = Some(task);
        } else if chat.task.is_none()
            && let Some(title) = listed_title(state, chat, id)
        {
            now.title = Some(title);
        }
        now
    });
    (chat.title, chat.task) = (now.title.clone(), now.task.clone());
    Some(id)
}

fn still_asks(state: &AppState, id: Uuid, question: &str) -> bool {
    state.runner.session(id).waiting_for(question)
        || state.outside.of(id).iter().any(|open| open.id == question)
}

pub fn router() -> Router<Shared> {
    Router::new().route("/api/journal", get(list))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(session: &str) -> Happened {
        Happened::Run {
            chat: ChatRef {
                folder: "app".into(),
                session_id: session.into(),
                agent: Agent::Claude,
                title: None,
                task: None,
            },
            end: RunEnd::Finished,
            duration_ms: 1,
        }
    }

    fn question(id: &str) -> Happened {
        let Happened::Run { chat, .. } = run("chat") else {
            unreachable!()
        };
        Happened::Question {
            chat,
            question_id: id.into(),
            closed_ms: None,
            answered: false,
        }
    }

    fn sessions(entries: &[JournalEntry]) -> Vec<&str> {
        fn session(entry: &JournalEntry) -> &str {
            match &entry.what {
                Happened::Run { chat, .. } => &chat.session_id,
                _ => "",
            }
        }
        entries.iter().map(session).collect()
    }

    #[test]
    fn it_is_private_and_comes_back_after_a_restart() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::load(dir.path());
        let now = now_ms();
        journal.add(now - 2, run("a"));
        journal.add(now - 1, run("b"));
        journal.persist().unwrap();
        let mode = journal.path.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let journal = Journal::load(dir.path());
        assert_eq!(sessions(&journal.since(0)), ["b", "a"]);
        assert_eq!(sessions(&journal.since(now - 2)), ["b"]);
        assert!(journal.since(now).is_empty());
    }

    #[test]
    fn old_entries_go_and_the_number_is_limited() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::load(dir.path());
        let now = now_ms();
        journal.add(now - KEEP_MS - 1000, run("old"));
        journal.add(now - KEEP_MS + 60_000, run("kept"));
        journal.add(now, run("new"));
        assert_eq!(sessions(&journal.since(0)), ["new", "kept"]);
        // Those that were too old when the daemon started are not read at all.
        let aged = Saved {
            entries: vec![JournalEntry {
                at_ms: 5,
                what: run("ancient"),
                needs_you: false,
            }],
            ..Default::default()
        };
        write_private(&journal.path, &serde_json::to_vec(&aged).unwrap()).unwrap();
        assert!(Journal::load(dir.path()).since(0).is_empty());

        for n in 0..MAX_ENTRIES + 20 {
            journal.add(now + n as u64, run(&n.to_string()));
        }
        let all = journal.since(0);
        assert_eq!(all.len(), MAX_ENTRIES);
        let last = (MAX_ENTRIES + 19).to_string();
        assert_eq!(
            (sessions(&all)[0], sessions(&all)[MAX_ENTRIES - 1]),
            (&*last, "20")
        );
    }

    #[test]
    fn one_chat_does_not_push_out_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::load(dir.path());
        let now = now_ms();
        journal.add(now, run("quiet"));
        journal.add(now, question("q"));
        for n in 1..=MAX_OF_ONE as u64 + 30 {
            journal.add(now + n, run("busy"));
        }
        let all = journal.since(0);
        assert_eq!(all.len(), MAX_OF_ONE + 2);
        // The latest of the busy one, and all of the others.
        assert_eq!(all[0].at_ms, now + MAX_OF_ONE as u64 + 30);
        assert_eq!(sessions(&all[MAX_OF_ONE..]), ["", "quiet"]);
    }

    #[test]
    fn a_question_is_closed_once() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::load(dir.path());
        journal.add(now_ms(), question("q1"));
        journal.add(now_ms(), question("q2"));
        assert!(!journal.close_question("other", 7, true));
        assert!(journal.close_question("q1", now_ms(), true));
        assert!(!journal.close_question("q1", now_ms(), false));
        assert!(journal.close_question("q2", now_ms(), false));
        let closed: Vec<_> = journal
            .since(0)
            .into_iter()
            .map(|entry| entry.what)
            .collect();
        for (what, was_answered) in closed.iter().rev().zip([true, false]) {
            let Happened::Question {
                closed_ms,
                answered,
                ..
            } = what
            else {
                panic!("{what:?}")
            };
            assert!(closed_ms.is_some());
            assert_eq!(*answered, was_answered);
        }
    }

    #[test]
    fn limits_are_told_from_other_failures() {
        assert!(is_usage_limit(
            "You\u{2019}ve hit your session limit \u{b7} resets soon"
        ));
        assert!(is_usage_limit("The Codex usage limit has been reached."));
        assert!(!is_usage_limit("Context limit exceeded"));
        assert!(!is_usage_limit("Too many requests"));
    }

    #[test]
    fn a_file_of_a_newer_version_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_ms();
        let text = format!(r#"{{"entries":[{{"at_ms":{now},"kind":"later","x":1}}],"more":true}}"#);
        std::fs::write(dir.path().join("journal.json"), text).unwrap();
        let journal = Journal::load(dir.path());
        assert_eq!(journal.since(0)[0].what, Happened::Unknown);
        assert!(lock(&journal.saved).notices.terminal);
    }
}
