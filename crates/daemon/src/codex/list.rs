//! Session lists never wait for the app-server. A changed snapshot asks the
//! existing dashboard clients to fetch the merged list again.
use crate::{
    state::{Shared, lock},
    transcript::title_from_prompt,
};
use protocol::{Agent, DashboardEvent, SessionSummary};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Mutex,
};
use uuid::Uuid;

#[derive(Default)]
pub struct Index(Mutex<HashMap<String, Folder>>);

#[derive(Default)]
struct Folder {
    rows: Vec<SessionSummary>,
    refreshing: bool,
    again: bool,
    edited: bool,
}

impl Index {
    pub fn rows(&self, name: &str) -> Vec<SessionSummary> {
        lock(&self.0)
            .get(name)
            .map(|f| f.rows.clone())
            .unwrap_or_default()
    }

    pub fn refresh(&self, state: &Shared, name: &str) {
        if state.config.codex_bin.is_none() {
            return;
        }
        {
            let mut folders = lock(&self.0);
            let folder = folders.entry(name.into()).or_default();
            if folder.refreshing {
                folder.again = true;
                return;
            }
            folder.refreshing = true;
        }
        let name = name.to_owned();
        let shared = state.clone();
        state.tasks.spawn(async move {
            loop {
                let result = load(&shared, &name, false).await;
                let mut folders = lock(&shared.codex_index.0);
                let Some(folder) = folders.get_mut(&name) else {
                    return;
                };
                // A rename or archive can overtake an earlier list request.
                if !std::mem::take(&mut folder.edited)
                    && let Ok(rows) = result
                    && rows != folder.rows
                {
                    folder.rows = rows;
                    shared.notify(DashboardEvent::FoldersChanged);
                }
                if !std::mem::take(&mut folder.again) || shared.shutdown.is_cancelled() {
                    folder.refreshing = false;
                    return;
                }
            }
        });
    }

    pub fn changed(&self, state: &Shared, folder: &str, id: Uuid, title: Option<String>) {
        if let Some(f) = lock(&self.0).get_mut(folder) {
            f.edited = f.refreshing;
            if let Some(title) = title {
                if let Some(row) = f
                    .rows
                    .iter_mut()
                    .find(|row| row.session_id == id.to_string())
                {
                    row.title = title;
                }
            } else {
                f.rows.retain(|row| row.session_id != id.to_string());
            }
        }
        self.refresh(state, folder);
    }
}

pub(crate) async fn load(
    state: &Shared,
    name: &str,
    archived: bool,
) -> Result<Vec<SessionSummary>, String> {
    let cwd = state.opened.resolve(name).ok_or("Folder closed")?;
    if !state.trust.is_trusted(&cwd) {
        return Ok(vec![]);
    }
    let client = state.codex.connect(state).await?;
    let mut cursor = Value::Null;
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    loop {
        let page = client
            .call(
                "thread/list",
                json!({"cwd":cwd,"archived":archived,"cursor":cursor,"limit":100}),
            )
            .await?;
        let threads = page["data"].as_array().ok_or("Invalid Codex list")?;
        for thread in threads {
            let Some(id) = thread["id"].as_str() else {
                continue;
            };
            if thread["cwd"].as_str().map(Path::new) != Some(cwd.as_path())
                || thread["ephemeral"] == true
                || !thread["parentThreadId"].is_null()
                || thread["source"].get("subAgent").is_some()
                || thread["source"] == "subAgent"
                || !seen.insert(id.to_owned())
            {
                continue;
            }
            let title = thread["name"]
                .as_str()
                .and_then(title_from_prompt)
                .or_else(|| thread["preview"].as_str().and_then(title_from_prompt))
                .unwrap_or_else(|| "Untitled chat".into());
            rows.push(SessionSummary {
                pinned: false,
                in_task: false,
                agent: Agent::Codex,
                session_id: id.into(),
                title,
                updated_at_ms: thread["updatedAt"]
                    .as_u64()
                    .unwrap_or_default()
                    .saturating_mul(1000),
                message_count: 0,
                running: false,
                waiting: false,
                open_elsewhere: false,
                flag: None,
            });
        }
        let Some(next) = page["nextCursor"].as_str() else {
            break;
        };
        if cursor == next || threads.is_empty() {
            break;
        }
        cursor = json!(next);
    }
    if state.opened.resolve(name).as_ref() != Some(&cwd) {
        return Err("Folder closed".into());
    }
    let folder = name.to_owned();
    let shared = state.clone();
    tokio::task::spawn_blocking(move || {
        shared.chats.identify(&folder, &mut rows)?;
        rows.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        Ok::<_, std::io::Error>(rows)
    })
    .await
    .map_err(|_| "Cannot open Codex chats")?
    .map_err(|_| "Cannot save Codex chats".into())
}
