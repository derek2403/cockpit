//! Wakes the Mac shortly before scheduled prompts are due, if the user has allowed it, and
//! keeps it awake until they are done.
//!
//! Only root can plan wake times. So `sudo` runs `pmset`, by a rule that allows nothing else
//! (see [`permission`]).

pub mod permission;

use std::{
    collections::{BTreeSet, HashMap},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::Duration,
};

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
};
use protocol::{DashboardEvent, SetWake, WakeStatus};
use serde::{Deserialize, Serialize};
use tokio::{
    process::Child,
    sync::Notify,
    time::{sleep, timeout},
};
use uuid::Uuid;

use crate::{
    cron, files, mac,
    routes::{ApiFailure, Reply, blocking, internal},
    state::{Shared, lock, now_ms, read_private, write_private},
};

const PMSET: &str = "/usr/bin/pmset";
const SUDO: &str = "/usr/bin/sudo";
/// The Mac needs a moment, and the network too.
const AHEAD_MS: u64 = 2 * 60_000;
/// With less time than this the Mac stays awake instead. So a prompt every few minutes needs
/// no wake times.
const SOON_MS: u64 = 5 * 60_000;
/// `pmset` takes years of two digits, so what is far away has to wait.
const FAR_MS: u64 = 300 * 24 * 3_600_000;
const MAX_WAKES: usize = 5;
/// Timers stand still while the Mac sleeps, so none is set for longer than this.
const LOOK_EVERY: Duration = Duration::from_secs(20);
/// After a failure. A visit to the page tries again at once.
const RETRY_MS: u64 = 15 * 60_000;
const TOOL_LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Saved {
    on: bool,
    /// The wake times that the Mac has from here.
    set: BTreeSet<u64>,
    /// Being set right now. After a crash nobody knows whether the Mac has it.
    trying: Option<u64>,
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            on: true,
            set: BTreeSet::new(),
            trying: None,
        }
    }
}

#[derive(Default)]
struct Current {
    /// `None` until somebody has looked.
    allowed: Option<bool>,
    problem: Option<String>,
    rest_until: u64,
    /// The chats where a scheduled prompt is at work, or `false` while it is being sent.
    runs: HashMap<Uuid, bool>,
}

pub struct Wake {
    path: PathBuf,
    /// Held while the file is written, so memory and file change together.
    saved: Mutex<Saved>,
    current: Mutex<Current>,
    changed: Notify,
}

impl Wake {
    pub fn load(state_dir: &Path) -> Self {
        let path = state_dir.join("wake.json");
        Self {
            saved: Mutex::new(read_private(&path)),
            path,
            current: Mutex::default(),
            changed: Notify::new(),
        }
    }

    /// The Mac stays awake from here until the run in this chat has ended.
    pub fn starting(&self, id: Uuid) {
        lock(&self.current).runs.insert(id, false);
        self.changed.notify_one();
    }

    pub fn started(&self, id: Uuid, is_sent: bool) {
        let mut current = lock(&self.current);
        if is_sent {
            current.runs.insert(id, true);
        } else {
            current.runs.remove(&id);
        }
        drop(current);
        self.changed.notify_one();
    }

    /// A run in this chat is over.
    pub fn ended(&self, id: Uuid) {
        let mut current = lock(&self.current);
        // That of an earlier run says nothing about the one that is being started.
        if current.runs.get(&id) == Some(&true) {
            current.runs.remove(&id);
            self.changed.notify_one();
        }
    }

    /// The schedule has changed.
    pub fn look(&self) {
        self.changed.notify_one();
    }

    /// Changes memory and file, or neither. Blocking.
    fn change(&self, change: impl FnOnce(&mut Saved)) -> io::Result<Saved> {
        let mut saved = lock(&self.saved);
        let mut next = saved.clone();
        change(&mut next);
        if next != *saved {
            write_private(&self.path, &serde_json::to_vec(&next)?)?;
            *saved = next.clone();
        }
        Ok(next)
    }

    /// Blocking.
    fn status(&self) -> WakeStatus {
        let (on, next_ms) = {
            let saved = lock(&self.saved);
            (saved.on, saved.set.first().copied())
        };
        let current = lock(&self.current);
        WakeStatus {
            allowed: current.allowed == Some(true),
            on,
            next_ms: next_ms.filter(|_| on),
            problem: current.problem.clone(),
            command: permission::command("install").unwrap_or_default(),
        }
    }

    fn set_allowed(&self, allowed: bool) {
        let mut current = lock(&self.current);
        if current.allowed.replace(allowed) != Some(allowed) {
            current.rest_until = 0;
            match allowed {
                true => tracing::info!("the Mac can be woken for scheduled prompts"),
                false => tracing::info!("no permission to wake the Mac for scheduled prompts"),
            }
        }
    }

    fn fail(&self, problem: String) {
        let mut current = lock(&self.current);
        current.rest_until = now_ms() + RETRY_MS;
        if current.problem.as_ref() != Some(&problem) {
            tracing::warn!("cannot wake the Mac for scheduled prompts: {problem}");
            current.problem = Some(problem);
        }
    }
}

/// The wake times there should be. One that is set stays, however little time is left.
fn wanted(due: &[u64], set: &BTreeSet<u64>, now: u64) -> BTreeSet<u64> {
    let times: BTreeSet<u64> = due
        .iter()
        .filter(|&&at| at < now.saturating_add(FAR_MS))
        // `pmset` knows only whole seconds.
        .map(|at| at.saturating_sub(AHEAD_MS) / 1000 * 1000)
        .filter(|at| *at > now && (at + AHEAD_MS > now + SOON_MS || set.contains(at)))
        .collect();
    times.into_iter().take(MAX_WAKES).collect()
}

/// As `pmset` takes it, in the time zone of the Mac.
fn date(at_ms: u64) -> Option<String> {
    let tm = cron::local((at_ms / 1000) as i64)?;
    Some(format!(
        "{:02}/{:02}/{:02} {:02}:{:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_year % 100,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    ))
}

/// Runs `sudo`, which never asks for a password here. The error is for the user.
async fn sudo(args: &[&str]) -> Result<(), String> {
    let mut command = mac::command("sudo", &["-n"]);
    let output = command.args(args).stdin(Stdio::null()).output();
    let output = match timeout(TOOL_LIMIT, output).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => return Err(format!("sudo does not run: {e}")),
        Err(_) => return Err("sudo does not answer".into()),
    };
    let text = [output.stderr, output.stdout].concat();
    let text = String::from_utf8_lossy(&text);
    // `pmset` can report an error and still end as if all was well.
    if output.status.success() && !text.contains("Error") {
        return Ok(());
    }
    let line = text.lines().find(|line| !line.trim().is_empty());
    let line = line.unwrap_or("pmset failed").trim();
    Err(line.chars().take(200).collect())
}

/// Whether wake times can be planned without a password. It changes nothing.
async fn may(state: &Shared) -> bool {
    if mac::tool("sudo") == Path::new(SUDO) {
        // A daemon with another home folder, as in tests, leaves the Mac alone.
        let is_own = files::trash::own_home().is_some_and(|own| own == state.config.home);
        // Without our file `sudo -l` can still say yes, to what takes a password.
        if !is_own || !permission::is_installed() {
            return false;
        }
    }
    let example = "01/01/30 00:00:00";
    sudo(&["-l", PMSET, "schedule", "wake", example, "cockpit"])
        .await
        .is_ok()
}

async fn change(state: &Shared, change: impl FnOnce(&mut Saved) + Send + 'static) -> Option<Saved> {
    let shared = state.clone();
    match blocking(move || shared.wake.change(change)).await {
        Ok(Ok(saved)) => Some(saved),
        _ => {
            // Without the file, a wake time could be left behind.
            state.wake.fail("The wake times cannot be saved".into());
            None
        }
    }
}

/// Makes the wake times of the Mac those that are wanted.
async fn plan(state: &Shared, due: &[u64]) {
    let now = now_ms();
    let Some(saved) = change(state, move |saved| saved.set.retain(|at| *at > now)).await else {
        return;
    };
    let wanted = match saved.on {
        true => wanted(due, &saved.set, now),
        false => BTreeSet::new(),
    };
    let missing: Vec<u64> = wanted.difference(&saved.set).copied().collect();
    if missing.is_empty() {
        lock(&state.wake.current).problem = None;
    }
    let mut extra: Vec<u64> = saved.set.difference(&wanted).copied().collect();
    extra.extend(saved.trying);
    if missing.is_empty() && extra.is_empty() {
        return;
    }
    let (allowed, rests) = {
        let current = lock(&state.wake.current);
        (current.allowed, now < current.rest_until)
    };
    if allowed != Some(true) {
        if rests {
            return;
        }
        let allowed = may(state).await;
        state.wake.set_allowed(allowed);
        if !allowed {
            lock(&state.wake.current).rest_until = now + RETRY_MS;
            return;
        }
    }
    for at in extra {
        if state.shutdown.is_cancelled() {
            return;
        }
        if at > now
            && let Some(date) = date(at)
            && let Err(e) = sudo(&[PMSET, "schedule", "cancel", "wake", &date, "cockpit"]).await
            && saved.trying != Some(at)
        {
            if !may(state).await {
                return state.wake.set_allowed(false);
            }
            // The Mac then wakes once for nothing, which is not worth another try.
            tracing::warn!("cannot cancel a wake time: {e}");
        }
        let forget = move |saved: &mut Saved| {
            saved.set.remove(&at);
            saved.trying.take_if(|trying| *trying == at);
        };
        if change(state, forget).await.is_none() {
            return;
        }
    }
    if rests {
        return;
    }
    for at in missing {
        let Some(date) = date(at) else { continue };
        if state.shutdown.is_cancelled()
            || change(state, move |saved| saved.trying = Some(at))
                .await
                .is_none()
        {
            return;
        }
        let result = sudo(&[PMSET, "schedule", "wake", &date, "cockpit"]).await;
        let is_set = result.is_ok();
        let settle = move |saved: &mut Saved| {
            saved.trying = None;
            if is_set {
                saved.set.insert(at);
            }
        };
        if change(state, settle).await.is_none() {
            return;
        }
        if let Err(e) = result {
            if may(state).await {
                state.wake.fail(e);
            } else {
                state.wake.set_allowed(false);
            }
            return;
        }
        lock(&state.wake.current).problem = None;
    }
}

/// Keeps the Mac awake, apart from what the user has chosen for it (see [`mac`]).
#[derive(Default)]
struct Hold {
    child: Option<Child>,
    has_failed: bool,
}

impl Hold {
    async fn set(&mut self, wanted: bool) {
        if !wanted {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill().await;
            }
            return;
        }
        if let Some(child) = &mut self.child
            && matches!(child.try_wait(), Ok(None))
        {
            return;
        }
        match mac::caffeinate() {
            Ok(child) => self.child = Some(child),
            Err(e) => {
                self.child = None;
                if !self.has_failed {
                    tracing::error!("cannot run caffeinate: {e}");
                }
                self.has_failed = true;
            }
        }
    }
}

/// Whether a prompt is due soon or at work.
fn is_needed(state: &Shared, due: &[u64], now: u64) -> bool {
    let mut current = lock(&state.wake.current);
    let runner = &state.runner;
    current
        .runs
        .retain(|id, is_sent| !*is_sent || runner.session(*id).is_active());
    let soon = now.saturating_sub(SOON_MS)..=now + SOON_MS;
    !current.runs.is_empty() || due.iter().any(|at| soon.contains(at))
}

/// Does all of this until the daemon stops.
pub async fn keep(state: Shared) {
    let mut hold = Hold::default();
    let mut told = None;
    while !state.shutdown.is_cancelled() {
        let shared = state.clone();
        let Ok(due) = blocking(move || shared.jobs.due()).await else {
            break;
        };
        let is_needed = is_needed(&state, &due, now_ms());
        hold.set(is_needed && !mac::is_low(mac::battery().await))
            .await;
        plan(&state, &due).await;
        let shared = state.clone();
        let Ok((status, has_times)) = blocking(move || {
            let saved = lock(&shared.wake.saved).clone();
            (shared.wake.status(), !saved.set.is_empty())
        })
        .await
        else {
            break;
        };
        if told.as_ref() != Some(&status) {
            told = Some(status);
            state.notify(DashboardEvent::WakeChanged);
        }
        let has_work = is_needed || has_times || !due.is_empty();
        tokio::select! {
            () = state.shutdown.cancelled() => break,
            () = state.wake.changed.notified() => {}
            () = sleep(LOOK_EVERY), if has_work => {}
        }
    }
    hold.set(false).await;
}

/// `GET /api/wake`. Looks anew, as the user may have come from the terminal just now.
pub async fn status(State(state): State<Shared>) -> Reply<WakeStatus> {
    let allowed = may(&state).await;
    state.wake.set_allowed(allowed);
    let try_again = {
        let mut current = lock(&state.wake.current);
        if current.problem.is_some() {
            current.rest_until = 0;
        }
        allowed && current.rest_until == 0
    };
    if try_again {
        state.wake.changed.notify_one();
    }
    blocking(move || state.wake.status()).await.map(Json)
}

/// `PUT /api/wake`
pub async fn set(
    State(state): State<Shared>,
    body: Result<Json<SetWake>, JsonRejection>,
) -> Reply<WakeStatus> {
    let Json(SetWake { on }) = body.map_err(|e| ApiFailure(e.status(), e.body_text()))?;
    let shared = state.clone();
    let status = blocking(move || {
        shared.wake.change(|saved| saved.on = on)?;
        Ok::<_, io::Error>(shared.wake.status())
    });
    let status = status.await?.map_err(|e| {
        tracing::error!("cannot save wake.json: {e}");
        internal()
    })?;
    lock(&state.wake.current).rest_until = 0;
    state.wake.changed.notify_one();
    Ok(Json(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: u64 = 60_000;

    #[test]
    fn the_soonest_wake_times() {
        let now = 1_800_000_000_000;
        let at = |minutes: u64| now + minutes * MINUTE;
        let none = BTreeSet::new();
        // Too soon, over, twice the same, too many, and too far away.
        let due = [5, 0, 60, 60, 6, 90, 80, 70, 100, 110].map(at);
        let times = wanted(&due, &none, now);
        assert_eq!(times, BTreeSet::from([4, 58, 68, 78, 88].map(at)));
        assert_eq!(wanted(&[u64::MAX, now + FAR_MS], &none, now), none);
        // One that is set is left alone until it is over.
        let set = BTreeSet::from([at(1)]);
        assert_eq!(wanted(&[at(3)], &set, now), set);
        assert_eq!(wanted(&[at(3)], &set, at(1)), none);
        assert_eq!(wanted(&[at(4)], &set, now), none);
        assert_eq!(wanted(&[at(10) + 1234], &none, now), [at(8) + 1000].into());
    }

    #[test]
    fn dates_are_as_pmset_takes_them() {
        let text = date(1_800_000_000_000).unwrap();
        // The day depends on the time zone, which is never half a minute off.
        assert!(text.starts_with("01/1") && text.contains("/27 "), "{text}");
        assert!(text.ends_with(":00") && text.len() == 17, "{text}");
    }
}
