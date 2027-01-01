//! Only the authenticated dashboard can approve cards or set project commands.
//! Every change (including a reservation for a run) is durable before publication.
mod confine;
mod engine;
mod proposal;
mod verify;

use super::*;
use axum::extract::Query;
pub(crate) use engine::{Answer, wake};
use protocol::{
    Board, BoardAction, BoardCard, BoardRequest, BrainProgress, CardDraft, CardState::*, StepEnd,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use tokio_util::sync::CancellationToken;

const FILE: &str = "brain-board.json";
type Projects = HashMap<String, Project>;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Project {
    revision: u64,
    commands: Vec<String>,
    /// Run them with all the rights of the user.
    #[serde(default)]
    unprotected: bool,
    max_parallel: u8,
    tasks: HashMap<String, Vec<BoardCard>>,
}

impl Default for Project {
    fn default() -> Self {
        Self {
            revision: 0,
            commands: vec![],
            unprotected: false,
            max_parallel: 2,
            tasks: HashMap::new(),
        }
    }
}

impl Project {
    fn view(&self, id: &str) -> Board {
        Board {
            revision: self.revision,
            cards: self.tasks.get(id).cloned().unwrap_or_default(),
            commands: self.commands.clone(),
            unprotected: self.unprotected,
            max_parallel: self.max_parallel,
        }
    }

    fn active(&self) -> bool {
        self.tasks.values().flatten().any(reserved)
    }
}

fn reserved(card: &BoardCard) -> bool {
    matches!(card.state, Queued | Running | Checking)
}

fn at_work<'a>(cards: impl Iterator<Item = &'a BoardCard>) -> (u32, HashSet<Uuid>) {
    let (mut steps, mut chats) = (0, HashSet::new());
    for card in cards.filter(|card| reserved(card)) {
        steps += 1;
        // One that is queued has no turn yet. What its chat does now is something else.
        if card.state != Queued {
            chats.extend(card.draft.session_id.parse::<Uuid>().ok());
        }
    }
    (steps, chats)
}

pub(super) struct Store {
    projects: Mutex<Projects>,
    stops: Mutex<HashMap<String, CancellationToken>>,
}

impl Rooms {
    /// After all tracked tasks have drained there is no dispatcher left to
    /// record the interruption of steps still waiting in the queue.
    pub(crate) fn interrupt_board(&self, dir: &Path) -> std::io::Result<()> {
        Store::interrupt(
            dir,
            &mut lock(&self.board.projects),
            "Interrupted by a host switch. Run it again.",
        )
    }

    /// Whether a task has this folder as its project, or a cluster works in it.
    pub(crate) fn has_folder(&self, folder: &str) -> bool {
        lock(&self.current).iter().any(|t| {
            t.folder == folder
                || t.members
                    .iter()
                    .any(|m| m.folder.as_deref() == Some(folder))
        })
    }

    /// How many steps are queued, run or are being checked, of all tasks, and the chats in
    /// which they do.
    pub(crate) fn steps_at_work(&self) -> (u32, HashSet<Uuid>) {
        let projects = lock(&self.board.projects);
        at_work(projects.values().flat_map(|p| p.tasks.values().flatten()))
    }

    /// How far a step is, if it is still there.
    pub(crate) fn step_state(
        &self,
        folder: &str,
        task: &str,
        step: &str,
    ) -> Option<protocol::CardState> {
        let projects = lock(&self.board.projects);
        let mut cards = projects.get(folder)?.tasks.get(task)?.iter();
        cards.find(|card| card.id == step).map(|card| card.state)
    }

    pub(crate) fn checkout_in_use(&self, folder: &str) -> bool {
        let tasks = lock(&self.current);
        let projects = lock(&self.board.projects);
        tasks.iter().any(|t| {
            projects
                .get(&t.folder)
                .and_then(|p| p.tasks.get(&t.id))
                .is_some_and(|cards| {
                    cards.iter().any(|c| {
                        matches!(c.state, Running | Checking)
                            && owner(t, c)
                                .is_ok_and(|m| m.folder.as_ref().unwrap_or(&t.folder) == folder)
                    })
                })
        })
    }
}

impl Store {
    pub(super) fn load(dir: &Path) -> Self {
        let mut projects: Projects = read_private(&dir.join(FILE));
        if let Err(e) = Self::interrupt(
            dir,
            &mut projects,
            "Interrupted by a restart. Run it again.",
        ) {
            tracing::warn!("Could not persist interrupted cards: {e}");
        }
        Self {
            projects: Mutex::new(projects),
            stops: Mutex::default(),
        }
    }

    fn interrupt(dir: &Path, projects: &mut Projects, reason: &str) -> std::io::Result<()> {
        let mut interrupted = false;
        for project in projects.values_mut() {
            if project.active() {
                interrupted = true;
                project.revision += 1;
                for card in project.tasks.values_mut().flatten().filter(|c| reserved(c)) {
                    card.state = Interrupted;
                    card.error = reason.into();
                }
            }
        }
        if interrupted {
            write_private(&dir.join(FILE), &serde_json::to_vec(projects)?)?;
        }
        Ok(())
    }

    fn project(&self, task: &BrainTask) -> Project {
        lock(&self.projects)
            .get(&task.folder)
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn protect_plan(
        &self,
        task: &BrainTask,
        action: &BrainAction,
    ) -> Result<(), ApiFailure> {
        let projects = lock(&self.projects);
        let Some(cards) = projects
            .get(&task.folder)
            .and_then(|p| p.tasks.get(&task.id))
        else {
            return Ok(());
        };
        let affected = cards.iter().filter(|c| reserved(c)).any(|c| match action {
            BrainAction::SetDone { done: true, .. }
            | BrainAction::Close { .. }
            | BrainAction::Remove { .. } => true,
            BrainAction::Configure { session_id, .. }
            | BrainAction::AssignCheckout { session_id, .. } => session_id == &c.draft.session_id,
            _ => false,
        });
        if affected {
            return Err(bad_request(
                "Stop the steps that run before changing their clusters or closing the task",
            ));
        }
        Ok(())
    }
}

/// The steps that this change has brought to an end, or to a point where they need the
/// user. What the user did is no news: a step that was accepted or stopped.
fn ended(before: Option<&Project>, after: &Project, is_cut_off: bool) -> Vec<(BoardCard, StepEnd)> {
    let earlier = |task: &str, card: &BoardCard| {
        let mut cards = before?.tasks.get(task)?.iter();
        cards.find(|old| old.id == card.id).map(|old| old.state)
    };
    let mut news = Vec::new();
    for (task, cards) in &after.tasks {
        for card in cards {
            let was = earlier(task, card);
            let end = match card.state {
                _ if was == Some(card.state) => continue,
                Done if was != Some(Review) => StepEnd::Finished,
                Review => StepEnd::Review,
                Failed => StepEnd::Failed,
                Interrupted if is_cut_off || !card.error.starts_with("Stopped") => {
                    StepEnd::Interrupted
                }
                _ => continue,
            };
            news.push((card.clone(), end));
        }
    }
    news
}

// All callers hold Rooms::writer. Never keep a std mutex across an await.
async fn publish(state: &Shared, folder: &str, mut project: Project) -> Result<(), ApiFailure> {
    project.revision += 1;
    let mut projects = lock(&state.brain.board.projects).clone();
    let before = projects.insert(folder.to_owned(), project);
    let path = state.config.state_dir.join(FILE);
    let saved = blocking(move || {
        let bytes = serde_json::to_vec(&projects).map_err(|_| routes::internal())?;
        write_private(&path, &bytes).map_err(|e| not_saved(FILE, &e))?;
        Ok::<_, ApiFailure>(projects)
    })
    .await??;
    let is_cut_off = state.shutdown.is_cancelled();
    let after = saved.get(folder);
    let news = after.map(|after| ended(before.as_ref(), after, is_cut_off));
    *lock(&state.brain.board.projects) = saved;
    state.notify(DashboardEvent::BrainChanged);
    for (card, end) in news.unwrap_or_default() {
        crate::journal::step_ended(state, folder, card, end);
    }
    Ok(())
}

/// The leads who have a step that can start, unless something runs in this task.
pub(super) fn waiting_leads(state: &Shared, task: &BrainTask) -> Result<Vec<String>, ApiFailure> {
    let project = state.brain.board.project(task);
    let cards = project.tasks.get(&task.id).map_or(&[][..], Vec::as_slice);
    if cards.iter().any(reserved) {
        return Err(bad_request(
            "Wait for the steps that run, or stop them first",
        ));
    }
    let ready = cards
        .iter()
        .filter(|c| matches!(c.state, Draft | Failed | Interrupted));
    Ok(ready.map(|c| c.draft.session_id.clone()).collect())
}

/// What keeps the branch of a lead out of the project: a step that was begun and not
/// brought to an end, or that waits for the user.
pub(super) fn unfinished(state: &Shared, task: &BrainTask, lead: &str) -> Option<String> {
    let project = state.brain.board.project(task);
    let mut cards = project.tasks.get(&task.id)?.iter();
    let card = cards.find(|c| {
        c.draft.session_id == lead
            && (c.state == Review || matches!(c.state, Failed | Interrupted) && c.attempts > 0)
    })?;
    Some(card.draft.title.clone())
}

/// Steps go on with the chat that takes the place of another. With `base` all chats that
/// moved start from this commit, which has everything that was done in the project. A
/// finished step stays behind if its work is not in the new folder, so that the steps
/// after it get it merged, or say what is missing. The caller holds the writer.
pub(super) async fn reassign(
    state: &Shared,
    task: &BrainTask,
    moved: &[(String, String)],
    base: Option<&str>,
) -> Result<(), ApiFailure> {
    let mut project = state.brain.board.project(task);
    let before = project.clone();
    for card in project.tasks.get_mut(&task.id).into_iter().flatten() {
        let new = moved
            .iter()
            .find(|(old, _)| *old == card.draft.session_id)
            .map(|(_, new)| new);
        let is_over = matches!(card.state, Done | Review);
        let in_project = new.is_some() || owner(task, card).is_ok_and(|m| m.folder.is_none());
        if is_over && in_project && card.commit.is_none() {
            card.commit = base.map(str::to_owned);
        }
        let Some(new) = new else { continue };
        let old = std::mem::replace(&mut card.draft.session_id, new.clone());
        if is_over && !engine::has_work(state, task, card).await {
            card.draft.session_id = old;
        }
    }
    if base.is_some() {
        let own = task.members.iter().filter(|m| m.folder.is_some());
        project.max_parallel = project.max_parallel.max(own.count().min(8) as u8);
    }
    if project == before {
        return Ok(());
    }
    publish(state, &task.folder, project).await
}

pub(super) async fn forget(state: &Shared, task: &BrainTask) -> Result<(), ApiFailure> {
    let mut project = state.brain.board.project(task);
    if project.tasks.remove(&task.id).is_none() {
        return Ok(());
    }
    publish(state, &task.folder, project).await
}

pub(crate) async fn get(
    State(state): State<Shared>,
    Query(query): Query<planning::TaskQuery>,
) -> Reply<Board> {
    let task = planning::task(&state, &query.id).await?;
    Ok(Json(state.brain.board.project(&task).view(&task.id)))
}

pub(crate) async fn progress(State(state): State<Shared>) -> Json<Vec<BrainProgress>> {
    let tasks = lock(&state.brain.current);
    let projects = lock(&state.brain.board.projects);
    let all = tasks.iter().filter_map(|task| {
        let cards = projects.get(&task.folder)?.tasks.get(&task.id)?;
        let count = |is: fn(&BoardCard) -> bool| cards.iter().filter(|c| is(c)).count() as u32;
        (!cards.is_empty()).then(|| BrainProgress {
            id: task.id.clone(),
            total: count(|_| true),
            done: count(|c| c.state == Done),
            working: count(reserved),
            for_you: count(|c| matches!(c.state, Review | Failed | Interrupted)),
        })
    });
    Json(all.collect())
}

pub(crate) async fn change(
    State(state): State<Shared>,
    body: Result<Json<BoardRequest>, JsonRejection>,
) -> Reply<Board> {
    let Json(request) =
        body.map_err(|e| ApiFailure(e.status(), "Cannot read the board change".into()))?;
    state
        .tasks
        .spawn(apply(state.clone(), request))
        .await
        .map_err(|_| routes::internal())?
}

fn find<'a>(cards: &'a mut [BoardCard], id: &str) -> Result<&'a mut BoardCard, ApiFailure> {
    cards
        .iter_mut()
        .find(|c| c.id == id)
        .ok_or_else(|| bad_request("This step is gone"))
}

fn owner<'a>(task: &'a BrainTask, card: &BoardCard) -> Result<&'a BrainMember, ApiFailure> {
    task.members
        .iter()
        .find(|m| m.session_id == card.draft.session_id)
        .ok_or_else(|| bad_request("Choose a cluster for each step"))
}

fn fresh(draft: CardDraft, source: Option<String>) -> BoardCard {
    BoardCard {
        id: Uuid::new_v4().to_string(),
        draft,
        source,
        state: Draft,
        attempts: 0,
        commit: None,
        started_ms: None,
        ended_ms: None,
        error: String::new(),
        result: String::new(),
        check_result: String::new(),
    }
}

fn validate_graph(cards: &[BoardCard]) -> Result<(), ApiFailure> {
    if cards.len() > 200 {
        return Err(bad_request("Use at most 200 steps per task"));
    }
    let mut visited = HashSet::new();
    loop {
        let before = visited.len();
        for c in cards {
            if c.draft.depends_on.iter().all(|d| visited.contains(d)) {
                visited.insert(&c.id);
            }
        }
        if visited.len() == cards.len() {
            return Ok(());
        }
        if visited.len() == before {
            return Err(bad_request("Steps cannot wait for each other in a circle"));
        }
    }
}

/// Puts the steps of a plan in place of those that have not run. The caller holds the writer.
pub(super) async fn lay_out(
    state: &Shared,
    task: &BrainTask,
    source: &str,
    text: &str,
) -> Result<String, String> {
    let steps = proposal::parse(task, source, text)?;
    let mut project = state.brain.board.project(task);
    let cards = project.tasks.entry(task.id.clone()).or_default();
    if cards.iter().any(reserved) {
        return Err("Steps are running. Stop them, then lay out the plan again.".into());
    }
    let shown = proposal::list(task, &steps);
    cards.retain(|c| matches!(c.state, Done | Review));
    let kept: HashSet<_> = cards.iter().map(|c| c.id.clone()).collect();
    for card in cards.iter_mut() {
        card.draft.depends_on.retain(|id| kept.contains(id));
    }
    cards.extend(steps);
    validate_graph(cards).map_err(|e| e.1)?;
    publish(state, &task.folder, project)
        .await
        .map_err(|e| e.1)?;
    Ok(shown)
}

async fn apply(state: Shared, request: BoardRequest) -> Reply<Board> {
    let _guard = state.brain.writer.lock().await;
    let task = planning::task(&state, &request.id).await?;
    let store = &state.brain.board;
    let mut project = store.project(&task);
    if task.done {
        return Err(bad_request("Reopen this task to change its board"));
    }
    if project.revision != request.revision {
        return Err(bad_request(
            "The steps changed meanwhile. Look at them and try again.",
        ));
    }
    let cards = project.tasks.entry(task.id.clone()).or_default();
    match request.action {
        BoardAction::Settings {
            commands,
            unprotected,
            max_parallel,
        } => {
            if project.active() {
                return Err(bad_request(
                    "Stop the steps that run in this project before changing the checks",
                ));
            }
            if !(1..=8).contains(&max_parallel)
                || commands.len() > 16
                || commands.iter().any(|cmd| {
                    cmd.trim().is_empty()
                        || cmd.len() > 4096
                        || cmd.contains(['\0', '\n', '\r'])
                        || planning::sensitive(cmd)
                })
            {
                return Err(bad_request(
                    "Choose 1–8 steps at once and up to 16 single-line commands without credentials",
                ));
            }
            project.commands = commands;
            project.unprotected = unprotected;
            project.max_parallel = max_parallel;
        }
        BoardAction::Save { card, mut draft } => {
            draft.title = label(&draft.title)?;
            if draft.details.chars().count() > 8000 || draft.depends_on.len() > 200 {
                return Err(bad_request(
                    "Use up to 8000 characters of card details and at most 200 dependencies",
                ));
            }
            draft.depends_on.sort();
            draft.depends_on.dedup();
            let mut new = fresh(draft, None);
            if !new.draft.session_id.is_empty() {
                owner(&task, &new)?;
            }
            if let Some(id) = card {
                let current = find(cards, &id)?;
                if !matches!(current.state, Draft | Failed | Interrupted) {
                    return Err(bad_request("Stop this step before changing it"));
                }
                new.id = id;
                new.source.clone_from(&current.source);
                *current = new;
            } else {
                cards.push(new);
            }
            validate_graph(cards)?;
        }
        BoardAction::Delete { card } => {
            if !matches!(find(cards, &card)?.state, Draft | Failed | Interrupted) {
                return Err(bad_request("Stop this step before deleting it"));
            }
            cards.retain(|c| c.id != card);
            validate_graph(cards)?;
        }
        BoardAction::Distribute { assignments } => {
            if cards.iter().any(reserved)
                || assignments.is_empty()
                || assignments.len() > cards.len()
            {
                return Err(bad_request("Stop the run before distributing steps"));
            }
            let mut seen = HashSet::new();
            for (id, session) in assignments {
                let card = find(cards, &id)?;
                if !seen.insert(id)
                    || !matches!(card.state, Draft | Interrupted)
                    || card.attempts != 0
                {
                    return Err(bad_request("Choose each unstarted step once"));
                }
                let agent = owner(&task, card)?.agent;
                card.draft.session_id = session;
                let target = owner(&task, card)?;
                if target.folder.is_none() || target.agent != agent {
                    return Err(bad_request("Use a separate checkout with the same agent"));
                }
            }
        }
        BoardAction::Start { cards: ids } => {
            if ids.is_empty() || ids.len() > cards.len() {
                return Err(bad_request("Choose the steps to run"));
            }
            for id in ids {
                let c = find(cards, &id)?;
                if !matches!(c.state, Draft | Failed | Interrupted) {
                    return Err(bad_request("This step runs already, or has run"));
                }
                owner(&task, c)?;
                let mut again = fresh(c.draft.clone(), c.source.take());
                again.id = id;
                again.state = Queued;
                *c = again;
            }
        }
        BoardAction::Stop { card } => {
            let c = find(cards, &card)?;
            if c.state == Queued {
                c.state = Interrupted;
                c.error = "Stopped before it started.".into();
            } else if matches!(c.state, Running | Checking) {
                if let Some(stop) = lock(&store.stops).get(&card) {
                    stop.cancel();
                    return Ok(Json(project.view(&task.id)));
                }
                c.state = Interrupted;
                c.error = "Stopped".into();
            } else {
                return Err(bad_request("This step is not running"));
            }
        }
        BoardAction::StopAll => {
            for c in cards.iter_mut() {
                if c.state == Queued {
                    c.state = Interrupted;
                    c.error = "Stopped before it started.".into();
                } else if matches!(c.state, Running | Checking)
                    && let Some(stop) = lock(&store.stops).get(&c.id)
                {
                    stop.cancel();
                }
            }
        }
        BoardAction::Clear => {
            if cards.iter().any(reserved) {
                return Err(bad_request("Stop the steps that run first"));
            }
            cards.clear();
        }
        BoardAction::Accept { card } => {
            let c = find(cards, &card)?;
            if c.state != Review {
                return Err(bad_request("This step is not waiting for you"));
            }
            engine::accept(&state, &task, c).await?;
            c.state = Done;
        }
        BoardAction::Revise { card, feedback } => {
            let c = find(cards, &card)?;
            if !matches!(c.state, Review | Failed | Interrupted) {
                return Err(bad_request("This step has no result to change"));
            }
            let mut draft = c.draft.clone();
            if !feedback.trim().is_empty() {
                draft
                    .details
                    .push_str(&format!("\nRevision requested: {}", feedback.trim()));
            }
            if draft.details.chars().count() > 8000 {
                return Err(bad_request("Shorten the revision request"));
            }
            let mut revised = fresh(draft, c.source.clone());
            revised.id = card;
            *c = revised;
        }
        BoardAction::Refresh => {
            wake(&state);
            return Ok(Json(project.view(&task.id)));
        }
    }
    let _role = state.work().await?;
    publish(&state, &task.folder, project).await?;
    wake(&state);
    Ok(Json(store.project(&task).view(&task.id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_at_work_name_the_chats_they_run_in() {
        let ids: Vec<_> = (0..4).map(|_| Uuid::new_v4()).collect();
        let card = |state: &str, id: &Uuid| -> BoardCard {
            let card = serde_json::json!({
                "id": "a", "title": "a", "state": state, "session_id": id, "attempts": 1,
            });
            serde_json::from_value(card).unwrap()
        };
        let cards = [
            card("queued", &ids[0]),
            card("running", &ids[1]),
            card("checking", &ids[2]),
            card("done", &ids[3]),
        ];
        let (steps, chats) = at_work(cards.iter());
        assert_eq!(steps, 3);
        assert_eq!(chats, HashSet::from([ids[1], ids[2]]));
    }

    fn step(id: &str, state: protocol::CardState, error: &str) -> BoardCard {
        let mut card = fresh(CardDraft::default(), None);
        (card.id, card.state, card.error) = (id.into(), state, error.into());
        card
    }

    fn project(cards: Vec<BoardCard>) -> Project {
        Project {
            tasks: [("task".to_owned(), cards)].into(),
            ..Default::default()
        }
    }

    #[test]
    fn only_what_the_user_did_not_do_is_news() {
        let before = project(vec![
            step("ran", Checking, ""),
            step("paused", Checking, ""),
            step("checked", Checking, ""),
            step("accepted", Review, ""),
            step("stopped", Running, ""),
            step("taken off", Queued, ""),
            step("blocked", Queued, ""),
            step("old", Failed, ""),
            step("again", Interrupted, ""),
        ]);
        let after = project(vec![
            step("ran", Done, ""),
            step("paused", Review, ""),
            step("checked", Failed, ""),
            step("accepted", Done, ""),
            step("stopped", Interrupted, "Stopped."),
            step("taken off", Interrupted, "Stopped before it started."),
            step(
                "blocked",
                Interrupted,
                "Trust this folder before running steps",
            ),
            step("old", Failed, ""),
            step("again", Queued, ""),
            step("new", Draft, ""),
        ]);
        let news = |is_cut_off| {
            let news = ended(Some(&before), &after, is_cut_off);
            let mut news: Vec<_> = news.into_iter().map(|(card, end)| (card.id, end)).collect();
            news.sort();
            news
        };
        let wanted = [
            ("blocked", StepEnd::Interrupted),
            ("checked", StepEnd::Failed),
            ("paused", StepEnd::Review),
            ("ran", StepEnd::Finished),
        ];
        assert_eq!(news(false), wanted.map(|(id, end)| (id.to_owned(), end)));
        // A daemon that stops was not asked to by the user.
        let cut: Vec<_> = news(true).into_iter().map(|(id, _)| id).collect();
        assert_eq!(
            cut,
            [
                "blocked",
                "checked",
                "paused",
                "ran",
                "stopped",
                "taken off"
            ]
        );
        // Without an earlier state, how far a step is counts as it is.
        assert_eq!(ended(None, &after, false).len(), 6);
    }
}
