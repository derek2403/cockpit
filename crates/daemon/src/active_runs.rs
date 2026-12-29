//! A snapshot of unfinished turns, including unresolved ones from earlier starts.
//! Loading it never creates a session, queues a prompt or resumes a Brain step.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
};
use protocol::{DashboardEvent, InterruptedRun, LiveMessage, Recovery, RunOptions};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    routes::{ApiFailure, Reply, bad_request, blocking, internal},
    runner::{self, Prompt},
    state::{Shared, lock, read_private, write_private},
};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Record {
    #[serde(flatten)]
    run: InterruptedRun,
    options: RunOptions,
    // Only turns started by this process can be updated by the runner.
    #[serde(skip)]
    live: bool,
}

pub(crate) struct Store {
    path: PathBuf,
    records: Mutex<Vec<Record>>,
}

const GONE: &str = "This interrupted message has already been handled.";

impl Store {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("active-runs.json");
        Self {
            records: Mutex::new(read_private(&path)),
            path,
        }
    }

    fn save(&self, records: &[Record]) -> std::io::Result<()> {
        write_private(&self.path, &serde_json::to_vec(records)?)
    }

    // A second device may have dropped or sent the same message while a
    // prompt was being checked. Consume it in the same write as the new run.
    pub fn begin(
        &self,
        run: InterruptedRun,
        options: RunOptions,
        recovered: Option<&str>,
    ) -> Result<(), String> {
        let mut records = lock(&self.records);
        let mut next = records.clone();
        if let Some(id) = recovered {
            remove_message(&mut next, id)?;
        }
        next.push(Record {
            run,
            options,
            live: true,
        });
        self.save(&next)
            .map_err(|e| format!("Cannot save the running chat: {e}"))?;
        *records = next;
        Ok(())
    }

    /// A read or a finished run cannot be undone if the disk fills up.
    /// Keep the latest snapshot in memory so the next write catches up.
    pub fn update(&self, session: Uuid, waiting: Option<&[LiveMessage]>) -> std::io::Result<()> {
        let mut records = lock(&self.records);
        let id = session.to_string();
        if let Some(i) = records
            .iter()
            .position(|r| r.live && r.run.session_id == id)
        {
            if let Some(messages) = waiting {
                records[i].run.messages = messages.to_vec();
            } else {
                records.remove(i);
            }
            self.save(&records)?;
        }
        Ok(())
    }

    fn prompt(&self, id: &str) -> Result<(Uuid, String, String, RunOptions), ApiFailure> {
        let records = lock(&self.records);
        let (record, message) = records
            .iter()
            .filter(|r| !r.live)
            .find_map(|r| r.run.messages.iter().find(|m| m.id == id).map(|m| (r, m)))
            .ok_or_else(|| bad_request(GONE))?;
        let session = Uuid::parse_str(&record.run.session_id).map_err(|_| internal())?;
        Ok((
            session,
            record.run.folder.clone(),
            message.text.clone(),
            record.options.clone(),
        ))
    }
}

fn remove_message(records: &mut Vec<Record>, id: &str) -> Result<(), &'static str> {
    for (i, record) in records.iter_mut().enumerate().filter(|(_, r)| !r.live) {
        if let Some(at) = record.run.messages.iter().position(|m| m.id == id) {
            record.run.messages.remove(at);
            if record.run.messages.is_empty() {
                records.remove(i);
            }
            return Ok(());
        }
    }
    Err(GONE)
}

pub async fn list(State(state): State<Shared>) -> Reply<Vec<InterruptedRun>> {
    blocking(move || {
        lock(&state.active_runs.records)
            .iter()
            .filter(|r| !r.live)
            .map(|r| r.run.clone())
            .collect()
    })
    .await
    .map(Json)
}

pub async fn recover(
    State(state): State<Shared>,
    body: Result<Json<Recovery>, JsonRejection>,
) -> Reply<()> {
    let Json(action) = body.map_err(|e| ApiFailure(e.status(), e.body_text()))?;
    if let Recovery::Send { message_id } = action {
        let (id, folder, text, options) = state.active_runs.prompt(&message_id)?;
        runner::start(
            &state,
            &state.runner.session(id),
            folder,
            Prompt::Recovered { text, message_id },
            options,
            vec![],
        )
        .await
        .map_err(|e| bad_request(&e))?;
    } else {
        let shared = state.clone();
        blocking(move || {
            let _role = shared.work_blocking()?;
            let store = &shared.active_runs;
            let mut records = lock(&store.records);
            let mut next = records.clone();
            match action {
                Recovery::Drop { message_id } => {
                    remove_message(&mut next, &message_id).map_err(bad_request)?
                }
                Recovery::Dismiss { run_id, session_id } => {
                    next.retain(|r| {
                        r.live
                            || r.run.run_id != run_id
                            || r.run.session_id != session_id
                            || !r.run.messages.is_empty()
                    });
                }
                Recovery::Send { .. } => unreachable!(),
            }
            store.save(&next).map_err(|_| internal())?;
            *records = next;
            Ok::<_, ApiFailure>(())
        })
        .await??;
    }
    state.notify(DashboardEvent::InterruptedChanged);
    Ok(Json(()))
}
