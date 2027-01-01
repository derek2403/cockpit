//! What the journal of the daemon says, as the rows of the summary.

use std::collections::HashMap;

use protocol::{
    Agent, ChatRef, Happened, JournalEntry, RunEnd, Scheduled, StepEnd, TaskRef, span_words,
};

use crate::icons::Glyph;

/// In the order in which they are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Group {
    Waits,
    Failed,
    Finished,
    Other,
}

impl Group {
    pub const ALL: [Self; 4] = [Self::Waits, Self::Failed, Self::Finished, Self::Other];

    pub fn name(self) -> &'static str {
        match self {
            Self::Waits => "Waits for you",
            Self::Failed => "Failed",
            Self::Finished => "Finished",
            Self::Other => "Other",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mark {
    Agent(Agent),
    Glyph(Glyph),
}

/// What a tap on a row opens.
#[derive(Debug, Clone, PartialEq)]
pub enum Go {
    Chat { folder: String, session: String },
    Task { folder: String, id: String },
    Schedule,
    Terminal { folder: Option<String>, number: u32 },
    Nothing,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub group: Group,
    pub mark: Mark,
    pub title: String,
    /// The folder or the task, if there is one.
    pub place: Option<String>,
    pub words: String,
    pub at_ms: u64,
    pub go: Go,
}

/// A scheduled prompt that was sent this long after its time was missed, as when the Mac
/// slept.
const LATE_MS: u64 = 5 * 60_000;

/// The rows for these entries, which come with the newest first. Of several runs of one chat,
/// and the like, the last one tells how things are.
pub fn rows(entries: Vec<JournalEntry>) -> Vec<Row> {
    let mut places = HashMap::new();
    let mut rows: Vec<(Row, u32)> = Vec::new();
    for entry in entries {
        let subject = subject(&entry);
        let Some(row) = row(entry) else { continue };
        match subject.as_ref().and_then(|subject| places.get(subject)) {
            Some(&index) => {
                let (_, count): &mut (Row, u32) = &mut rows[index];
                *count += 1;
            }
            None => {
                if let Some(subject) = subject {
                    places.insert(subject, rows.len());
                }
                rows.push((row, 1));
            }
        }
    }
    let told = rows.into_iter().map(|(mut row, count)| {
        if count > 1 {
            row.words += &format!(" \u{b7} the last of {count}");
        }
        row
    });
    told.collect()
}

/// Entries with the same subject share a row.
fn subject(entry: &JournalEntry) -> Option<String> {
    match &entry.what {
        Happened::Run { chat, .. } => Some(format!("run {}", chat.session_id)),
        // One that is open must not disappear behind another.
        Happened::Question { chat, .. } => {
            Some(format!("question {} {}", entry.needs_you, chat.session_id))
        }
        Happened::Step { step_id, .. } => Some(format!("step {step_id}")),
        Happened::Scheduled { job_id, .. } => Some(format!("job {job_id}")),
        Happened::Terminal {
            folder,
            number,
            program,
            ..
        } => Some(format!("terminal {number} {folder:?} {program}")),
        Happened::Updated { .. } | Happened::Unknown => None,
    }
}

fn row(entry: JournalEntry) -> Option<Row> {
    let JournalEntry {
        at_ms,
        what,
        needs_you,
    } = entry;
    let done = |group, mark, title, place, words, go| {
        Some(Row {
            group,
            mark,
            title,
            place,
            words,
            at_ms,
            go,
        })
    };
    match what {
        Happened::Run {
            chat,
            end,
            duration_ms,
        } => {
            let lasted = span_words(duration_ms);
            let (group, words) = match end {
                RunEnd::Finished if needs_you => (
                    Group::Finished,
                    format!("Finished after {lasted}, not opened yet"),
                ),
                RunEnd::Finished => (Group::Finished, format!("Finished after {lasted}")),
                RunEnd::Failed => (Group::Failed, format!("Failed after {lasted}")),
                RunEnd::Limit => (Group::Failed, "Stopped by the usage limit".into()),
            };
            let (mark, title, place, go) = of_chat(chat);
            done(group, mark, title, place, words, go)
        }
        Happened::Question {
            chat,
            closed_ms,
            answered,
            ..
        } => {
            let (group, words) = match (needs_you, answered) {
                (true, _) => (Group::Waits, "Waits for your answer"),
                (_, true) => (Group::Other, "Asked, and got an answer"),
                _ if closed_ms.is_some() => (Group::Other, "Asked, and went on without an answer"),
                _ => (Group::Other, "Asked, and no longer waits"),
            };
            let (mark, title, place, go) = of_chat(chat);
            done(group, mark, title, place, words.into(), go)
        }
        Happened::Step {
            folder,
            task,
            title,
            end,
            ..
        } => {
            let (group, words) = match (end, needs_you) {
                (StepEnd::Finished, _) => (Group::Finished, "Step done"),
                (StepEnd::Failed, true) => (Group::Failed, "Step failed"),
                (StepEnd::Interrupted, true) => (Group::Failed, "Step stopped before it was done"),
                (StepEnd::Review, true) => (Group::Waits, "Step is ready for your review"),
                (StepEnd::Failed, false) => (Group::Other, "Step failed, and was seen to"),
                (StepEnd::Interrupted, false) => (Group::Other, "Step stopped, and was seen to"),
                (StepEnd::Review, false) => (Group::Other, "Step was reviewed"),
            };
            let TaskRef { id, title: of, .. } = task;
            let go = Go::Task { folder, id };
            let mark = Mark::Glyph(Glyph::Brain);
            done(group, mark, title, Some(of), words.into(), go)
        }
        Happened::Scheduled {
            folder,
            session_id,
            title,
            outcome,
            due_ms,
            ..
        } => {
            let late = at_ms.saturating_sub(due_ms);
            let (group, words) = match (outcome, needs_you) {
                (Scheduled::Sent, _) if due_ms > 0 && late >= LATE_MS => {
                    let late = span_words(late / 60_000 * 60_000);
                    (Group::Other, format!("Sent {late} late"))
                }
                (Scheduled::Sent, _) => (Group::Other, "Sent on time".into()),
                (Scheduled::NotSent, _) => (Group::Failed, "Could not be sent".into()),
                (Scheduled::Overdue, true) => (Group::Waits, "Overdue, send it or skip it".into()),
                (Scheduled::Overdue, false) => {
                    (Group::Other, "Was overdue, and was seen to".into())
                }
            };
            let go = match (outcome, session_id) {
                (Scheduled::Sent, Some(session)) => Go::Chat {
                    folder: folder.clone(),
                    session,
                },
                _ => Go::Schedule,
            };
            let title = match title {
                Some(title) => format!("Scheduled prompt: {title}"),
                None => "Scheduled prompt".into(),
            };
            let mark = Mark::Glyph(Glyph::Clock);
            done(group, mark, title, Some(folder), words, go)
        }
        Happened::Terminal {
            folder,
            number,
            program,
            duration_ms,
        } => {
            // How it ended is not known.
            let words = format!("Finished after {}", span_words(duration_ms));
            let place = folder.clone().unwrap_or_else(|| "All projects".into());
            let go = Go::Terminal { folder, number };
            let mark = Mark::Glyph(Glyph::Terminal);
            done(Group::Finished, mark, program, Some(place), words, go)
        }
        Happened::Updated { commit } => done(
            Group::Other,
            Mark::Glyph(Glyph::Download),
            "cockpit was updated".into(),
            None,
            format!("Version {commit}"),
            Go::Nothing,
        ),
        Happened::Unknown => None,
    }
}

fn of_chat(chat: ChatRef) -> (Mark, String, Option<String>, Go) {
    let place = match chat.task {
        Some(task) => task.title,
        None => chat.folder.clone(),
    };
    let go = Go::Chat {
        folder: chat.folder,
        session: chat.session_id,
    };
    let title = chat.title.unwrap_or_else(|| "Chat without a name".into());
    (Mark::Agent(chat.agent), title, Some(place), go)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(id: &str) -> ChatRef {
        ChatRef {
            folder: "app".into(),
            session_id: id.into(),
            agent: Agent::Codex,
            title: Some("Fix the cart".into()),
            task: None,
        }
    }

    fn entry(at_ms: u64, needs_you: bool, what: Happened) -> JournalEntry {
        JournalEntry {
            at_ms,
            what,
            needs_you,
        }
    }

    fn run(at_ms: u64, id: &str, end: RunEnd) -> JournalEntry {
        let what = Happened::Run {
            chat: chat(id),
            end,
            duration_ms: 192_000,
        };
        entry(at_ms, false, what)
    }

    fn question(at_ms: u64, needs_you: bool) -> JournalEntry {
        let what = Happened::Question {
            chat: chat("a"),
            question_id: at_ms.to_string(),
            closed_ms: (!needs_you).then_some(at_ms + 1),
            answered: !needs_you,
        };
        entry(at_ms, needs_you, what)
    }

    fn step(end: StepEnd, needs_you: bool) -> JournalEntry {
        let what = Happened::Step {
            folder: "app".into(),
            task: TaskRef {
                id: "t".into(),
                title: "Checkout".into(),
                cluster: "Backend".into(),
            },
            step_id: format!("{end:?}"),
            title: "Guest orders".into(),
            end,
        };
        entry(5, needs_you, what)
    }

    #[test]
    fn several_runs_of_a_chat_are_one_row_about_the_last() {
        let rows = rows(vec![
            run(9, "a", RunEnd::Finished),
            run(8, "b", RunEnd::Limit),
            run(7, "a", RunEnd::Failed),
            run(6, "a", RunEnd::Finished),
        ]);
        let told: Vec<_> = rows.iter().map(|r| (r.group, r.at_ms, &*r.words)).collect();
        let lasted = "Finished after 3 min 12 s \u{b7} the last of 3";
        assert_eq!(
            told,
            [
                (Group::Finished, 9, lasted),
                (Group::Failed, 8, "Stopped by the usage limit"),
            ]
        );
        assert_eq!(rows[0].mark, Mark::Agent(Agent::Codex));
        assert_eq!(rows[0].place.as_deref(), Some("app"));
    }

    #[test]
    fn an_open_question_is_not_hidden_by_a_later_one() {
        let rows = rows(vec![question(9, false), question(8, true)]);
        let groups: Vec<_> = rows.iter().map(|row| row.group).collect();
        assert_eq!(groups, [Group::Other, Group::Waits]);
    }

    #[test]
    fn steps_open_their_task_and_need_somebody_only_while_they_do() {
        for (end, needs_you, group) in [
            (StepEnd::Finished, false, Group::Finished),
            (StepEnd::Review, true, Group::Waits),
            (StepEnd::Review, false, Group::Other),
            (StepEnd::Failed, true, Group::Failed),
            (StepEnd::Failed, false, Group::Other),
            (StepEnd::Interrupted, true, Group::Failed),
        ] {
            let rows = rows(vec![step(end, needs_you)]);
            assert_eq!(rows[0].group, group, "{end:?}");
            let task = Go::Task {
                folder: "app".into(),
                id: "t".into(),
            };
            assert_eq!(rows[0].go, task);
            assert_eq!(rows[0].place.as_deref(), Some("Checkout"));
        }
    }

    #[test]
    fn a_command_is_not_said_to_have_succeeded() {
        let what = Happened::Terminal {
            folder: None,
            number: 2,
            program: "cargo".into(),
            duration_ms: 60_000,
        };
        let rows = rows(vec![entry(1, false, what)]);
        assert_eq!(rows[0].words, "Finished after 1 min");
        assert_eq!(rows[0].place.as_deref(), Some("All projects"));
    }

    #[test]
    fn scheduled_prompts_lead_to_their_chat_or_the_list() {
        let scheduled = |outcome, needs_you, session: Option<&str>| {
            let what = Happened::Scheduled {
                job_id: 1,
                folder: "app".into(),
                agent: Agent::Claude,
                session_id: session.map(Into::into),
                title: None,
                outcome,
                due_ms: 1,
            };
            rows(vec![entry(1, needs_you, what)]).remove(0)
        };
        let sent = scheduled(Scheduled::Sent, false, Some("s"));
        assert_eq!(sent.group, Group::Other);
        assert!(matches!(sent.go, Go::Chat { .. }));
        let overdue = scheduled(Scheduled::Overdue, true, Some("s"));
        assert_eq!((overdue.group, overdue.go), (Group::Waits, Go::Schedule));
        assert_eq!(
            scheduled(Scheduled::NotSent, false, None).group,
            Group::Failed
        );
    }

    #[test]
    fn a_prompt_that_was_missed_is_not_said_to_be_on_time() {
        let sent = |due_ms| {
            let what = Happened::Scheduled {
                job_id: 1,
                folder: "app".into(),
                agent: Agent::Claude,
                session_id: Some("s".into()),
                title: None,
                outcome: Scheduled::Sent,
                due_ms,
            };
            rows(vec![entry(10_000_000, false, what)]).remove(0).words
        };
        assert_eq!(sent(10_000_000 - 7_830_000), "Sent 2 h 10 min late");
        assert_eq!(sent(10_000_000 - 20_000), "Sent on time");
        // Not known.
        assert_eq!(sent(0), "Sent on time");
    }

    #[test]
    fn what_only_a_newer_daemon_knows_is_left_out() {
        assert!(rows(vec![entry(1, true, Happened::Unknown)]).is_empty());
    }
}
