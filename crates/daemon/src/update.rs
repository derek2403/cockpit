//! Installs a newer version of cockpit from the checkout it was installed from.
//!
//! Building takes minutes, so it is done first, while chats go on. Then it waits until
//! nothing runs, because installing ends this daemon and with it everything it started.
//! `deploy/install.sh` does both, and leaves in `source` where it was run.
//!
//! An update that changes nothing the daemon is built from skips the wait and the restart
//! (`kind.rs`, `screen.rs`).

mod kind;
mod screen;

use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::Duration,
};

use axum::{Json, extract::State};
use protocol::{DashboardEvent, InstalledVersion, SetUpdate, UpdateKind, UpdateStatus, UpdateStep};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::{
    changes::git::Git,
    routes::{Reply, bad_request, blocking},
    runner,
    state::{AppState, Shared, lock},
};

const SHOWN: usize = 50;
/// So long nothing must have run. The next prompt often follows the last one at once.
const QUIET_LOOKS: u32 = 3;
const LOOK_EVERY: Duration = Duration::from_secs(3);
/// By then this daemon is gone, or it did not work.
const INSTALL_LIMIT: Duration = Duration::from_secs(90);

#[derive(Default)]
pub struct Updates(Mutex<Current>);

#[derive(Default)]
struct Current {
    step: UpdateStep,
    problem: Option<String>,
    cancel: CancellationToken,
}

struct Source {
    repo: PathBuf,
    commit: String,
    prefix: PathBuf,
}

impl Source {
    fn read(state_dir: &Path) -> Option<Self> {
        Self::parse(&fs::read_to_string(state_dir.join("source")).ok()?)
    }

    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let (repo, commit, prefix) = (lines.next()?, lines.next()?, lines.next()?);
        let source = Self {
            repo: repo.into(),
            commit: commit.into(),
            prefix: prefix.into(),
        };
        let is_commit = (40..=64).contains(&commit.len())
            && commit.bytes().all(|byte| byte.is_ascii_hexdigit());
        (is_commit && source.repo.is_absolute() && source.prefix.is_absolute()).then_some(source)
    }

    fn log(&self) -> io::Result<File> {
        let dir = self.prefix.join("logs");
        fs::create_dir_all(&dir)?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("update.log"))
    }
}

/// The commit that is installed, if cockpit was installed from a Git checkout.
pub(crate) fn installed(state_dir: &Path) -> Option<String> {
    Source::read(state_dir).map(|source| source.commit)
}

/// What the user would lose if the daemon ended now.
fn running(state: &Shared) -> Vec<String> {
    let mut found: Vec<_> = state
        .runner
        .at_work()
        .into_iter()
        .map(|(folder, title)| match title {
            Some(title) => format!("{title} ({folder})"),
            None => format!("A chat in {folder}"),
        })
        .collect();
    if !state.side_questions.process_groups().is_empty() {
        found.push("A side question".into());
    }
    found.extend(state.voice.at_work());
    for terminal in state.terminals.list() {
        // A shell that waits for a command has nothing to lose.
        if let Some(program) = terminal.program {
            let folder = terminal.folder.map_or(String::new(), |f| format!(" ({f})"));
            found.push(format!("{program} in a terminal{folder}"));
        }
    }
    found
}

async fn look(state: &Shared) -> Vec<String> {
    let shared = state.clone();
    // Whoever cannot tell must not end anything.
    blocking(move || running(&shared))
        .await
        .unwrap_or_else(|_| vec!["Something that cannot be told".into()])
}

async fn head(git: &Git, name: &str) -> Option<String> {
    git.line(&["rev-parse", "--verify", "-q", &format!("{name}^{{commit}}")])
        .await
        .ok()?
}

/// Moves the checkout to `main`, unless that would touch somebody's work, and says where
/// that is.
async fn move_to_main(state: &Shared, git: &Git) -> Result<String, String> {
    let main = head(git, "refs/heads/main")
        .await
        .ok_or("The checkout that cockpit comes from has no main branch.")?;
    if !is_clean(git).await {
        return Err(
            "The checkout that cockpit comes from has changes that are not committed.".into(),
        );
    }
    if head(git, "HEAD").await.as_ref() == Some(&main) {
        return Ok(main);
    }
    let failed = |_| "Git could not read the checkout that cockpit comes from.".to_owned();
    if let Some(branch) = git
        .line(&["symbolic-ref", "-q", "--short", "HEAD"])
        .await
        .map_err(failed)?
    {
        return Err(format!(
            "The checkout that cockpit comes from is on {branch}, not on main."
        ));
    }
    let own = git
        .line(&["rev-list", "-n1", "refs/heads/main..HEAD"])
        .await
        .map_err(failed)?;
    if own.is_some() {
        return Err(
            "The checkout that cockpit comes from has commits that are not in main.".into(),
        );
    }
    let mut command = git.plain();
    command
        .args(["checkout", "--quiet", "--detach", &main])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _role = state.work().await.map_err(|e| e.1)?;
    match command.status().await {
        Ok(status) if status.success() => Ok(main),
        _ => Err("Git could not move the checkout that cockpit comes from to main.".into()),
    }
}

async fn is_clean(git: &Git) -> bool {
    let status = ["status", "--porcelain", "--untracked-files=no"];
    git.line(&status).await.is_ok_and(|line| line.is_none())
}

impl Updates {
    fn step(&self) -> UpdateStep {
        lock(&self.0).step
    }

    fn set(&self, state: &Shared, step: UpdateStep, problem: Option<String>) {
        {
            let mut current = lock(&self.0);
            current.step = step;
            current.problem = problem;
        }
        state.notify(DashboardEvent::UpdateChanged);
    }
}

/// Whether an update is on its way, and then the checkout that it is built in, if that is
/// known, and whether it is built already. The build lies in the target folders there.
pub(crate) fn building(state: &AppState) -> Option<(Option<PathBuf>, bool)> {
    let step = state.updates.step();
    (step != UpdateStep::Idle).then(|| {
        let source = Source::read(&state.config.state_dir);
        (
            source.map(|source| source.repo),
            step != UpdateStep::Building,
        )
    })
}

async fn describe(state: &Shared) -> UpdateStatus {
    let (step, problem) = {
        let current = lock(&state.updates.0);
        (current.step, current.problem.clone())
    };
    let mut status = UpdateStatus {
        step,
        problem,
        ..Default::default()
    };
    let Some(source) = Source::read(&state.config.state_dir) else {
        return status;
    };
    let Ok(git) = Git::find(state, &source.repo) else {
        return status;
    };
    let show = ["log", "-1", "--format=%h%x1f%ct%x1f%s", &source.commit];
    let Ok(Some(line)) = git.line(&show).await else {
        return status;
    };
    let mut parts = line.splitn(3, '\u{1f}');
    let mut part = || parts.next().unwrap_or_default().to_owned();
    status.installed = Some(InstalledVersion {
        commit: part(),
        date_ms: part().parse::<u64>().unwrap_or_default() * 1000,
        subject: part(),
    });
    let new = format!("{}..refs/heads/main", source.commit);
    if let Ok(Some(count)) = git.line(&["rev-list", "--count", &new]).await {
        status.count = count.parse().unwrap_or_default();
    }
    if status.count > 0 {
        let max = format!("-n{SHOWN}");
        let subjects = git.line(&["log", &max, "--format=%s", &new]).await;
        let subjects = subjects.ok().flatten().unwrap_or_default();
        status.changes = subjects.lines().map(str::to_owned).collect();
        status.kind = kind::between(&git, &source.commit, "refs/heads/main").await;
    }
    // Only a full update lets anything finish first. One that is built already goes on,
    // whatever `main` has become since.
    if status.kind == UpdateKind::Full || step == UpdateStep::Waiting {
        status.running = look(state).await;
    }
    status
}

/// `GET /api/update`
pub async fn status(State(state): State<Shared>) -> Json<UpdateStatus> {
    Json(describe(&state).await)
}

/// `PUT /api/update`
pub async fn set(
    State(state): State<Shared>,
    Json(SetUpdate { on }): Json<SetUpdate>,
) -> Reply<UpdateStatus> {
    if !on {
        if state.updates.step() != UpdateStep::Installing {
            lock(&state.updates.0).cancel.cancel();
            state.updates.set(&state, UpdateStep::Idle, None);
        }
        return Ok(Json(describe(&state).await));
    }
    let source = Source::read(&state.config.state_dir)
        .ok_or_else(|| bad_request("cockpit was not installed from a Git checkout."))?;
    let git = Git::find(&state, &source.repo)?;
    let cancel = CancellationToken::new();
    {
        let mut current = lock(&state.updates.0);
        // It may take away what is being built. What is cleared later sees this update.
        if state.storage.is_clearing() {
            return Err(bad_request(
                "Storage is being cleared. Try again when that is done.",
            ));
        }
        if current.step != UpdateStep::Idle {
            return Err(bad_request("An update is already on its way."));
        }
        *current = Current {
            step: UpdateStep::Building,
            problem: None,
            cancel: cancel.clone(),
        };
    }
    state.notify(DashboardEvent::UpdateChanged);
    let shared = state.clone();
    state.tasks.spawn(async move {
        let stop = shared.shutdown.clone();
        let done = tokio::select! {
            done = update(&shared, &source, &git) => done,
            _ = cancel.cancelled() => return,
            _ = stop.cancelled() => return,
        };
        let problem = done.err();
        if let Some(problem) = &problem {
            tracing::warn!("the update failed: {problem}");
        }
        // Not over one that was started after this one was cancelled. Without a problem
        // the daemon was left alone, and the pages hear that there is a new one for them.
        if !cancel.is_cancelled() {
            shared.updates.set(&shared, UpdateStep::Idle, problem);
        }
    });
    Ok(Json(describe(&state).await))
}

/// Ends the build, with the compilers it has started, when the update is cancelled.
struct Group(Option<i32>);

impl Drop for Group {
    fn drop(&mut self) {
        runner::signal(self.0, libc::SIGTERM);
    }
}

async fn update(state: &Shared, source: &Source, git: &Git) -> Result<(), String> {
    let target = move_to_main(state, git).await?;
    match kind::between(git, &source.commit, &target).await {
        UpdateKind::Full => {}
        UpdateKind::Screen => return screen::install(state, source, git, &target).await,
        UpdateKind::Docs => return screen::note(state, source, &target).await,
    }
    let log = || {
        source
            .log()
            .map_err(|e| format!("Cannot write the log: {e}"))
    };
    let see = || format!("See {}/logs/update.log.", source.prefix.display());

    let mut build = git.shell("exec /bin/bash deploy/install.sh --build-only --prefix \"$0\"");
    build
        .arg(&source.prefix)
        .stdin(Stdio::null())
        .stdout(log()?)
        .stderr(log()?);
    let mut child = {
        let _role = state.work().await.map_err(|e| e.1)?;
        build
            .spawn()
            .map_err(|e| format!("Cannot start the build: {e}"))?
    };
    let mut group = Group(child.id().map(|id| id as i32));
    let built = child.wait().await;
    group.0 = None;
    if !built.is_ok_and(|status| status.success()) {
        return Err(format!("The new version could not be built. {}", see()));
    }

    state.updates.set(state, UpdateStep::Waiting, None);
    let (mut quiet, mut told) = (0, None);
    while quiet < QUIET_LOOKS {
        let found = look(state).await;
        quiet = if found.is_empty() { quiet + 1 } else { 0 };
        if told.as_ref() != Some(&found) {
            told = Some(found);
            state.notify(DashboardEvent::UpdateChanged);
        }
        sleep(LOOK_EVERY).await;
    }
    if head(git, "HEAD").await.as_ref() != Some(&target) || !is_clean(git).await {
        return Err("The checkout that cockpit comes from was changed meanwhile.".into());
    }
    if !look(state).await.is_empty() {
        return Err("Something was started at the last moment. Try again.".into());
    }

    state.updates.set(state, UpdateStep::Installing, None);
    // launchd ends the group of the daemon with it, and the installer refuses to run below
    // the daemon. So it gets a group of its own, and begins when its parent has gone.
    let mut install = git.shell(
        "(sleep 1; trap '' HUP; exec /bin/bash deploy/install.sh --built --prefix \"$0\") &",
    );
    install
        .arg(&source.prefix)
        .stdin(Stdio::null())
        .stdout(log()?)
        .stderr(log()?);
    let started = {
        let _role = state.work().await.map_err(|e| e.1)?;
        install.status().await
    };
    if !started.is_ok_and(|status| status.success()) {
        return Err("Cannot start the installer.".into());
    }
    sleep(INSTALL_LIMIT).await;
    Err(format!("The new version was not installed. {}", see()))
}
