//! What Claude is doing in a chat: in a run of this daemon, or in a process elsewhere.

use std::{path::PathBuf, time::Duration};

use protocol::{Activity, ActivityState, DashboardEvent};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::{
    folders,
    live::{self, LiveSession, Status},
    state::{Shared, now_ms},
    transcript::{Turn, TurnScan, has_running_agents},
};

/// How often to check that a busy process still exists, as a crash changes no file.
const ALIVE_EVERY: Duration = Duration::from_secs(2);
/// The CLI writes down a prompt up to this long after it has become busy with it. Without
/// waiting for that, the time and the word would change right after they appear.
const WRITTEN_WITHIN_MS: u64 = 700;
const LOOK_AGAIN: Duration = Duration::from_millis(300);

const IDLE: Activity = Activity {
    state: ActivityState::Idle,
    since_ms: None,
};

/// Tells whoever follows a chat that session files or transcripts have changed.
#[derive(Default)]
pub struct Stir(watch::Sender<()>);

impl Stir {
    pub fn now(&self) {
        self.0.send_replace(());
    }
}

/// The turns of one run.
pub struct Turns {
    known: Activity,
    /// A message is getting a turn of its own, which has not begun yet.
    is_next_due: bool,
}

impl Turns {
    /// With what to tell about the first one.
    pub fn begin(now_ms: u64) -> (Self, Activity) {
        let known = Activity {
            state: ActivityState::Working,
            since_ms: Some(now_ms),
        };
        let turns = Self {
            known,
            is_next_due: false,
        };
        (turns, known)
    }

    /// Returns what has changed, if anything.
    pub fn follow(
        &mut self,
        is_over: bool,
        has_unread: bool,
        has_tasks: bool,
        now_ms: u64,
    ) -> Option<Activity> {
        self.is_next_due = is_over && (has_unread || self.is_next_due);
        let state = match self.known.state {
            _ if !is_over || self.is_next_due => ActivityState::Working,
            _ if has_tasks => ActivityState::Background,
            // Claude takes a moment to turn to what a subagent has reported.
            ActivityState::Background => ActivityState::Background,
            _ => ActivityState::Idle,
        };
        if self.known.state == state {
            return None;
        }
        self.known = Activity {
            state,
            since_ms: (state == ActivityState::Working).then_some(now_ms),
        };
        Some(self.known)
    }
}

/// Follows what a Claude process outside this daemon does in one chat, until the receiver
/// is dropped. Starts with what it does now, unless that is nothing.
pub fn elsewhere(state: &Shared, id: Uuid) -> mpsc::Receiver<Activity> {
    let (sender, receiver) = mpsc::channel(4);
    let state = state.clone();
    tokio::spawn(async move {
        let mut stirred = state.stir.0.subscribe();
        let mut watched = Watched::default();
        let mut sent = IDLE;
        loop {
            let look = {
                let state = state.clone();
                tokio::task::spawn_blocking(move || {
                    let activity = watched.look(&state, id);
                    (watched, activity)
                })
            };
            let Ok((next, activity)) = look.await else {
                return;
            };
            watched = next;
            if let Some(activity) = activity.filter(|&activity| activity != sent) {
                sent = activity;
                if sender.send(activity).await.is_err() {
                    return;
                }
            }
            let checked = async {
                match activity.map(|activity| activity.state) {
                    None => tokio::time::sleep(LOOK_AGAIN).await,
                    Some(ActivityState::Idle) => std::future::pending().await,
                    Some(_) => tokio::time::sleep(ALIVE_EVERY).await,
                }
            };
            tokio::select! {
                () = sender.closed() => return,
                () = state.shutdown.cancelled() => return,
                changed = stirred.changed() => if changed.is_err() { return },
                () = checked => {}
            }
        }
    });
    receiver
}

#[derive(Default)]
struct Watched {
    path: Option<PathBuf>,
    scan: TurnScan,
    /// Whether subagents went on at the last end of a turn, by the time of that end.
    agents: Option<(Option<u64>, bool)>,
    was_busy: bool,
}

impl Watched {
    /// `None` if that is not clear yet. Blocking.
    fn look(&mut self, state: &Shared, id: Uuid) -> Option<Activity> {
        let name = id.to_string();
        let live = live::list(&state.config.live_sessions_dir(), &state.process_groups());
        let open: Vec<_> = live.iter().filter(|s| s.session_id == name).collect();
        let is_busy = open.iter().any(|s| s.status() != Status::Idle);
        if self.was_busy && open.is_empty() {
            // Nobody else may have noticed, if it crashed.
            state.notify(DashboardEvent::FoldersChanged);
        }
        self.was_busy = is_busy;
        let with = |status: Status| open.iter().find(|s| s.status() == status);
        if with(Status::Waiting).is_some() {
            return Some(Activity {
                state: ActivityState::Waiting,
                since_ms: None,
            });
        }
        match with(Status::Busy) {
            Some(process) => self.busy(state, id, process),
            None => Some(IDLE),
        }
    }

    fn busy(&mut self, state: &Shared, id: Uuid, process: &LiveSession) -> Option<Activity> {
        if self.path.as_ref().is_none_or(|path| !path.exists()) {
            self.path = folders::find_transcript(&state.config.projects_dir(), id);
        }
        let turn = self
            .path
            .as_deref()
            .and_then(|path| self.scan.update(path).ok())
            .unwrap_or_default();
        let agents_go_on = turn.end.is_some_and(|end| match end.agents {
            Some(agents) => agents > 0,
            None => match self.agents {
                Some((at, go_on)) if at == end.at => go_on,
                _ => {
                    let since = process.started_ms();
                    let path = self.path.as_deref();
                    let go_on = path.is_some_and(|path| has_running_agents(path, since));
                    self.agents = Some((end.at, go_on));
                    go_on
                }
            },
        });
        judge(turn, agents_go_on, process.status_since(), now_ms())
    }
}

/// What a process does that calls itself busy, which it does also for its subagents.
/// `None` if the transcript is about to tell.
fn judge(turn: Turn, agents_go_on: bool, busy_since: Option<u64>, now: u64) -> Option<Activity> {
    if agents_go_on {
        return Some(Activity {
            state: ActivityState::Background,
            since_ms: None,
        });
    }
    // If it became busy after the end of the last turn, the next one has begun, and the
    // transcript does not have it yet. Otherwise that turn is being wrapped up.
    let next = busy_since.filter(|_| turn.end.is_some_and(|end| end.at < busy_since));
    if next.is_some_and(|since| now.abs_diff(since) < WRITTEN_WITHIN_MS) {
        return None;
    }
    Some(Activity {
        state: ActivityState::Working,
        since_ms: next.or(turn.began),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::End;

    fn turns(steps: &[(bool, bool, bool)]) -> Vec<Option<(ActivityState, Option<u64>)>> {
        let (mut turns, _) = Turns::begin(0);
        let follow = |(now, &(is_over, has_unread, has_tasks)): (usize, &(bool, bool, bool))| {
            turns
                .follow(is_over, has_unread, has_tasks, now as u64 + 1)
                .map(|activity| (activity.state, activity.since_ms))
        };
        steps.iter().enumerate().map(follow).collect()
    }

    #[test]
    fn turns_of_a_run() {
        use ActivityState::*;
        const ON: (bool, bool, bool) = (false, false, false);
        const OVER: (bool, bool, bool) = (true, false, false);
        const TASKS: (bool, bool, bool) = (true, false, true);
        const UNREAD: (bool, bool, bool) = (true, true, true);
        assert_eq!(turns(&[ON, OVER]), [None, Some((Idle, None))]);
        assert_eq!(
            turns(&[ON, TASKS, OVER, ON]),
            [
                None,
                Some((Background, None)),
                // About to turn to the report.
                None,
                Some((Working, Some(4))),
            ]
        );
        // From the message on, although it is read before its turn begins.
        assert_eq!(
            turns(&[TASKS, UNREAD, TASKS, ON, TASKS]),
            [
                Some((Background, None)),
                Some((Working, Some(2))),
                None,
                None,
                Some((Background, None)),
            ]
        );
    }

    #[test]
    fn what_busy_means() {
        let ended = |at| {
            Some(End {
                at: Some(at),
                agents: None,
            })
        };
        let turn = |end| Turn {
            began: Some(100),
            end,
        };
        let judge = |turn, agents, busy| {
            let activity = judge(turn, agents, busy, 5_000).unwrap();
            (activity.state, activity.since_ms)
        };
        use ActivityState::*;
        assert_eq!(judge(turn(None), false, Some(99)), (Working, Some(100)));
        // Wrapping up.
        assert_eq!(
            judge(turn(ended(200)), false, Some(99)),
            (Working, Some(100))
        );
        // The next prompt is not in the transcript, as with `/compact`.
        assert_eq!(
            judge(turn(ended(200)), false, Some(300)),
            (Working, Some(300))
        );
        // It may be any moment.
        assert_eq!(
            super::judge(turn(ended(200)), false, Some(4_900), 5_000),
            None
        );
        assert_eq!(judge(turn(ended(200)), true, Some(99)), (Background, None));
        assert_eq!(judge(Turn::default(), false, None), (Working, None));
    }
}
