//! What is at work in a session at the moment, for as long as somebody watches.
//!
//! A run of ours reports its tasks itself; for a session that is open elsewhere they are
//! read from its transcript. Which agents of a workflow are at work is in the files that
//! the CLI keeps about them, in both cases.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use protocol::{TaskInfo, TaskKind, TaskState, WorkingTask};
use serde::Deserialize;
use tokio::{sync::watch, time::sleep};
use uuid::Uuid;

use crate::{
    folders, live,
    runner::Session,
    state::{Shared, millis},
    transcript::{self, Meta, OpenTask, Started, Step, end_state, last_step},
};

/// The least time between two looks at the files.
const PAUSE: Duration = Duration::from_millis(500);
/// By how much the start of a workflow may be known too late.
const SLACK_MS: u64 = 500;
/// A process that crashed changes no file, so what it was doing is checked now and then.
const RECHECK: Duration = Duration::from_secs(30);

/// Follows a session until the receiver is dropped. The first value is `None`, which only
/// says that nothing has been looked at yet.
pub fn follow(state: &Shared, session: &Arc<Session>) -> watch::Receiver<Option<Vec<WorkingTask>>> {
    let (sender, receiver) = watch::channel(None);
    let (state, id) = (Arc::clone(state), session.id);
    let (mut run, mut files) = (session.open_tasks.subscribe(), session.files.subscribe());
    tokio::spawn(async move {
        loop {
            files.mark_unchanged();
            let open = run.borrow_and_update().clone();
            let from_disk = open.is_none();
            let shared = Arc::clone(&state);
            let look = tokio::task::spawn_blocking(move || working(&shared, id, open));
            let Ok(tasks) = look.await else { return };
            let recheck = from_disk && !tasks.is_empty();
            sender.send_if_modified(|known| {
                let is_news = known.as_ref() != Some(&tasks);
                *known = Some(tasks);
                is_news
            });
            sleep(PAUSE).await;
            tokio::select! {
                () = sender.closed() => return,
                Ok(()) = run.changed() => {}
                Ok(()) = files.changed() => {}
                () = sleep(RECHECK), if recheck => {}
            }
        }
    });
    receiver
}

/// `open` holds the tasks of our own run, if there is one. Blocking.
fn working(state: &Shared, id: Uuid, open: Option<Vec<OpenTask>>) -> Vec<WorkingTask> {
    if state.chats.is_codex(id) {
        return open
            .unwrap_or_default()
            .into_iter()
            .map(|task| WorkingTask {
                can_stop: task.id.is_some(),
                task: task.info,
                agents: Vec::new(),
            })
            .collect();
    }
    let own = open.is_some();
    let config = &state.config;
    let find = || folders::find_transcript(&config.projects_dir(), id);
    let (open, transcript) = match open {
        Some(open) if open.is_empty() => return Vec::new(),
        Some(open) => (open, find()),
        None => {
            let own = state.process_groups();
            // Whatever an earlier process has started ended with it.
            let Some(since) = live::held_since(&config.live_sessions_dir(), id, &own) else {
                return Vec::new();
            };
            let Some(path) = find() else {
                return Vec::new();
            };
            let mut open = state
                .transcripts
                .open_tasks(&path)
                .inspect_err(|e| tracing::warn!("cannot read {}: {e}", path.display()))
                .unwrap_or_default();
            open.retain(|task| task.info.started_at_ms.is_some_and(|at| at >= since));
            (open, Some(path))
        }
    };
    let files = Files {
        state,
        dir: transcript.unwrap_or_default().with_extension(""),
    };
    open.into_iter()
        .filter_map(|task| {
            let can_stop = own
                && task.id.is_some()
                && matches!(task.info.kind, TaskKind::Agent | TaskKind::Command);
            let mut task = files.describe(task)?;
            task.can_stop = can_stop;
            Some(task)
        })
        .collect()
}

/// The directory beside a transcript.
struct Files<'a> {
    state: &'a Shared,
    dir: PathBuf,
}

impl Files<'_> {
    /// `None` if the files know that the task is over.
    fn describe(&self, task: OpenTask) -> Option<WorkingTask> {
        let OpenTask {
            mut info,
            id,
            run_id,
        } = task;
        let since = info.started_at_ms.unwrap_or(0);
        let mut agents = Vec::new();
        if info.kind == TaskKind::Workflow
            && let Some(run) = run_id.filter(|run| is_file_name(run))
        {
            if self.has_ended(&run, since) {
                return None;
            }
            agents = self.agents(&run, since);
        } else if info.kind == TaskKind::Agent
            && let Some(id) = id.filter(|id| is_file_name(id))
        {
            let path = self.dir.join(format!("subagents/agent-{id}.meta.json"));
            let meta = Meta::read(&path);
            if meta.finished == Some(true) && modified_ms(&path) >= Some(since) {
                return None;
            }
            if info.title.is_empty() {
                info.title = meta.description.unwrap_or_default();
            }
            info.agent_type = info.agent_type.or(meta.agent_type);
            info.model = info.model.or(meta.model);
            if info.activity.is_none() {
                let step = last_step(&path.with_extension("").with_extension("jsonl"));
                info.activity = step.unwrap_or_default().activity;
            }
        }
        Some(WorkingTask {
            task: info,
            agents,
            can_stop: false,
        })
    }

    /// Written when a workflow ends. A resumed one still has the file of its earlier end.
    fn has_ended(&self, run: &str, since: u64) -> bool {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct End {
            status: String,
            start_time: u64,
        }
        let path = self.dir.join(format!("workflows/{run}.json"));
        modified_ms(&path) >= Some(since)
            && fs::read(&path)
                .ok()
                .and_then(|text| transcript::parse::<End>(&text).ok())
                .is_some_and(|end| end_state(&end.status).is_some() && end.start_time >= since)
    }

    fn agents(&self, run: &str, since: u64) -> Vec<TaskInfo> {
        let dir = self.dir.join("subagents/workflows").join(run);
        let open = self
            .state
            .transcripts
            .open_agents(&dir.join("journal.jsonl"));
        let open = open.unwrap_or_default().into_iter();
        open.filter_map(|agent| describe_agent(&dir, agent, since))
            .collect()
    }
}

/// `None` for an agent that has failed, or was cut off before the workflow was resumed.
fn describe_agent(dir: &Path, agent: Started, since: u64) -> Option<TaskInfo> {
    if !is_file_name(&agent.agent_id) {
        return None;
    }
    let path = dir.join(format!("agent-{}.jsonl", agent.agent_id));
    let file = path.metadata().ok()?;
    if millis(file.modified().ok()?) + SLACK_MS < since {
        return None;
    }
    let Step {
        activity,
        is_cut_off,
    } = last_step(&path).ok()?;
    if is_cut_off {
        return None;
    }
    let meta = Meta::read(&path.with_extension("meta.json"));
    let title = agent.label.or(meta.description).unwrap_or_default();
    Some(TaskInfo {
        key: agent.agent_id,
        // Unlike other subagents it cannot get messages.
        kind: TaskKind::Other,
        title,
        agent_type: agent.phase.or(meta.agent_type),
        model: meta.model,
        state: TaskState::Running,
        background: false,
        activity,
        tool_count: 0,
        started_at_ms: file.created().ok().map(millis),
        ended_at_ms: None,
    })
}

fn modified_ms(path: &Path) -> Option<u64> {
    Some(millis(path.metadata().ok()?.modified().ok()?))
}

pub(crate) fn is_file_name(id: &str) -> bool {
    let is_plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    !id.is_empty() && id.bytes().all(is_plain)
}
