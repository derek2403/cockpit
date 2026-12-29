//! The commands that the user has saved for a project, run in terminals of their own. They are
//! kept here and never taken from the project's files without the user, as whoever writes those
//! could then run anything.

mod fix;
mod output;
mod problems;
mod suggest;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path as UrlPath, State, rejection::JsonRejection},
    http::StatusCode,
    routing::{get, post},
};
use protocol::{
    DashboardEvent, FixPrompt, FixRequest, MAX_COMMAND_BYTES, MAX_COMMAND_NAME, MAX_COMMANDS,
    Problem, RunAction, RunCommand, RunPage, RunResult, SaveCommands, SavedCommand,
};
use serde::{Deserialize, Serialize};
use tokio::{sync::Mutex as AsyncMutex, time::sleep};
use uuid::Uuid;

use crate::{
    routes::{ApiFailure, Reply, bad_request, blocking, internal},
    state::{Shared, lock, now_ms, read_private, write_private},
    terminal::{self, Run, Started},
};
use problems::Place;

/// How often the output of what runs is read, for servers and others that never end.
const LOOK_EVERY: Duration = Duration::from_secs(2);
const MAX_EXCERPT: usize = 6_000;
/// Lines of the output that belong to one problem.
const MAX_DETAIL: usize = 12;
/// What a shell returns for Ctrl-C.
const INTERRUPTED: u32 = 130;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Project {
    revision: u64,
    last_id: u64,
    commands: Vec<RunCommand>,
    #[serde(default)]
    results: BTreeMap<u64, RunResult>,
}

/// What is known of the latest run of a command since the daemon has started.
struct Live {
    terminal: Uuid,
    /// Until it has ended.
    started: Option<Arc<Started>>,
    is_stopping: bool,
    seen: Seen,
}

#[derive(Default)]
struct Seen {
    problems: Vec<Problem>,
    /// Of each problem.
    details: Vec<String>,
    port: Option<u16>,
    excerpt: String,
}

/// Of a project, by its path, and a command.
type Key = (String, u64);

pub struct RunStore {
    path: PathBuf,
    /// By the path of the project. Held while the file is written.
    projects: Mutex<BTreeMap<String, Project>>,
    live: Mutex<HashMap<Key, Live>>,
    /// So that two devices cannot start the same command at once, or delete one that starts.
    starting: AsyncMutex<()>,
}

impl RunStore {
    pub fn load(state_dir: &Path) -> Self {
        let path = state_dir.join("run.json");
        let mut projects: BTreeMap<String, Project> = read_private(&path);
        // Whatever ran has ended with the daemon.
        for result in projects.values_mut().flat_map(|p| p.results.values_mut()) {
            if result.ended_ms.is_none() {
                result.ended_ms = Some(result.started_ms);
                result.stopped = true;
            }
        }
        Self {
            path,
            projects: Mutex::new(projects),
            live: Mutex::default(),
            starting: AsyncMutex::default(),
        }
    }

    fn change<T>(
        &self,
        root: &str,
        edit: impl FnOnce(&mut Project) -> Result<T, ApiFailure>,
    ) -> Result<T, ApiFailure> {
        let mut projects = lock(&self.projects);
        let mut next = projects.clone();
        let result = edit(next.entry(root.to_owned()).or_default())?;
        let save = |next: &_| write_private(&self.path, &serde_json::to_vec(next)?);
        save(&next).map_err(|e: io::Error| {
            tracing::error!("cannot save run.json: {e}");
            ApiFailure(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The commands cannot be saved".into(),
            )
        })?;
        *projects = next;
        Ok(result)
    }

    fn project(&self, root: &str) -> Project {
        lock(&self.projects).get(root).cloned().unwrap_or_default()
    }

    fn command(&self, root: &str, id: u64) -> Result<RunCommand, ApiFailure> {
        let commands = self.project(root).commands;
        let command = commands.into_iter().find(|command| command.id == id);
        command.ok_or_else(|| ApiFailure(StatusCode::NOT_FOUND, "There is no such command".into()))
    }

    fn running(&self, key: &Key) -> Option<Arc<Started>> {
        lock(&self.live).get(key)?.started.clone()
    }

    /// True if the page shows something else now. A server that prints a line for each request
    /// is no reason to fetch it again and again.
    fn saw(&self, key: &Key, terminal: Uuid, seen: Seen) -> bool {
        let mut live = lock(&self.live);
        let Some(run) = live.get_mut(key).filter(|run| run.terminal == terminal) else {
            return false;
        };
        let is_news = (&run.seen.problems, run.seen.port) != (&seen.problems, seen.port);
        run.seen = seen;
        is_news
    }
}

pub fn router() -> Router<Shared> {
    Router::new()
        .route("/api/folders/{name}/run", get(show).put(save).post(act))
        .route("/api/folders/{name}/run/fix", post(prompt))
}

fn body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiFailure> {
    // The reason in the rejection can quote a command.
    body.map(|Json(body)| body)
        .map_err(|e| ApiFailure(e.status(), "This request is not understood".into()))
}

/// An open and trusted project: its path, also as text.
async fn project(state: &Shared, name: &str) -> Result<(PathBuf, String), ApiFailure> {
    let (state, name) = (Shared::clone(state), name.to_owned());
    blocking(move || {
        let not_open = || ApiFailure(StatusCode::NOT_FOUND, "this folder is not open".into());
        let root = state.opened.resolve(&name).ok_or_else(not_open)?;
        if !state.trust.is_trusted(&root) {
            return Err(ApiFailure(
                StatusCode::FORBIDDEN,
                "Confirm first that you trust this folder: its commands can do anything".into(),
            ));
        }
        let text = root.to_str().ok_or_else(internal)?.to_owned();
        Ok((root, text))
    })
    .await?
}

async fn page(state: &Shared, root: PathBuf, key: String) -> Reply<RunPage> {
    let state = Shared::clone(state);
    blocking(move || Json(read_page(&state, &root, &key))).await
}

fn read_page(state: &Shared, root: &Path, key: &str) -> RunPage {
    let Project {
        revision,
        commands,
        mut results,
        ..
    } = state.runs.project(key);
    let mut suggestions = suggest::find(root);
    suggestions.retain(|s| {
        let is_it = |c: &RunCommand| (&c.command, &c.folder) == (&s.command, &s.folder);
        !commands.iter().any(is_it)
    });
    let live = lock(&state.runs.live);
    let mut problems = Vec::new();
    let commands = commands
        .into_iter()
        .map(|command| {
            let mut last = results.remove(&command.id);
            let run = live.get(&(key.to_owned(), command.id));
            if let (Some(last), Some(run)) = (&mut last, run) {
                last.terminal = Some(run.terminal)
                    .filter(|id| state.terminals.is_kept(*id))
                    .map(|id| id.to_string());
                last.port = run.seen.port.filter(|_| run.started.is_some());
                problems.extend_from_slice(&run.seen.problems);
            }
            SavedCommand { command, last }
        })
        .collect();
    problems.sort_by_key(|problem| problem.severity);
    RunPage {
        revision,
        commands,
        suggestions,
        problems,
    }
}

async fn show(State(state): State<Shared>, UrlPath(name): UrlPath<String>) -> Reply<RunPage> {
    let (root, key) = project(&state, &name).await?;
    page(&state, root, key).await
}

fn changed(state: &Shared, folder: &str) {
    state.notify(DashboardEvent::CommandsChanged {
        folder: folder.to_owned(),
    });
}

async fn save(
    State(state): State<Shared>,
    UrlPath(name): UrlPath<String>,
    wanted: Result<Json<SaveCommands>, JsonRejection>,
) -> Reply<RunPage> {
    let wanted = body(wanted)?;
    let (root, key) = project(&state, &name).await?;
    let (shared, place, text) = (Shared::clone(&state), root.clone(), key.clone());
    let alone = state.runs.starting.lock().await;
    let gone = blocking(move || {
        let _role = shared.work_blocking()?;
        shared.runs.change(&text, |project| {
            if wanted.revision != project.revision {
                return Err(ApiFailure(
                    StatusCode::CONFLICT,
                    "The commands were changed on another device meanwhile".into(),
                ));
            }
            let commands =
                checked(&place, wanted.commands, project).map_err(|e| bad_request(&e))?;
            let is_there = |id: &u64| commands.iter().any(|command| command.id == *id);
            let mut gone: Vec<_> = project.commands.iter().map(|command| command.id).collect();
            gone.retain(|id| !is_there(id));
            project.results.retain(|id, _| is_there(id));
            project.commands = commands;
            // From the clock, so that a lost file does not bring old numbers back.
            project.revision = now_ms().max(project.revision + 1);
            Ok(gone)
        })
    })
    .await??;
    for id in gone {
        let run = lock(&state.runs.live).remove(&(key.clone(), id));
        if let Some(run) = run {
            // Also ends what may still run in it.
            state.terminals.end(run.terminal);
        }
    }
    drop(alone);
    changed(&state, &name);
    page(&state, root, key).await
}

/// Validates a new list and gives the new commands their ids.
fn checked(
    root: &Path,
    mut wanted: Vec<RunCommand>,
    project: &mut Project,
) -> Result<Vec<RunCommand>, String> {
    if wanted.len() > MAX_COMMANDS {
        return Err(format!(
            "At most {MAX_COMMANDS} commands can be saved for a project"
        ));
    }
    let mut seen = Vec::new();
    for command in &mut wanted {
        command.command = command.command.trim().to_owned();
        command.name = command.name.trim().to_owned();
        if command.command.is_empty() {
            return Err("A command is missing".into());
        }
        if command.command.len() > MAX_COMMAND_BYTES {
            return Err(format!(
                "A command can have at most {MAX_COMMAND_BYTES} bytes"
            ));
        }
        // What runs must be what is on the screen.
        if [&command.command, &command.name]
            .iter()
            .any(|text| text.chars().any(output::is_unseen))
        {
            return Err(
                "A command must be a single line without characters that do not show".into(),
            );
        }
        if command.name.is_empty() {
            command.name = command.command.chars().take(MAX_COMMAND_NAME).collect();
        }
        if command.name.chars().count() > MAX_COMMAND_NAME {
            return Err(format!(
                "A name can have at most {MAX_COMMAND_NAME} characters"
            ));
        }
        let known = project.commands.iter().find(|known| known.id == command.id);
        // A folder that is gone must not keep the user from changing other commands.
        if known.is_none_or(|known| known.folder != command.folder) {
            command.folder = command.folder.trim().trim_end_matches('/').to_owned();
            working_folder(root, &command.folder)?;
        }
        if command.id == 0 {
            project.last_id += 1;
            command.id = project.last_id;
        } else if known.is_none() || seen.contains(&command.id) {
            return Err("The list holds a command that is unknown or there twice".into());
        }
        seen.push(command.id);
    }
    Ok(wanted)
}

/// Where a command runs, which is always in the project.
fn working_folder(root: &Path, folder: &str) -> Result<PathBuf, String> {
    let place = root.join(folder).canonicalize();
    let place = place.ok().filter(|p| p.starts_with(root) && p.is_dir());
    place.ok_or_else(|| "There is no such folder in this project".into())
}

async fn act(
    State(state): State<Shared>,
    UrlPath(name): UrlPath<String>,
    wanted: Result<Json<RunAction>, JsonRejection>,
) -> Reply<RunPage> {
    let wanted = body(wanted)?;
    let (root, key) = project(&state, &name).await?;
    match wanted {
        RunAction::Start { id } => start(&state, &name, &root, (key.clone(), id)).await?,
        RunAction::Stop { id } => stop(&state, (key.clone(), id)).await,
    }
    page(&state, root, key).await
}

async fn start(state: &Shared, name: &str, root: &Path, key: Key) -> Result<(), ApiFailure> {
    let _alone = state.runs.starting.lock().await;
    state.work().await?;
    let command = state.runs.command(&key.0, key.1)?;
    if state.runs.running(&key).is_some() {
        return Err(bad_request("It is running already"));
    }
    let (within, folder) = (root.to_owned(), command.folder.clone());
    let cwd = blocking(move || working_folder(&within, &folder))
        .await?
        .map_err(|e| bad_request(&e))?;
    let run = Run {
        name: command.name,
        script: command.command,
    };
    let started = terminal::run(state, cwd.clone(), name.to_owned(), run)
        .await
        .map_err(|e| bad_request(&e))?;
    let started = Arc::new(started);
    let new = Live {
        terminal: started.id(),
        started: Some(Arc::clone(&started)),
        is_stopping: false,
        seen: Seen::default(),
    };
    if let Some(old) = lock(&state.runs.live).insert(key.clone(), new) {
        state.terminals.end(old.terminal);
    }
    let result = RunResult {
        started_ms: now_ms(),
        ..Default::default()
    };
    // It is told by the time it began, should it be gone from the list by now.
    record(state, &key, result.clone()).await;
    changed(state, name);
    let watched = Watched {
        folder: name.to_owned(),
        root: root.to_owned(),
        cwd,
        key,
        started,
    };
    state
        .tasks
        .spawn(watched.follow(Shared::clone(state), result));
    Ok(())
}

async fn record(state: &Shared, key: &Key, result: RunResult) {
    let (shared, (root, id)) = (Shared::clone(state), key.clone());
    let save = move || {
        shared.runs.change(&root, |project| {
            if project.commands.iter().any(|command| command.id == id) {
                project.results.insert(id, result);
            }
            Ok(())
        })
    };
    // A failed save must not stop the command, but it prevents a successful handover.
    if !matches!(blocking(save).await, Ok(Ok(()))) {
        state.save_failed();
    }
}

async fn stop(state: &Shared, key: Key) {
    let started = {
        let mut live = lock(&state.runs.live);
        live.get_mut(&key).and_then(|run| {
            run.is_stopping = run.started.is_some();
            run.started.clone()
        })
    };
    if let Some(started) = started {
        // Goes on when the client goes away.
        let _ = state.tasks.spawn(async move { started.stop().await }).await;
    }
}

struct Watched {
    /// The name of the project.
    folder: String,
    root: PathBuf,
    cwd: PathBuf,
    key: Key,
    started: Arc<Started>,
}

impl Watched {
    async fn follow(self, state: Shared, mut result: RunResult) {
        let mut length = 0;
        let exit = loop {
            tokio::select! {
                exit = self.started.ended() => break exit,
                () = sleep(LOOK_EVERY) => {}
            }
            if std::mem::replace(&mut length, self.started.length()) != length
                && self.look(&state, false).await
            {
                changed(&state, &self.folder);
            }
        };
        let id = self.started.id();
        let is_stopping = {
            let live = lock(&state.runs.live);
            live.get(&self.key)
                .is_some_and(|run| run.terminal == id && run.is_stopping)
        };
        result.exit = exit.flatten();
        result.stopped = is_stopping || exit.is_none() || result.exit == Some(INTERRUPTED);
        result.ended_ms = Some(now_ms());
        self.look(&state, !result.stopped && result.exit != Some(0))
            .await;
        // Nothing can take its place before this.
        record(&state, &self.key, result).await;
        if let Some(run) = lock(&state.runs.live)
            .get_mut(&self.key)
            .filter(|run| run.terminal == id)
        {
            run.started = None;
        }
        changed(&state, &self.folder);
    }

    /// Reads what has been printed. True if it is news.
    async fn look(&self, state: &Shared, has_failed: bool) -> bool {
        let started = Arc::clone(&self.started);
        let (root, cwd, id) = (self.root.clone(), self.cwd.clone(), self.key.1);
        let read = move || read(&started.printed(), &root, &cwd, id, has_failed);
        match blocking(read).await {
            Ok(seen) => state.runs.saw(&self.key, self.started.id(), seen),
            Err(_) => false,
        }
    }
}

/// Blocking, as it asks for each file.
fn read(printed: &[u8], root: &Path, cwd: &Path, command: u64, has_failed: bool) -> Seen {
    let lines = output::lines(printed);
    let found = problems::parse(&lines, has_failed);
    let redacted = output::redacted(&lines);
    let begins: BTreeSet<_> = found.iter().map(|found| found.at).collect();
    let mut first_error = None::<usize>;
    let mut seen = Seen {
        port: output::local_port(&lines),
        ..Default::default()
    };
    let mut files = Files {
        root,
        cwd,
        known: HashMap::new(),
    };
    for found in found {
        let place = found
            .places
            .iter()
            .find_map(|place| Some((place, files.find(&place.path)?)));
        if found.is_guess && place.is_none() {
            continue;
        }
        let Some((place, file)) = place
            .map(|(place, file)| (place, Some(file)))
            .or_else(|| Some((found.places.first()?, None)))
        else {
            continue;
        };
        seen.problems.push(problem(
            root,
            command,
            seen.problems.len() as u32,
            &found,
            place,
            file,
        ));
        if found.severity == protocol::Severity::Error {
            first_error = Some(first_error.map_or(found.at, |first| first.min(found.at)));
        }
        let next = begins.range(found.at + 1..).next();
        let end = *next.unwrap_or(&redacted.len());
        let detail = redacted[found.at..end].iter().take(MAX_DETAIL);
        let detail: Vec<_> = detail
            .take_while(|line| !line.is_empty())
            .map(String::as_str)
            .collect();
        seen.details.push(detail.join("\n"));
    }
    seen.excerpt = output::excerpt(&redacted, first_error, MAX_EXCERPT);
    seen
}

fn problem(
    root: &Path,
    command: u64,
    id: u32,
    found: &problems::Found,
    place: &Place,
    file: Option<PathBuf>,
) -> Problem {
    let within = file
        .as_ref()
        .and_then(|file| file.strip_prefix(root).ok()?.to_str());
    Problem {
        id,
        command,
        severity: found.severity,
        path: within.unwrap_or(&place.path).to_owned(),
        file: file
            .as_ref()
            .and_then(|file| file.to_str())
            .map(str::to_owned),
        line: place.line,
        column: place.column,
        message: found.message.clone(),
        code: found.code.clone(),
    }
}

/// Finds the files that an output names, as long as they are in the project.
struct Files<'a> {
    root: &'a Path,
    cwd: &'a Path,
    known: HashMap<String, Option<PathBuf>>,
}

impl Files<'_> {
    fn find(&mut self, name: &str) -> Option<PathBuf> {
        if let Some(known) = self.known.get(name) {
            return known.clone();
        }
        // Tools name files from where they run, or from the top of a workspace around that.
        let around = self.cwd.ancestors();
        let mut bases = around.take_while(|base| base.starts_with(self.root));
        let found = bases.find_map(|base| {
            let file = base.join(name).canonicalize().ok()?;
            (file.starts_with(self.root) && file.is_file()).then_some(file)
        });
        self.known.insert(name.to_owned(), found.clone());
        found
    }
}

async fn prompt(
    State(state): State<Shared>,
    UrlPath(name): UrlPath<String>,
    wanted: Result<Json<FixRequest>, JsonRejection>,
) -> Reply<FixPrompt> {
    let wanted = body(wanted)?;
    let (root, key) = project(&state, &name).await?;
    let text = match wanted {
        FixRequest::Command { id } => {
            state.work().await?;
            let command = state.runs.command(&key, id)?;
            let last = state.runs.project(&key).results.remove(&id);
            let live = lock(&state.runs.live);
            let run = live.get(&(key, id));
            let excerpt = run.map(|run| run.seen.excerpt.as_str());
            fix::of_command(&command, last.as_ref(), excerpt.unwrap_or_default())
        }
        FixRequest::Problem { command, id } => {
            let of = state.runs.command(&key, command)?;
            let live = lock(&state.runs.live);
            let seen = live.get(&(key, command)).map(|run| &run.seen);
            let found = seen.and_then(|seen| {
                let problem = seen.problems.get(id as usize)?;
                Some((problem, seen.details.get(id as usize)?))
            });
            let (problem, detail) = found.ok_or_else(gone)?;
            fix::of_problem(&of, problem, detail)
        }
        FixRequest::Problems => {
            let Json(page) = page(&state, root, key).await?;
            let has_problem = |c: &&RunCommand| page.problems.iter().any(|p| p.command == c.id);
            let commands = page.commands.iter().map(|saved| &saved.command);
            let commands: Vec<_> = commands.filter(has_problem).collect();
            if commands.is_empty() {
                return Err(gone());
            }
            fix::of_all(&commands, &page.problems)
        }
    };
    Ok(Json(FixPrompt { text }))
}

fn gone() -> ApiFailure {
    ApiFailure(
        StatusCode::CONFLICT,
        "The problems have changed since they were shown".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_files_of_the_project_are_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for folder in ["app/core/src", "other"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        for file in ["app/core/src/a.c", "app/b.c", "other/c.c"] {
            fs::write(root.join(file), "").unwrap();
        }
        std::os::unix::fs::symlink(root.join("other"), root.join("app/link")).unwrap();
        let app = root.join("app");
        let printed = format!(
            "src/a.c:1:2: error: x\nb.c:3: warning: y\n../../other/c.c:1:1: error: z\n\
             ../link/c.c:1:1: error: l\n{}:7:1: error: whole\nnope.c:1: said so\n",
            app.join("b.c").display()
        );
        let seen = read(printed.as_bytes(), &app, &app.join("core"), 4, true);
        let found: Vec<_> = seen
            .problems
            .iter()
            .map(|p| (p.path.as_str(), p.file.is_some(), p.id, p.command))
            .collect();
        assert_eq!(
            found,
            [
                ("core/src/a.c", true, 0, 4),
                ("b.c", true, 1, 4),
                ("../../other/c.c", false, 2, 4),
                ("../link/c.c", false, 3, 4),
                ("b.c", true, 4, 4),
            ]
        );
        assert_eq!(seen.details.len(), 5);
    }

    #[test]
    fn only_what_is_shown_is_news() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::load(dir.path());
        let (key, terminal) = (("app".to_owned(), 1), Uuid::new_v4());
        let live = Live {
            terminal,
            started: None,
            is_stopping: false,
            seen: Seen::default(),
        };
        lock(&store.live).insert(key.clone(), live);
        let seen = |excerpt: &str, port| Seen {
            excerpt: excerpt.to_owned(),
            port,
            ..Default::default()
        };
        assert!(!store.saw(&key, terminal, seen("a request", None)));
        assert!(store.saw(&key, terminal, seen("another", Some(1))));
        assert_eq!(lock(&store.live)[&key].seen.excerpt, "another");
    }

    #[test]
    fn a_problem_has_its_own_lines_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("back/core/src")).unwrap();
        fs::write(root.join("back/core/src/a.rs"), "").unwrap();
        let log = "app.server:7: a request\n".to_owned() + &"other\n".repeat(2_000);
        let printed = log
            + "core/src/a.rs:1:2: error: x\n  1 | x\ncore/src/a.rs:3:4: error: y\n"
            + &"after\n".repeat(2_000);
        // The top of the workspace is between the project and where it runs.
        let seen = read(printed.as_bytes(), &root, &root.join("back/core"), 1, true);
        assert_eq!(seen.problems.len(), 2);
        assert!(seen.problems.iter().all(|p| p.path == "back/core/src/a.rs"));
        assert_eq!(seen.details[0], "core/src/a.rs:1:2: error: x\n  1 | x");
        assert!(seen.excerpt.contains("error: x"), "{}", seen.excerpt);
    }

    #[test]
    fn commands_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("web")).unwrap();
        std::os::unix::fs::symlink("/usr", root.join("out")).unwrap();
        let mut project = Project::default();
        let new = |name: &str, command: &str, folder: &str| RunCommand {
            id: 0,
            name: name.into(),
            command: command.into(),
            folder: folder.into(),
        };
        let mut check = |command| checked(&root, vec![command], &mut project);
        let saved = check(new(" ", " npm test ", "web/")).unwrap();
        assert_eq!(
            saved,
            [RunCommand {
                id: 1,
                ..new("npm test", "npm test", "web")
            }]
        );
        for (name, command, folder) in [
            ("a", " ", ""),
            ("a", "ls\nrm", ""),
            ("a", "ls \u{202e}", ""),
            ("a", "ls", ".."),
            ("a", "ls", "/usr"),
            ("a", "ls", "out"),
            ("a", "ls", "nope"),
        ] {
            assert!(
                check(new(name, command, folder)).is_err(),
                "{command:?} {folder}"
            );
        }
        assert!(
            check(RunCommand {
                id: 7,
                ..new("a", "ls", "")
            })
            .is_err()
        );
    }
}
