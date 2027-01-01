//! Prompts that are sent later: once at a time, or again and again. They are kept here, so
//! that no page has to be open. Their text is private: never log it.
//!
//! A job is moved on and saved *before* it is sent. So a daemon that dies in between leaves
//! one out rather than sending it twice.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json,
    extract::{Path as UrlPath, State, rejection::JsonRejection},
    http::StatusCode,
};
use protocol::{DashboardEvent, Job, JobRun, MAX_JOBS, MAX_PROMPT_BYTES, When};
use serde::{Deserialize, Serialize};
use tokio::{sync::Notify, time::sleep};
use uuid::Uuid;

use crate::{
    cron::Cron,
    folders, options,
    routes::{ApiFailure, Reply, blocking},
    runner,
    state::{Shared, lock, now_ms, read_private, write_private},
};

/// Timers stand still while the Mac sleeps, so none is set for longer than this.
const LOOK_EVERY: Duration = Duration::from_secs(20);
/// A time that has just passed, as while the form was being filled in, means now.
const GRACE_MS: u64 = 5 * 60_000;
const PASSED: &str = "That time has already passed";
const BUSY: &str = "Left out, as the chat was still busy";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Saved {
    last_id: u64,
    jobs: Vec<Job>,
}

pub struct JobStore {
    path: PathBuf,
    /// Held while the file is written, so memory and file change together.
    current: Mutex<Saved>,
    changed: Notify,
}

impl JobStore {
    pub fn load(state_dir: &Path) -> Self {
        let path = state_dir.join("jobs.json");
        Self {
            current: Mutex::new(read_private(&path)),
            path,
            changed: Notify::new(),
        }
    }

    pub(crate) fn load_for_host(dir: &Path, role: Option<&crate::host::Role>) -> Self {
        let store = Self::load(dir);
        // Work came over from the other host, by a take over or a return. It
        // may have sent what was due by then.
        if let Some(role) = role.filter(|r| r.base.is_some()) {
            let mut current = lock(&store.current);
            for job in &mut current.jobs {
                if job.next_ms.is_some_and(|at| at <= role.at_ms) {
                    job.overdue = true;
                }
            }
        }
        store
    }

    fn list(&self) -> Vec<Job> {
        let mut jobs = lock(&self.current).jobs.clone();
        // What comes next is first, and what is over comes last, the latest first.
        jobs.sort_by_key(|job| {
            let last = job.last.as_ref().map_or(0, |last| last.at_ms);
            (job.next_ms.unwrap_or(u64::MAX), u64::MAX - last)
        });
        jobs
    }

    /// Changes the list and its file, or neither. Blocking.
    fn change<T>(&self, change: impl FnOnce(&mut Saved) -> T) -> io::Result<T> {
        let mut current = lock(&self.current);
        let mut next = current.clone();
        let result = change(&mut next);
        write_private(&self.path, &serde_json::to_vec(&next)?)?;
        *current = next;
        Ok(result)
    }

    /// Takes out what is due and moves it on to its next time. Blocking.
    fn take_due(&self, now: u64) -> io::Result<Vec<Job>> {
        let is_due = |job: &Job| !job.overdue && job.next_ms.is_some_and(|at| at <= now);
        if !lock(&self.current).jobs.iter().any(is_due) {
            return Ok(Vec::new());
        }
        self.change(|saved| {
            let mut due = Vec::new();
            for job in saved.jobs.iter_mut().filter(|job| is_due(job)) {
                due.push(job.clone());
                // From now, so what the Mac has slept through is made up for only once.
                job.next_ms = match &job.when {
                    When::Once { .. } => None,
                    When::Cron { line } => Cron::parse(line).ok().and_then(|c| c.next(now)),
                };
            }
            due
        })
    }

    /// Keeps what became of a job. Without a run nothing was sent, as the daemon stops: the
    /// next one does it, unless the job was changed meanwhile. Blocking.
    fn sent(&self, job: &Job, run: Option<JobRun>) -> io::Result<()> {
        self.change(|saved| {
            let Some(kept) = saved.jobs.iter_mut().find(|kept| kept.id == job.id) else {
                return;
            };
            if run.is_some() {
                kept.last = run;
            } else if kept.when == job.when && !kept.paused {
                kept.next_ms = job.next_ms;
            }
        })
    }

    /// Those that were due while another host had the work, and wait for a decision.
    pub(crate) fn overdue(&self) -> Vec<Job> {
        let current = lock(&self.current);
        current.jobs.iter().filter(|j| j.overdue).cloned().collect()
    }

    /// When each of them is due next. Blocking.
    pub fn due(&self) -> Vec<u64> {
        let current = lock(&self.current);
        current
            .jobs
            .iter()
            .filter(|j| !j.overdue)
            .filter_map(|job| job.next_ms)
            .collect()
    }

    fn next(&self) -> Option<u64> {
        lock(&self.current)
            .jobs
            .iter()
            .filter(|j| !j.overdue)
            .filter_map(|j| j.next_ms)
            .min()
    }
}

/// Sends the prompts when their time comes, until the daemon stops.
pub async fn keep(state: Shared) {
    while !state.shutdown.is_cancelled() {
        let mut soonest = Duration::from_millis(50);
        let shared = Arc::clone(&state);
        match blocking(move || {
            let Ok(_role) = shared.work_blocking() else {
                return Ok(Vec::new());
            };
            // The timer can resume before the peer poller notices a wake.
            let now = now_ms();
            if shared.peer.hold_schedules(now) {
                return Ok(Vec::new());
            }
            shared.jobs.take_due(now)
        })
        .await
        {
            Ok(Ok(due)) => {
                for job in due {
                    state.tasks.spawn(send(Arc::clone(&state), job, false));
                }
            }
            Ok(Err(e)) => {
                tracing::error!("cannot save jobs.json, so nothing is sent: {e}");
                soonest = LOOK_EVERY;
            }
            Err(_) => soonest = LOOK_EVERY,
        }
        let next = state.jobs.next();
        let pause = next.map(|at| {
            let left = Duration::from_millis(at.saturating_sub(now_ms()));
            left.clamp(soonest, LOOK_EVERY)
        });
        tokio::select! {
            () = state.shutdown.cancelled() => return,
            () = state.jobs.changed.notified() => {}
            () = sleep(pause.unwrap_or_default()), if pause.is_some() => {}
        }
    }
}

/// Sends the prompt of a job and keeps what became of it.
async fn send(state: Shared, job: Job, by_hand: bool) {
    let chat = job
        .session_id
        .as_deref()
        .and_then(folders::parse_session_id);
    let id = chat.unwrap_or_else(Uuid::new_v4);
    let repeats = matches!(job.when, When::Cron { .. });
    let before = job.last.as_ref();
    let before = before.and_then(|last| folders::parse_session_id(&last.session_id));
    let is_busy = |id: Uuid| state.runner.session(id).is_active();
    // Slow ones that repeat would pile up.
    let may_wait = !repeats || by_hand;
    let result = if let Err(e) = state.work().await {
        Err(e.1)
    } else if !may_wait && before.is_some_and(is_busy) {
        Err(BUSY.to_owned())
    } else {
        state.wake.starting(id);
        let result = deliver(&state, &job, id, may_wait).await;
        state.wake.started(id, result.is_ok());
        result
    };
    let is_cut_off = result.is_err() && !by_hand && state.shutdown.is_cancelled();
    if let Err(reason) = &result {
        tracing::warn!("a scheduled prompt was not sent: {reason}");
    }
    let run = JobRun {
        at_ms: now_ms(),
        session_id: match (&result, before) {
            // Keeps an eye on the one that is still busy.
            (Err(_), Some(before)) if chat.is_none() => before,
            _ => id,
        }
        .to_string(),
        error: result.err(),
    };
    // Whoever sent it by hand knows, and what was cut off is sent by the next daemon.
    if !by_hand && !is_cut_off {
        crate::journal::scheduled(&state, &job, &run);
    }
    let shared = Arc::clone(&state);
    let kept = blocking(move || shared.jobs.sent(&job, (!is_cut_off).then_some(run)));
    if let Ok(Err(e)) = kept.await {
        tracing::error!("cannot save jobs.json: {e}");
    }
    state.notify(DashboardEvent::JobsChanged);
}

/// Never let a stored job silently switch agents.
fn target(state: &Shared, job: &Job, id: Uuid) -> Result<(), String> {
    if job.agent == protocol::Agent::Codex && state.config.codex_bin.is_none() {
        return Err("Codex is unavailable".into());
    }
    if job.session_id.is_some() {
        let chat = state.chats.get(id);
        if chat.as_ref().map(|c| c.agent).unwrap_or_default() != job.agent {
            return Err("Choose a chat for the selected agent".into());
        }
        if chat.is_some_and(|c| c.folder != job.folder) {
            return Err("This chat belongs to a different folder".into());
        }
    }
    Ok(())
}

/// As a prompt, or as a message if the chat is at work and this one may wait.
async fn deliver(state: &Shared, job: &Job, id: Uuid, may_wait: bool) -> Result<(), String> {
    target(state, job, id)?;
    if job.session_id.is_none() {
        let agent = job.agent;
        let shared = state.clone();
        let folder = job.folder.clone();
        blocking(move || {
            let _role = shared.work_blocking().map_err(|e| e.1)?;
            shared
                .chats
                .save(
                    id,
                    crate::sessions::Chat {
                        folder,
                        agent,
                        thread: None,
                        unconfirmed: false,
                    },
                )
                .map_err(|_| "Cannot save chat".to_owned())
        })
        .await
        .map_err(|_| "Cannot create chat")??;
    }
    let session = state.runner.session(id);
    let mut tries = 0;
    loop {
        let is_active = session.is_active();
        let text = job.text.clone();
        let result = if !is_active {
            let (folder, options) = (job.folder.clone(), job.options.clone());
            runner::start(
                state,
                &session,
                folder,
                runner::Prompt::Scheduled(text),
                options,
                Vec::new(),
            )
            .await
        } else if may_wait {
            let cwd = state
                .opened
                .resolve(&job.folder)
                .ok_or("The folder is no longer open")?;
            if !state.trust.is_trusted(&cwd) {
                return Err("Trust this folder first".into());
            }
            runner::say(state, &session, text, Vec::new(), None).await
        } else {
            Err(BUSY.to_owned())
        };
        tries += 1;
        // A run may have begun or ended just now, as when two are due for the same chat.
        if result.is_ok() || session.is_active() == is_active || tries == 3 {
            return result;
        }
    }
}

/// Looks at what a client wants. Blocking.
fn checked(state: &Shared, job: &mut Job) -> Result<(), String> {
    if job.text.trim().is_empty() {
        return Err("The prompt is empty".into());
    }
    if job.text.len() > MAX_PROMPT_BYTES {
        return Err("The prompt is larger than 1 MB".into());
    }
    if job.agent == protocol::Agent::Claude {
        options::check(&job.options)?;
    }
    let id = match &job.session_id {
        Some(id) => folders::parse_session_id(id).ok_or("That is not a chat")?,
        None => Uuid::new_v4(),
    };
    target(state, job, id)?;
    runner::locate(state, &job.folder, id)?;
    let now = now_ms();
    let next = match &mut job.when {
        When::Once { at_ms } if at_ms.saturating_add(GRACE_MS) < now => {
            return Err(PASSED.into());
        }
        When::Once { at_ms } => *at_ms,
        When::Cron { line } => {
            *line = line.split_whitespace().collect::<Vec<_>>().join(" ");
            let next = Cron::parse(line)?.next(now);
            next.ok_or("There is no such date")?
        }
    };
    job.overdue = false;
    job.next_ms = (!job.paused).then_some(next);
    Ok(())
}

fn not_found() -> ApiFailure {
    ApiFailure(StatusCode::NOT_FOUND, "no such scheduled prompt".into())
}

/// Tells everybody, unless the change could not be saved.
fn settle<T>(state: &Shared, result: io::Result<T>) -> Result<T, ApiFailure> {
    let result = result.map_err(|e| {
        tracing::error!("cannot save jobs.json: {e}");
        let message = "The schedule cannot be saved".into();
        ApiFailure(StatusCode::INTERNAL_SERVER_ERROR, message)
    })?;
    state.jobs.changed.notify_one();
    state.wake.look();
    state.notify(DashboardEvent::JobsChanged);
    Ok(result)
}

pub async fn list(State(state): State<Shared>) -> Reply<Vec<Job>> {
    blocking(move || state.jobs.list()).await.map(Json)
}

pub async fn save(
    State(state): State<Shared>,
    body: Result<Json<Job>, JsonRejection>,
) -> Reply<Vec<Job>> {
    // The reason in the rejection can quote the prompt.
    let Json(mut job) = body.map_err(|e| {
        let message = "that is not a scheduled prompt, or too large".into();
        ApiFailure(e.status(), message)
    })?;
    blocking(move || {
        checked(&state, &mut job).map_err(|e| ApiFailure(StatusCode::BAD_REQUEST, e))?;
        let _role = state.work_blocking()?;
        let saved = state.jobs.change(|saved| {
            if job.id == 0 {
                if saved.jobs.len() >= MAX_JOBS {
                    let message = format!("There are {MAX_JOBS} already. Delete one first");
                    return Err(ApiFailure(StatusCode::BAD_REQUEST, message));
                }
                saved.last_id += 1;
                job.id = saved.last_id;
                job.last = None;
                saved.jobs.push(job);
                return Ok(());
            }
            let old = saved.jobs.iter_mut().find(|old| old.id == job.id);
            let old = old.ok_or_else(not_found)?;
            if old.overdue {
                return Err(ApiFailure(
                    StatusCode::CONFLICT,
                    "Choose Send or Skip for the missed prompt first.".into(),
                ));
            }
            // Sent while it was being edited: not once more for the same time.
            if let When::Once { at_ms } = job.when
                && old.when == job.when
                && old.next_ms.is_none()
                && !old.paused
                && at_ms <= now_ms()
            {
                return Err(ApiFailure(StatusCode::BAD_REQUEST, PASSED.into()));
            }
            job.last = old.last.take();
            *old = job;
            Ok(())
        });
        settle(&state, saved)??;
        Ok(Json(state.jobs.list()))
    })
    .await?
}

pub async fn remove(State(state): State<Shared>, UrlPath(id): UrlPath<u64>) -> Reply<Vec<Job>> {
    blocking(move || {
        let _role = state.work_blocking()?;
        let removed = state.jobs.change(|saved| {
            let before = saved.jobs.len();
            saved.jobs.retain(|job| job.id != id);
            saved.jobs.len() < before
        });
        if !settle(&state, removed)? {
            return Err(not_found());
        }
        Ok(Json(state.jobs.list()))
    })
    .await?
}

/// A decision applies only to the occurrence shown to the user.
#[derive(Deserialize)]
pub struct Decision {
    at_ms: u64,
    send: bool,
}

pub async fn decide(
    State(state): State<Shared>,
    UrlPath(id): UrlPath<u64>,
    Json(decision): Json<Decision>,
) -> Reply<Vec<Job>> {
    let shared = state.clone();
    let job = blocking(move || {
        let _role = shared.work_blocking()?;
        let found = shared.jobs.change(|saved| {
            let job = saved
                .jobs
                .iter_mut()
                .find(|j| j.id == id && j.overdue && j.next_ms == Some(decision.at_ms))?;
            job.overdue = false;
            job.next_ms = match &job.when {
                When::Once { .. } => None,
                When::Cron { line } => Cron::parse(line).ok().and_then(|c| c.next(now_ms())),
            };
            Some(job.clone())
        });
        settle(&shared, found)
    })
    .await??
    .ok_or_else(not_found)?;
    if decision.send {
        let _ = state.tasks.spawn(send(state.clone(), job, true)).await;
    }
    blocking(move || state.jobs.list()).await.map(Json)
}

/// Sends it now. One that was to be sent once is not sent again.
pub async fn run_now(State(state): State<Shared>, UrlPath(id): UrlPath<u64>) -> Reply<Vec<Job>> {
    let shared = Arc::clone(&state);
    let job = blocking(move || {
        let _role = shared.work_blocking()?;
        let found = shared.jobs.change(|saved| {
            let job = saved
                .jobs
                .iter_mut()
                .find(|job| job.id == id && !job.overdue)?;
            if matches!(job.when, When::Once { .. }) {
                job.next_ms = None;
            }
            Some(job.clone())
        });
        settle(&shared, found)
    })
    .await??
    .ok_or_else(not_found)?;
    // By itself, as the client may go away meanwhile.
    let _ = state.tasks.spawn(send(Arc::clone(&state), job, true)).await;
    blocking(move || state.jobs.list()).await.map(Json)
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use protocol::DashboardEvent;
    use tempfile::TempDir;

    use super::*;
    use crate::{config::Config, state::AppState};

    fn job(id: u64, when: When) -> Job {
        Job {
            agent: Default::default(),
            id,
            folder: "app".into(),
            session_id: None,
            text: "hi".into(),
            options: Default::default(),
            when,
            paused: false,
            overdue: false,
            next_ms: Some(1000),
            last: None,
        }
    }

    fn every_minute() -> When {
        let line = "* * * * *".into();
        When::Cron { line }
    }

    /// With a `claude` that is at work until it is stopped.
    fn state(home: &TempDir) -> Shared {
        let home = home.path().canonicalize().unwrap();
        let app = home.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(home.join("state")).unwrap();
        let claude = home.join("claude");
        fs::write(&claude, "#!/bin/sh\nexec cat > /dev/null\n").unwrap();
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
        let open = serde_json::json!({"folders": [{"name": "app", "path": app, "open": true}]});
        fs::write(home.join("state/folders.json"), open.to_string()).unwrap();
        let trusted = serde_json::json!({"projects": {app.to_str().unwrap(): {"hasTrustDialogAccepted": true}}});
        fs::write(home.join(".claude.json"), trusted.to_string()).unwrap();
        let config = Config::from_lookup(&home, |key| {
            let value = match key {
                "HOME" | "WATCH_ROOT" => home.clone(),
                "CLAUDE_BIN" => claude.clone(),
                "COCKPIT_STATE_DIR" => home.join("state"),
                "TAILSCALE_BIN" => "/nonexistent/tailscale".into(),
                "AGENT_AUTH_TOKEN" => return Some("0123456789abcdef".repeat(4)),
                _ => return None,
            };
            Some(value.to_str().unwrap().to_owned())
        });
        Arc::new(AppState::new(crate::state::WebState::new(
            config.unwrap(),
            None,
        )))
    }

    #[tokio::test]
    async fn a_slow_chat_is_left_alone_until_it_is_done() {
        let home = tempfile::tempdir().unwrap();
        let state = state(&home);
        let mut events = state.events.subscribe();
        let looking = tokio::spawn(keep(Arc::clone(&state)));
        let mut slow = job(1, every_minute());
        slow.next_ms = None;
        state.jobs.change(|saved| saved.jobs.push(slow)).unwrap();
        let mut chat = None;
        for turn in 0..4 {
            state
                .jobs
                .change(|saved| saved.jobs[0].next_ms = Some(1000))
                .unwrap();
            state.jobs.changed.notify_one();
            while events.recv().await.unwrap() != DashboardEvent::JobsChanged {}
            let last = state.jobs.list()[0].last.clone().unwrap();
            assert_eq!(last.error.is_some(), turn > 0, "{turn}");
            assert_eq!(
                *chat.get_or_insert(last.session_id.clone()),
                last.session_id
            );
            assert_eq!(state.runner.active_in("app").len(), 1);
        }

        // Taken, but the daemon stops before it is sent.
        let once = job(2, When::Once { at_ms: 1000 });
        state.jobs.change(|saved| saved.jobs.push(once)).unwrap();
        state.shutdown.cancel();
        looking.await.unwrap();
        let due = state.jobs.take_due(now_ms()).unwrap().pop().unwrap();
        assert_eq!(due.id, 2);
        send(Arc::clone(&state), due, false).await;
        let kept = JobStore::load(&home.path().join("state")).list();
        assert_eq!(
            (kept[0].id, kept[0].next_ms, &kept[0].last),
            (2, Some(1000), &None)
        );
        state.tasks.close();
        state.tasks.wait().await;
    }

    #[test]
    fn what_was_not_sent_stays_due_unless_it_was_changed() {
        let dir = tempfile::tempdir().unwrap();
        let once = || When::Once { at_ms: 1000 };
        let jobs = vec![job(1, once()), job(2, every_minute()), job(3, once())];
        let store = JobStore::load(dir.path());
        store.change(|saved| saved.jobs = jobs).unwrap();
        let due = store.take_due(2000).unwrap();
        assert_eq!(due.len(), 3);
        // Already in the file, before anything is sent.
        let after = JobStore::load(dir.path());
        assert!(after.take_due(2000).unwrap().is_empty());
        store.change(|saved| saved.jobs[2].paused = true).unwrap();
        for job in &due {
            store.sent(job, None).unwrap();
        }
        let due = JobStore::load(dir.path()).take_due(2000).unwrap();
        assert_eq!(due.iter().map(|job| job.id).collect::<Vec<_>>(), [1, 2]);
    }
    fn config(home: &std::path::Path, kind: &str, bind: &str, peer: &str) -> Config {
        Config::from_lookup(home, |name| {
            Some(match name {
                "HOME" | "WATCH_ROOT" => home.display().to_string(),
                "TAILSCALE_BIN" => "/nonexistent/tailscale".into(),
                "CLAUDE_BIN" => "/usr/bin/false".into(),
                "COCKPIT_HOST" => kind.into(),
                "COCKPIT_ROLE_FILE" => "control/role.json".into(),
                "COCKPIT_STATE_DIR" => "state".into(),
                "AGENT_AUTH_TOKEN" => "test-0123456789".repeat(3),
                "COCKPIT_PEER_KEY" => kind.repeat(12),
                "COCKPIT_PEER_SEND_KEY" => if kind == "mac" { "server" } else { "mac" }.repeat(12),
                "COCKPIT_PEER_URL" => format!("http://{peer}"),
                "COCKPIT_TAKE_OVER" => "on".into(),
                "BIND_ADDR" => bind.into(),
                _ => return None,
            })
        })
        .unwrap()
    }

    #[tokio::test]
    async fn waking_scheduler_checks_the_server_before_taking_a_job() {
        use crate::{
            Daemon,
            host::{self, Phase},
            state::Web,
        };
        use protocol::HostKind;

        let mac_home = tempfile::tempdir().unwrap();
        let server_home = tempfile::tempdir().unwrap();
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        let config_mac = config(mac_home.path(), "mac", "127.0.0.1:0", &address);
        let path = config_mac.state_dir.join("jobs.json");
        let mac = Daemon::start(config_mac).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while mac.state.peer.status().1.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let config_server = config(
            server_home.path(),
            "server",
            &address,
            &mac.addresses[0].to_string(),
        );
        let switch = host::switch(
            config_server.role_file.as_ref().unwrap(),
            None,
            HostKind::Server,
            Phase::Active,
            None,
        )
        .unwrap();
        let server = Daemon::start(config_server).await.unwrap();
        // Let the scheduler notice the sleep before the next periodic poll.
        let Web::Active(app) = &mac.state else {
            panic!("Mac started on standby")
        };
        app.peer.simulate_sleep();
        app.jobs
            .change(|saved| saved.jobs.push(job(1, When::Once { at_ms: 1000 })))
            .unwrap();
        let jobs = fs::read_to_string(&path).unwrap();
        app.jobs.changed.notify_one();
        tokio::time::timeout(Duration::from_secs(4), mac.stopping())
            .await
            .unwrap();
        assert_eq!(app.jobs.due(), [1000]);
        assert_eq!(
            host::read(mac.state.config.role_file.clone())
                .await
                .unwrap()
                .unwrap()
                .role,
            Some(switch)
        );
        mac.shutdown().await;
        server.shutdown().await;
        assert_eq!(fs::read_to_string(path).unwrap(), jobs);
    }
}
