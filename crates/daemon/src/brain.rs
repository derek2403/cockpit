//! A task holds references to ordinary chats. Keep their transcripts and
//! process lifetimes independent of the room and its membership.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
};
use protocol::{
    BrainAction, BrainMember, BrainSaved, BrainTask, DashboardEvent, LeftCopy, MAX_PROMPT_BYTES,
};
use uuid::Uuid;

use crate::{
    routes::{self, ApiFailure, Reply, bad_request, blocking, not_saved, resolve, session_id},
    runner,
    state::{Shared, lock, read_private, write_private},
};

pub(crate) mod board;
mod branches;
mod budget;
pub(crate) mod clusters;
pub(crate) mod mcp;
pub(crate) mod planning;
mod quote;
pub(crate) mod review;
pub(crate) mod usage;
pub(crate) use clusters::delegation;

pub(crate) struct Rooms {
    pub(crate) usage: usage::Ledger,
    pub(crate) tools: mcp::Registry,
    path: PathBuf,
    current: Mutex<Vec<BrainTask>>,
    planning: Mutex<planning::Ledger>,
    board: board::Store,
    /// Serialize roster changes through the first prompt. Runs only read
    /// current, so even a new member sees its role when it starts.
    writer: tokio::sync::Mutex<()>,
}

impl Rooms {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("brain.json");
        Self {
            usage: usage::Ledger::load(dir),
            tools: Default::default(),
            current: Mutex::new(read_private(&path)),
            board: board::Store::load(dir),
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

    /// What the members are called, by their chat.
    pub(crate) fn names(&self) -> HashMap<String, String> {
        let tasks = lock(&self.current);
        let members = tasks.iter().flat_map(|t| &t.members);
        members
            .map(|m| (m.session_id.clone(), m.name.clone()))
            .collect()
    }

    /// The task that a chat is a member of, and what it is called there.
    pub(crate) fn place(&self, session: &str) -> Option<protocol::TaskRef> {
        let tasks = lock(&self.current);
        tasks.iter().find_map(|task| {
            let member = task.members.iter().find(|m| m.session_id == session)?;
            Some(protocol::TaskRef {
                id: task.id.clone(),
                title: task.title.clone(),
                cluster: member.name.clone(),
            })
        })
    }

    /// The name of a member's chat is its name in the task.
    pub(crate) async fn rename(
        &self,
        state: &Shared,
        session: Uuid,
        name: &str,
    ) -> Result<(), ApiFailure> {
        let _write = self.writer.lock().await;
        let mut next = lock(&self.current).clone();
        let id = session.to_string();
        let mut members = next.iter_mut().flat_map(|t| &mut t.members);
        let Some(member) = members.find(|m| m.session_id == id) else {
            return Ok(());
        };
        member.name = crate::sessions::title(name)?;
        self.save(next).await?;
        state.notify(DashboardEvent::BrainChanged);
        Ok(())
    }

    /// A checkout assignment is rechecked on every prompt in case the managed
    /// registry was removed or replaced since the member was attached.
    pub(crate) async fn check_checkout(&self, state: &Shared, session: Uuid) -> Result<(), String> {
        let key = session.to_string();
        let assignment = lock(&self.current).iter().find_map(|task| {
            task.members
                .iter()
                .find(|m| m.session_id == key)
                .and_then(|member| {
                    member
                        .folder
                        .as_ref()
                        .map(|folder| (task.folder.clone(), folder.clone()))
                })
        });
        let Some((owner, folder)) = assignment else {
            return Ok(());
        };
        let shared = state.clone();
        let found = blocking(move || {
            crate::changes::worktrees::is_brain_checkout(&shared, &owner, &folder, &key)
        })
        .await
        .map_err(|_| "Could not verify the managed checkout".to_owned())?;
        if found {
            Ok(())
        } else {
            Err("This Brain member's managed checkout is no longer available".into())
        }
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
) -> Reply<BrainSaved> {
    let Json(action) =
        body.map_err(|e| ApiFailure(e.status(), "Cannot read the task change".into()))?;
    let shared = state.clone();
    let work = async move {
        let mut copies = Vec::new();
        match apply(shared, action, &mut copies).await {
            Ok(Json(task)) => Ok(Json(BrainSaved { task, copies })),
            Err(mut failure) => {
                // An error carries nothing but its words.
                for copy in &copies {
                    failure.1 = format!("{} {}", failure.1, copy.words());
                }
                Err(failure)
            }
        }
    };
    // Finish a write even if a phone loses its connection mid-request.
    state
        .tasks
        .spawn(work)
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

fn set_done(task: &mut BrainTask, done: bool) {
    if task.done != done {
        task.done = done;
        task.done_at_ms = done.then(|| crate::state::now_ms() as i64);
    }
}

/// Whether there is anything to delete or to sum up in this chat.
async fn was_used(state: &Shared, id: Uuid) -> Result<bool, ApiFailure> {
    if let Some(chat) = state.chats.get(id)
        && chat.agent == protocol::Agent::Codex
    {
        return Ok(chat.thread.is_some());
    }
    let shared = state.clone();
    blocking(move || !crate::folders::transcripts_of(&shared, id).is_empty()).await
}

async fn delete_chat(state: &Shared, id: Uuid) -> Result<(), ApiFailure> {
    if !was_used(state, id).await? {
        return Ok(());
    }
    routes::delete_chat(state, id).await
}

/// The copy of the project that was made for a cluster goes once the cluster has left a
/// task that is done, if nothing is lost by that. Says what became of it, if it had one.
async fn tidy(state: &Shared, owner: &str, member: &BrainMember) -> Option<LeftCopy> {
    let folder = member.folder.as_ref()?;
    let (chat, name) = (&member.session_id, &member.name);
    Some(crate::changes::worktrees::tidy(state, owner, folder, chat, name).await)
}

/// A cluster has left its summary, so its chat can go, unless the task was reopened
/// meanwhile. Answers with what became of its copy of the project. The caller holds the
/// writer.
async fn dismiss(state: &Shared, task: &str, member: &str) -> Result<Option<LeftCopy>, ApiFailure> {
    let mut next = lock(&state.brain.current).clone();
    let Some(task) = next.iter_mut().find(|t| t.id == task && t.done) else {
        return Ok(None);
    };
    let id = session_id(member)?;
    // Refused if somebody has already sent it something else.
    delete_chat(state, id).await?;
    let owner = task.folder.clone();
    let at = task.members.iter().position(|m| m.session_id == member);
    let gone = at.map(|at| task.members.remove(at));
    state.brain.save(next).await?;
    state.notify(DashboardEvent::BrainChanged);
    state.notify(DashboardEvent::FoldersChanged);
    // Only now that no cluster works in it any more.
    match &gone {
        Some(gone) => Ok(tidy(state, &owner, gone).await),
        None => Ok(None),
    }
}

/// The chats of a task that is done, and with `whole` the task too. What cannot be deleted
/// stays a member, so nothing is lost out of sight. `copies` gets what became of the
/// folders of those that went. The caller holds the writer.
async fn delete(
    state: &Shared,
    mut next: Vec<BrainTask>,
    index: usize,
    whole: bool,
    copies: &mut Vec<LeftCopy>,
) -> Reply<BrainTask> {
    if !next[index].done {
        return Err(bad_request("Mark the task done first"));
    }
    let mut chats = Vec::new();
    for member in &next[index].members {
        let id = session_id(&member.session_id)?;
        if state.runner.session(id).is_active() {
            let why = format!("{} is still working. Stop it first.", member.name);
            return Err(bad_request(&why));
        }
        chats.push(id);
    }
    let mut failure = None;
    let mut gone = Vec::new();
    for id in chats {
        if let Err(e) = delete_chat(state, id).await {
            let name = &next[index].members[0].name;
            failure = Some(ApiFailure(e.0, format!("{name} is still there. {}", e.1)));
            break;
        }
        gone.push(next[index].members.remove(0));
    }
    let updated = next[index].clone();
    let is_gone = whole && failure.is_none();
    if is_gone {
        planning::forget(state, &updated).await?;
        board::forget(state, &updated).await?;
        next.remove(index);
    }
    state.brain.save(next).await?;
    state.notify(DashboardEvent::BrainChanged);
    state.notify(DashboardEvent::FoldersChanged);
    // Only now that no cluster works in them any more.
    for member in &gone {
        copies.extend(tidy(state, &updated.folder, member).await);
    }
    failure.map_or(Ok(Json(updated)), Err)
}

async fn apply(state: Shared, action: BrainAction, copies: &mut Vec<LeftCopy>) -> Reply<BrainTask> {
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
                done_at_ms: None,
                members: vec![],
            });
            (next.len() - 1, path)
        }
        BrainAction::SetDone { id, .. }
        | BrainAction::Invite { id, .. }
        | BrainAction::Cluster { id, .. }
        | BrainAction::Configure { id, .. }
        | BrainAction::Attach { id, .. }
        | BrainAction::AssignCheckout { id, .. }
        | BrainAction::Separate { id }
        | BrainAction::Combine { id }
        | BrainAction::Remove { id, .. }
        | BrainAction::Close { id }
        | BrainAction::DeleteClusters { id }
        | BrainAction::Delete { id } => {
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
                | BrainAction::AssignCheckout { .. }
                | BrainAction::Separate { .. }
        )
    {
        return Err(bad_request("Reopen the task before changing a cluster"));
    }
    if let BrainAction::DeleteClusters { .. } | BrainAction::Delete { .. } = action {
        let whole = matches!(action, BrainAction::Delete { .. });
        return delete(&state, next, index, whole, copies).await;
    }
    rooms.board.protect_plan(&next[index], &action)?;
    match action {
        BrainAction::Separate { .. } => return branches::separate(&state, next, index, path).await,
        BrainAction::Combine { .. } => return branches::combine(&state, &next[index]).await,
        _ => {}
    }
    if let BrainAction::Close { .. } = action {
        return planning::close(&state, next, index, copies).await;
    }
    // A run and a change to that chat's membership cannot pass each other.
    // Keep the session alive until the new roster is durable.
    let session;
    let _starting;
    let previous;
    let _previous_start;
    let mut first = None;
    let mut moved = None;
    match action {
        BrainAction::Create { .. }
        | BrainAction::Separate { .. }
        | BrainAction::Combine { .. }
        | BrainAction::Close { .. }
        | BrainAction::DeleteClusters { .. }
        | BrainAction::Delete { .. } => {}
        BrainAction::SetDone { done, .. } => set_done(&mut next[index], done),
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
                clusters::ClusterSetup {
                    agent,
                    options: options.clone(),
                    roles: vec![],
                    helper: None,
                    max_subagents: None,
                    max_depth: None,
                },
            )
            .await?;
            first = Some((id, options, message));
        }
        BrainAction::Cluster {
            name,
            agent,
            options,
            roles,
            helper,
            max_subagents,
            max_depth,
            ..
        } => {
            clusters::add(
                &state,
                &mut next[index],
                path,
                name,
                clusters::ClusterSetup {
                    agent,
                    options,
                    roles,
                    helper,
                    max_subagents,
                    max_depth,
                },
            )
            .await?;
        }
        BrainAction::Attach {
            name,
            session_id: raw,
            folder: selected_folder,
            copy_from,
            ..
        } => {
            let name = label(&name)?;
            let id = session_id(&raw)?;
            let member_folder = selected_folder.unwrap_or_else(|| folder.clone());
            let member_path = resolve(&state, &member_folder).await?;
            let shared = state.clone();
            let owner = folder.clone();
            let checkout = member_folder.clone();
            let session_key = id.to_string();
            if member_folder != folder
                && !blocking(move || {
                    crate::changes::worktrees::is_brain_checkout(
                        &shared,
                        &owner,
                        &checkout,
                        &session_key,
                    )
                })
                .await?
            {
                return Err(bad_request(
                    "Choose a chat created in this task's managed worktree",
                ));
            }
            let shared = state.clone();
            if !blocking(move || shared.trust.is_trusted(&member_path)).await? {
                return Err(bad_request(
                    "Trust this exact checkout before attaching its chat",
                ));
            }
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
            let check_folder = member_folder.clone();
            blocking(move || runner::check(&shared, &check_folder, id))
                .await?
                .map_err(|e| bad_request(&e))?;
            let mut member = BrainMember {
                session_id: key,
                name,
                agent: state.chats.get(id).map(|c| c.agent).unwrap_or_default(),
                options: Default::default(),
                folder: (member_folder != folder).then_some(member_folder),
                helper: None,
                max_subagents: None,
                max_depth: None,
                roles: vec![],
            };
            if let Some(source) = copy_from {
                let original = next[index]
                    .members
                    .iter()
                    .find(|m| m.session_id == source)
                    .ok_or_else(|| bad_request("The original cluster is no longer here"))?;
                if member.folder.is_none()
                    || member.agent != original.agent
                    || original.helper.is_some()
                {
                    return Err(bad_request(
                        "Use a managed checkout and the same lead agent",
                    ));
                }
                member.options.clone_from(&original.options);
                member.roles.clone_from(&original.roles);
                member.max_subagents = original.max_subagents;
                member.max_depth = original.max_depth;
            }
            next[index].members.push(member);
        }
        BrainAction::AssignCheckout {
            session_id: old_raw,
            checkout_session_id: new_raw,
            folder: checkout_folder,
            ..
        } => {
            let old_id = session_id(&old_raw)?;
            let new_id = session_id(&new_raw)?;
            if old_id == new_id {
                return Err(bad_request("Choose a different checkout chat"));
            }
            let old_key = old_id.to_string();
            let new_key = new_id.to_string();
            let position = next[index]
                .members
                .iter()
                .position(|m| m.session_id == old_key)
                .ok_or_else(|| bad_request("This chat is not a member of the task"))?;
            if next
                .iter()
                .flat_map(|t| &t.members)
                .any(|m| m.session_id == new_key)
            {
                return Err(bad_request("This checkout chat already belongs to a task"));
            }
            let member_path = resolve(&state, &checkout_folder).await?;
            let shared = state.clone();
            let owner = folder.clone();
            let checkout = checkout_folder.clone();
            let key = new_key.clone();
            if !blocking(move || {
                crate::changes::worktrees::is_brain_checkout(&shared, &owner, &checkout, &key)
            })
            .await?
            {
                return Err(bad_request(
                    "Choose a chat created in this task's managed worktree",
                ));
            }
            let shared = state.clone();
            if !blocking(move || shared.trust.is_trusted(&member_path)).await? {
                return Err(bad_request("Trust this exact checkout before assigning it"));
            }
            if state
                .chats
                .get(new_id)
                .is_none_or(|chat| chat.agent != next[index].members[position].agent)
            {
                return Err(bad_request("Use a checkout chat with the same agent"));
            }
            // The roster writer serializes assignments. Keep both chat start
            // locks until the replacement has been published and saved.
            previous = state.runner.session(old_id);
            session = state.runner.session(new_id);
            _previous_start = previous.starting.lock().await;
            _starting = session.starting.lock().await;
            if previous.is_active() || session.is_active() {
                return Err(bad_request(
                    "Wait for both chats to finish before assigning the checkout",
                ));
            }
            let shared = state.clone();
            let check_folder = checkout_folder.clone();
            blocking(move || runner::check(&shared, &check_folder, new_id))
                .await?
                .map_err(|e| bad_request(&e))?;
            moved = Some((old_key, new_key.clone()));
            next[index].members[position].session_id = new_key;
            next[index].members[position].folder = Some(checkout_folder);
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
                helper,
                max_subagents,
                max_depth,
                ..
            } = action
            {
                clusters::validate_helper(helper.as_deref())?;
                let member = &mut members[at];
                clusters::validate(member.agent, &options, &mut roles, max_subagents, max_depth)?;
                member.name = label(&name)?;
                member.options = options;
                member.roles = roles;
                member.helper = helper;
                member.max_subagents = max_subagents;
                member.max_depth = max_depth;
            } else {
                members.remove(at);
            }
        }
    }
    let updated = next[index].clone();
    rooms.save(next).await?;
    if let Some(moved) = moved {
        board::reassign(&state, &updated, &[moved], None).await?;
    }
    state.notify(DashboardEvent::BrainChanged);
    // Members are listed under their task.
    state.notify(DashboardEvent::FoldersChanged);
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
