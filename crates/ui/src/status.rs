//! The line at the end of the chat that says what Claude is doing, and for how long.

use leptos::prelude::*;
use protocol::{
    Activity, ActivityState, ChatEvent, ChatFrame, Question, RunState, TaskKind, WorkingTask,
};

use crate::chat::{Chat, Phase};
use crate::state::use_cockpit;

/// How long a word stays.
const WORD_MS: u64 = 30_000;
/// Shares no divisor with the number of words, so that all of them get their turn.
const STRIDE: u64 = 7;
const WORDS: [&str; 40] = [
    "Thinking",
    "Pondering",
    "Tinkering",
    "Sketching",
    "Brewing",
    "Puzzling",
    "Weaving",
    "Exploring",
    "Polishing",
    "Musing",
    "Assembling",
    "Humming",
    "Untangling",
    "Stirring",
    "Crafting",
    "Wondering",
    "Digging",
    "Composing",
    "Juggling",
    "Mapping",
    "Whittling",
    "Gathering",
    "Knitting",
    "Imagining",
    "Sorting",
    "Baking",
    "Rummaging",
    "Building",
    "Daydreaming",
    "Stitching",
    "Sifting",
    "Inventing",
    "Gardening",
    "Folding",
    "Mulling",
    "Blending",
    "Doodling",
    "Tuning",
    "Sculpting",
    "Shaping",
];

/// The word for this moment. It follows from the start of the turn alone, so that all
/// devices show the same one, also after a reload.
fn word(since_ms: Option<u64>, now_ms: u64) -> &'static str {
    let (first, nth) = match since_ms {
        Some(since) => (since / 1_000, now_ms.saturating_sub(since) / WORD_MS),
        None => (0, now_ms / WORD_MS),
    };
    let count = WORDS.len() as u64;
    WORDS[((first % count + nth % count * STRIDE) % count) as usize]
}

/// Such as `9s`, `1m 3s` or `2h 5m`, as in Claude Code itself.
fn clock(ms: u64) -> String {
    let seconds = ms / 1_000;
    match (seconds / 3_600, seconds / 60 % 60, seconds % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m {s}s"),
        (h, m, _) => format!("{h}h {m}m"),
    }
}

const IDLE: Activity = Activity {
    state: ActivityState::Idle,
    since_ms: None,
};

/// What the daemon last said about this chat.
#[derive(Clone, Copy)]
pub struct Doing {
    /// In a run of the daemon.
    run: RwSignal<Option<Activity>>,
    /// In a Claude process outside the daemon.
    elsewhere: RwSignal<Option<Activity>>,
    /// Whether this connection has said anything yet. Until then a run may long be over.
    heard: RwSignal<bool>,
}

impl Doing {
    pub fn new() -> Self {
        Self {
            run: RwSignal::new(None),
            elsewhere: RwSignal::new(None),
            heard: RwSignal::new(false),
        }
    }

    pub fn note(self, frame: &ChatFrame) {
        if !self.heard.get_untracked() {
            self.heard.set(true);
        }
        match frame.event {
            ChatEvent::Activity { activity } if frame.run_id == 0 => {
                self.elsewhere.set(Some(activity));
            }
            ChatEvent::Activity { activity } => self.run.set(Some(activity)),
            // Also the first frame of a new connection, if the run ended before. An older
            // daemon has said nothing about the run.
            ChatEvent::Status {
                state: RunState::Idle,
            } if self.run.with_untracked(Option::is_some) => self.run.set(Some(IDLE)),
            _ => {}
        }
    }

    /// A new connection starts with what goes on elsewhere, unless that is nothing. The
    /// frames of a run are repeated, so what is known of it can stay until then.
    pub fn connected(self) {
        self.heard.set(false);
        self.elsewhere.set(None);
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Line {
    Working {
        since_ms: Option<u64>,
    },
    /// For the user.
    Waiting {
        elsewhere: bool,
    },
    /// For what goes on in the background.
    Background(&'static str),
}

impl Line {
    fn is_still(&self) -> bool {
        matches!(self, Self::Waiting { .. })
    }

    /// Once for screen readers, without what keeps changing.
    fn announced(&self, codex: bool) -> &'static str {
        match self {
            Self::Working { .. } if codex => "Codex is working",
            Self::Working { .. } => "Claude is working",
            Self::Waiting { elsewhere } => waiting_text(*elsewhere),
            Self::Background(_) => "Waiting for work in the background",
        }
    }
}

fn waiting_text(elsewhere: bool) -> &'static str {
    if elsewhere {
        "Waiting for your answer in the other window"
    } else {
        "Waiting for your answer"
    }
}

/// What goes on without Claude. The prompt box says how many there are.
fn awaited(tasks: &[WorkingTask]) -> Option<&'static str> {
    let count = |kind| tasks.iter().filter(|at| at.task.kind == kind).count();
    match (count(TaskKind::Agent), count(TaskKind::Workflow)) {
        (0, 0) => (count(TaskKind::Command) + count(TaskKind::Other) > 0)
            .then_some("Waiting for a command in the background"),
        (0, _) => Some("Waiting for a workflow"),
        (1, _) => Some("Waiting for a subagent"),
        _ => Some("Waiting for subagents"),
    }
}

fn line(
    activity: Option<Activity>,
    elsewhere: bool,
    tasks: &[WorkingTask],
    before: Option<&Line>,
) -> Option<Line> {
    let Activity { state, since_ms } = activity?;
    Some(match state {
        ActivityState::Idle => return None,
        ActivityState::Working => Line::Working { since_ms },
        ActivityState::Waiting => Line::Waiting { elsewhere },
        ActivityState::Background => match (awaited(tasks), before) {
            (Some(text), _) => Line::Background(text),
            // They have ended, and Claude is about to go on.
            (None, Some(before @ Line::Background(_))) => before.clone(),
            (None, _) => Line::Background("Waiting for work in the background"),
        },
    })
}

/// Always there and always as high, so that nothing moves when work starts and ends.
#[component]
pub fn StatusLine(chat: Chat) -> impl IntoView {
    let cockpit = use_cockpit();
    let doing = chat.doing;
    let shown = Memo::new(move |before: Option<&Option<Line>>| {
        let is_known = chat.connected.get() && doing.heard.get();
        if !is_known || chat.phase.get() != Phase::Ready || chat.stopping.get() {
            return None;
        }
        let asks = |open: &Vec<Question>| open.iter().any(|question| question.agent.is_none());
        if chat.questions.with(asks) {
            // It can be answered right here, wherever the session runs.
            return Some(Line::Waiting { elsewhere: false });
        }
        let running = chat.running.get();
        let activity = if running {
            // An older daemon says no more than that something runs.
            doing.run.get().or(Some(Activity {
                state: ActivityState::Working,
                since_ms: None,
            }))
        } else {
            doing.elsewhere.get()
        };
        chat.working
            .with(|tasks| line(activity, !running, tasks, before.and_then(Option::as_ref)))
    });
    let is_shown = Memo::new(move |_| shown.with(Option::is_some));
    let is_still = move || shown.with(|line| line.as_ref().is_some_and(Line::is_still));
    let text = Memo::new(move |_| {
        shown.with(|line| match line {
            Some(Line::Working { since_ms }) => {
                format!("{}\u{2026}", word(*since_ms, cockpit.now.get()))
            }
            Some(Line::Waiting { elsewhere }) => waiting_text(*elsewhere).into(),
            Some(Line::Background(text)) => (*text).into(),
            None => String::new(),
        })
    });
    let time = move || {
        shown.with(|line| match line {
            Some(Line::Working {
                since_ms: Some(since),
            }) => clock(cockpit.now.get().saturating_sub(*since)),
            _ => String::new(),
        })
    };
    let announced = Memo::new(move |_| {
        if chat.codex.get() && is_shown.get() {
            return "Codex is working";
        }
        shown.with(|line| {
            line.as_ref()
                .map(|line| line.announced(chat.codex.get()))
                .unwrap_or_default()
        })
    });
    view! {
        <div class="status-line">
            <Show when=move || is_shown.get()>
                <p class="doing" class:is-still=is_still class:is-codex=chat.codex aria-hidden="true">
                    <span class="doing-dots"><i></i><i></i><i></i></span>
                    <span class="doing-text">{text}</span>
                    <span class="time">{time}</span>
                </p>
            </Show>
            <span class="visually-hidden" role="status">{announced}</span>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use protocol::{TaskInfo, TaskState};

    use super::*;

    #[test]
    fn words_stay_a_while_and_all_get_their_turn() {
        let since = 1_798_064_332_272;
        let at = |ms| word(Some(since), since + ms);
        assert_eq!(at(0), at(WORD_MS - 1));
        assert_ne!(at(0), at(WORD_MS));
        // A device whose clock is behind.
        assert_eq!(word(Some(since), 5), at(0));
        let mut seen: Vec<_> = (0..WORDS.len() as u64).map(|n| at(n * WORD_MS)).collect();
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), WORDS.len());
        assert_ne!(word(None, 0), word(None, WORD_MS));
    }

    #[test]
    fn clocks() {
        let texts = [999, 59_999, 63_000, 3_600_000, 7_500_000].map(clock);
        assert_eq!(texts, ["0s", "59s", "1m 3s", "1h 0m", "2h 5m"]);
    }

    #[test]
    fn what_a_new_connection_keeps() {
        let owner = Owner::new();
        owner.set();
        let doing = Doing::new();
        let note = |run_id, event| {
            doing.note(&ChatFrame {
                run_id,
                seq: 1,
                event,
            })
        };
        let idle = || ChatEvent::Status {
            state: RunState::Idle,
        };
        let working = Activity {
            state: ActivityState::Working,
            since_ms: Some(5),
        };
        // An older daemon.
        note(0, idle());
        assert_eq!(doing.run.get_untracked(), None);
        note(7, ChatEvent::Activity { activity: working });
        note(0, ChatEvent::Activity { activity: working });
        assert!(doing.heard.get_untracked());
        doing.connected();
        assert!(!doing.heard.get_untracked());
        assert_eq!(doing.run.get_untracked(), Some(working));
        assert_eq!(doing.elsewhere.get_untracked(), None);
        // It ended while there was no connection.
        note(0, idle());
        assert_eq!(doing.run.get_untracked(), Some(IDLE));
    }

    fn agent() -> WorkingTask {
        let task = TaskInfo {
            key: "a".into(),
            kind: TaskKind::Agent,
            title: "a".into(),
            agent_type: None,
            model: None,
            state: TaskState::Running,
            background: true,
            activity: None,
            tool_count: 0,
            started_at_ms: Some(1),
            ended_at_ms: None,
        };
        WorkingTask {
            can_stop: false,
            task,
            agents: Vec::new(),
        }
    }

    #[test]
    fn lines() {
        let doing = |state| {
            Some(Activity {
                state,
                since_ms: Some(5),
            })
        };
        use ActivityState::*;
        assert_eq!(line(None, true, &[], None), None);
        assert_eq!(line(doing(Idle), true, &[], None), None);
        // Subagents that Claude waits for are part of its work.
        let busy = [agent()];
        assert_eq!(
            line(doing(Working), false, &busy, None),
            Some(Line::Working { since_ms: Some(5) })
        );
        assert_eq!(
            line(doing(Waiting), true, &[], None)
                .unwrap()
                .announced(false),
            "Waiting for your answer in the other window"
        );
        let waits = line(doing(Background), false, &busy, None);
        assert_eq!(waits, Some(Line::Background("Waiting for a subagent")));
        let two = [agent(), agent()];
        assert_eq!(awaited(&two), Some("Waiting for subagents"));
        // No other words for the moment until Claude goes on.
        assert_eq!(line(doing(Background), false, &[], waits.as_ref()), waits);
        assert_eq!(
            line(doing(Background), true, &[], None),
            Some(Line::Background("Waiting for work in the background"))
        );
    }
}
