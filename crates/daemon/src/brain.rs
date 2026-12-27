//! A task holds references to ordinary chats. Keep their transcripts and
//! process lifetimes independent of the room and its membership.
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
};
use protocol::{BrainAction, BrainMember, BrainTask, DashboardEvent, MAX_PROMPT_BYTES};
use uuid::Uuid;

use crate::{
    routes::{self, ApiFailure, Reply, bad_request, blocking, not_saved, resolve, session_id},
    runner,
    state::{Shared, lock, read_private, write_private},
};

mod clusters;
pub(crate) mod planning;
pub(crate) use clusters::delegation;

pub(crate) struct Rooms {
    path: PathBuf,
    current: Mutex<Vec<BrainTask>>,
    planning: Mutex<planning::Ledger>,
    /// Serialize roster changes through the first prompt. Runs only read
    /// current, so even a new member sees its role when it starts.
    writer: tokio::sync::Mutex<()>,
}

impl Rooms {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("brain.json");
        Self {
            current: Mutex::new(read_private(&path)),
            planning: Mutex::new(planning::Ledger::load(dir)),
            writer: Default::default(),
            path,
        }
    }

    async fn save(&self, next: Vec<BrainTask>) -> Result<(), ApiFailure> {
        let path = self.path.clone();
        let saved = blocking(move || {
            let bytes = serde_json::to_vec(&next).map_err(|_| routes::internal())?;
            write_private(&path, &bytes).map_err(|e| not_saved("brain.json", &e))?;
            Ok::<_, ApiFailure>(next)
        })
        .await??;
        *lock(&self.current) = saved;
        Ok(())
    }
}

pub async fn list(State(state): State<Shared>) -> Reply<Vec<BrainTask>> {
    blocking(move || {
        let open = state.opened.usable();
        Json(
            lock(&state.brain.current)
                .iter()
                .filter(|t| open.iter().any(|f| f.name == t.folder))
                .cloned()
                .collect(),
        )
    })
    .await
}

pub async fn change(
    State(state): State<Shared>,
    body: Result<Json<BrainAction>, JsonRejection>,
) -> Reply<BrainTask> {
    let Json(action) =
        body.map_err(|e| ApiFailure(e.status(), "Cannot read the task change".into()))?;
    // Finish a write even if a phone loses its connection mid-request.
    state
        .tasks
        .spawn(apply(state.clone(), action))
        .await
        .map_err(|_| routes::internal())?
}

fn label(text: &str) -> Result<String, ApiFailure> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() || text.chars().count() > 120 {
        return Err(bad_request("Use a name or title of 1 to 120 characters"));
    }
    Ok(text)
}

async fn apply(state: Shared, action: BrainAction) -> Reply<BrainTask> {
    let rooms = &state.brain;
    let _write = rooms.writer.lock().await;
    let mut next = lock(&rooms.current).clone();
    let (index, path) = match &action {
        BrainAction::Create {
            folder,
            title,
            goal,
        } => {
            let path = resolve(&state, folder).await?;
            let goal = goal.trim();
            if goal.is_empty() || goal.chars().count() > 8000 {
                return Err(bad_request("Use a goal of 1 to 8000 characters"));
            }
            next.push(BrainTask {
                id: Uuid::new_v4().to_string(),
                folder: folder.clone(),
                title: label(title)?,
                goal: goal.to_owned(),
                done: false,
                members: vec![],
            });
            (next.len() - 1, path)
        }
        BrainAction::SetDone { id, .. }
        | BrainAction::Invite { id, .. }
        | BrainAction::Cluster { id, .. }
        | BrainAction::Configure { id, .. }
        | BrainAction::Attach { id, .. }
        | BrainAction::Remove { id, .. } => {
            let index = next
                .iter()
                .position(|t| t.id == *id)
                .ok_or_else(|| bad_request("Unknown task"))?;
            (index, resolve(&state, &next[index].folder).await?)
        }
    };
    let folder = next[index].folder.clone();
    if next[index].done
        && matches!(
            action,
            BrainAction::Attach { .. }
                | BrainAction::Invite { .. }
                | BrainAction::Cluster { .. }
                | BrainAction::Configure { .. }
        )
    {
        return Err(bad_request("Reopen the task before changing a cluster"));
    }
    // A run and a change to that chat's membership cannot pass each other.
    // Keep the session alive until the new roster is durable.
    let session;
    let _starting;
    let mut first = None;
    match action {
        BrainAction::Create { .. } => {}
        BrainAction::SetDone { done, .. } => next[index].done = done,
        BrainAction::Invite {
            name,
            agent,
            options,
            message,
            ..
        } => {
            if message.trim().is_empty() || message.len() > MAX_PROMPT_BYTES {
                return Err(bad_request("Enter a first message of at most 1 MB"));
            }
            let id = clusters::add(
                &state,
                &mut next[index],
                path,
                name,
                agent,
                options.clone(),
                vec![],
            )
            .await?;
            first = Some((id, options, message));
        }
        BrainAction::Cluster {
            name,
            agent,
            options,
            roles,
            ..
        } => {
            clusters::add(&state, &mut next[index], path, name, agent, options, roles).await?;
        }
        BrainAction::Attach {
            name,
            session_id: raw,
            ..
        } => {
            let name = label(&name)?;
            let id = session_id(&raw)?;
            let key = id.to_string();
            if next
                .iter()
                .any(|t| t.members.iter().any(|m| m.session_id == key))
            {
                return Err(bad_request("This chat already belongs to a task"));
            }
            session = state.runner.session(id);
            _starting = session.starting.lock().await;
            if session.is_active() {
                return Err(bad_request("Wait for this chat to finish before adding it"));
            }
            let shared = state.clone();
            blocking(move || runner::check(&shared, &folder, id))
                .await?
                .map_err(|e| bad_request(&e))?;
            next[index].members.push(BrainMember {
                session_id: key,
                name,
                agent: state.chats.get(id).map(|c| c.agent).unwrap_or_default(),
                options: Default::default(),
                roles: vec![],
            });
        }
        BrainAction::Remove {
            session_id: ref raw,
            ..
        }
        | BrainAction::Configure {
            session_id: ref raw,
            ..
        } => {
            let id = session_id(raw)?;
            let key = id.to_string();
            let members = &mut next[index].members;
            let at = members
                .iter()
                .position(|m| m.session_id == key)
                .ok_or_else(|| bad_request("This chat is not a member of the task"))?;
            session = state.runner.session(id);
            _starting = session.starting.lock().await;
            if session.is_active() {
                return Err(bad_request(
                    "Wait for this chat to finish before changing its cluster",
                ));
            }
            if let BrainAction::Configure {
                name,
                options,
                mut roles,
                ..
            } = action
            {
                let member = &mut members[at];
                clusters::validate(member.agent, &options, &mut roles)?;
                member.name = label(&name)?;
                member.options = options;
                member.roles = roles;
            } else {
                members.remove(at);
            }
        }
    }
    let updated = next[index].clone();
    rooms.save(next).await?;
    state.notify(DashboardEvent::BrainChanged);
    if let Some((id, options, message)) = first {
        runner::start(
            &state,
            &state.runner.session(id),
            updated.folder.clone(),
            runner::Prompt::Text(message),
            options,
            vec![],
        )
        .await
        .map_err(|e| {
            bad_request(&format!(
                "Agent added, but the message could not start. {e}"
            ))
        })?;
    }
    Ok(Json(updated))
}
