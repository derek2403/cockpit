//! What happened while nobody was looking, for a device that comes back.

use serde::{Deserialize, Serialize};

use super::Agent;

/// One entry of `GET /api/journal?since=<ms>`, which has what happened after that time, the
/// newest first, in folders that are open. The daemon keeps names and titles only, never
/// what was said in a chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub at_ms: u64,
    #[serde(flatten)]
    pub what: Happened,
    /// Worked out when asked, never kept: it still waits for the user, or nobody has opened
    /// it since.
    #[serde(default)]
    pub needs_you: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Happened {
    /// A run has ended by itself. Those that the user stopped are left out, and so are
    /// the helpers and steps of a Brain task.
    Run {
        chat: ChatRef,
        end: RunEnd,
        duration_ms: u64,
    },
    /// A chat began to wait for an answer.
    Question {
        chat: ChatRef,
        question_id: String,
        /// When it was answered, or when nobody waited for an answer any more.
        #[serde(default)]
        closed_ms: Option<u64>,
        /// Whether somebody answered it, once it is closed.
        #[serde(default)]
        answered: bool,
    },
    /// A step of a Brain task has come to an end, or to a point where it needs the user.
    Step {
        /// The folder of the task.
        folder: String,
        task: TaskRef,
        step_id: String,
        title: String,
        end: StepEnd,
    },
    /// The time of a scheduled prompt has come.
    Scheduled {
        job_id: u64,
        folder: String,
        #[serde(default)]
        agent: Agent,
        /// The chat it went to, if it was sent.
        #[serde(default)]
        session_id: Option<String>,
        /// What that chat is called, if it has a name.
        #[serde(default)]
        title: Option<String>,
        outcome: Scheduled,
        /// When it was due. Much earlier than the entry if the Mac slept through it.
        #[serde(default)]
        due_ms: u64,
    },
    /// A command in a terminal has ended after a long time, and nobody was looking at it.
    /// Whether it succeeded is not known.
    Terminal {
        /// `None` for the directory that holds all folders.
        #[serde(default)]
        folder: Option<String>,
        /// See [`super::TerminalInfo::number`].
        number: u32,
        program: String,
        duration_ms: u64,
    },
    /// Another version of cockpit was installed.
    Updated {
        /// Short.
        commit: String,
    },
    /// A kind that only a newer version knows.
    #[serde(other)]
    Unknown,
}

/// A chat, with what is needed to open it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRef {
    pub folder: String,
    pub session_id: String,
    #[serde(default)]
    pub agent: Agent,
    /// What the chat is called. The daemon keeps only a name that somebody gave it. The
    /// answer has the title of the list of chats instead, where that is known.
    #[serde(default)]
    pub title: Option<String>,
    /// Set for the chat of a cluster.
    #[serde(default)]
    pub task: Option<TaskRef>,
}

/// A Brain task and one of its clusters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRef {
    pub id: String,
    pub title: String,
    pub cluster: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunEnd {
    Finished,
    Failed,
    /// The usage limit of the agent ended it.
    Limit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepEnd {
    Finished,
    /// Its checks failed twice.
    Failed,
    /// Something other than the user ended it before it was done.
    Interrupted,
    /// The user is to look at the result.
    Review,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scheduled {
    Sent,
    /// Its chat was busy, or its folder is closed or not trusted.
    NotSent,
    /// It was due while another host had the work. The user decides whether it is sent.
    Overdue,
}

/// `GET /api/journal/notices`, and a `PUT` of it: what is told to all devices that have
/// notifications on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notices {
    /// A command in a terminal has ended after a long time, and no device shows it.
    pub terminal: bool,
}

impl Default for Notices {
    fn default() -> Self {
        Self { terminal: true }
    }
}

/// A length of time in words, with its two largest units: `45 s`, `3 min 12 s`, `2 h 10 min`
/// or `3 d 4 h`.
pub fn span_words(ms: u64) -> String {
    let seconds = ms / 1000;
    let (days, hours, minutes) = (
        seconds / 86_400,
        seconds % 86_400 / 3600,
        seconds % 3600 / 60,
    );
    let parts = [
        (days, "d"),
        (hours, "h"),
        (minutes, "min"),
        (seconds % 60, "s"),
    ];
    let Some(first) = parts.iter().position(|(count, _)| *count > 0) else {
        return "0 s".into();
    };
    let words = parts[first..]
        .iter()
        .take(2)
        .filter(|(count, _)| *count > 0);
    let words: Vec<_> = words
        .map(|(count, unit)| format!("{count} {unit}"))
        .collect();
    words.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn spans_in_words() {
        for (ms, words) in [
            (0, "0 s"),
            (999, "0 s"),
            (45_000, "45 s"),
            (192_000, "3 min 12 s"),
            (180_000, "3 min"),
            (7_800_000, "2 h 10 min"),
            (7_205_000, "2 h"),
            (273_600_000, "3 d 4 h"),
        ] {
            assert_eq!(span_words(ms), words, "{ms}");
        }
    }

    #[test]
    fn entries_are_flat_and_newer_kinds_are_no_error() {
        let entry = JournalEntry {
            at_ms: 5,
            what: Happened::Terminal {
                folder: Some("app".into()),
                number: 2,
                program: "cargo".into(),
                duration_ms: 61_000,
            },
            needs_you: false,
        };
        let shape = json!({
            "at_ms": 5, "kind": "terminal", "folder": "app", "number": 2,
            "program": "cargo", "duration_ms": 61_000, "needs_you": false,
        });
        assert_eq!(serde_json::to_value(&entry).unwrap(), shape);
        assert_eq!(
            serde_json::from_value::<JournalEntry>(shape).unwrap(),
            entry
        );

        let newer = json!({"at_ms": 7, "kind": "from_the_future", "more": [1]});
        let newer: JournalEntry = serde_json::from_value(newer).unwrap();
        assert_eq!((newer.at_ms, newer.what), (7, Happened::Unknown));
        assert!(serde_json::from_value::<Notices>(json!({"terminal": false})).is_ok());
    }
}
