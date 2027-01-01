//! Tells the user's devices when the Mac stops answering the standby server.
//!
//! Only where the page offers Take over: a server on standby with Take over switched on.
//! One notification for each outage, and one when the Mac is back. A Mac that goes to
//! sleep idle is normal, as every evening, so silence after an idle answer is news only if
//! the user had it kept awake, and then much later than after an answer that named work.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{Json, extract::State, http::StatusCode};
use protocol::HostKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Phase, read_json};
use crate::{
    config::Config,
    push,
    routes::{ApiFailure, Reply, blocking},
    state::{Shared, Web, WebState, lock, now_ms, write_private},
    transcript::parse_timestamp,
};

/// Silence after an answer that named work, before the devices are told.
pub const BUSY: Duration = Duration::from_secs(3 * 60);
/// The same after an answer without work, of a Mac that is kept awake.
pub const IDLE: Duration = Duration::from_secs(30 * 60);
/// A jump of the clock beyond the time that passed here means that this host slept, as
/// in `peer::Clock`. It knows nothing about that time, so the count begins anew.
const SLEPT_MS: u64 = 30_000;

/// In the state directory. The copies of the Mac's state leave out every file there whose
/// name begins with `push.` (`state_never` in deploy/standby/rules.py), and a copy would
/// remove any other file that the Mac does not have. So this one stays the server's own.
pub(crate) const FILE: &str = "push.peer.json";

/// How long the Mac may be silent. Only tests and `COCKPIT_PEER_ALERT_MINUTES` change it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct After {
    pub busy: Duration,
    pub idle: Duration,
}

impl Default for After {
    fn default() -> Self {
        Self {
            busy: BUSY,
            idle: IDLE,
        }
    }
}

impl After {
    /// Two numbers of minutes, possibly with fractions: after work, and after none.
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        const MAX: f64 = 7.0 * 24.0 * 60.0;
        let Some(raw) = raw else {
            return Ok(Self::default());
        };
        let minutes = |part: &str| {
            part.trim()
                .parse()
                .ok()
                .filter(|minutes| (0.0..=MAX).contains(minutes))
                .map(|minutes: f64| Duration::from_secs_f64(minutes * 60.0))
        };
        raw.split_once(',')
            .and_then(|(busy, idle)| {
                Some(Self {
                    busy: minutes(busy)?,
                    idle: minutes(idle)?,
                })
            })
            .filter(|after| after.busy <= after.idle)
            .ok_or_else(|| {
                format!(
                    "COCKPIT_PEER_ALERT_MINUTES must be two numbers of minutes from 0 to {MAX}, \
                     such as 3,30, the first not above the second"
                )
            })
    }
}

/// What is at work on the active host, in its answer to the role poll. A daemon from
/// before this existed sends none, which counts as idle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AtWork {
    #[serde(default)]
    chats: u32,
    /// Of Brain: queued, running or being checked.
    #[serde(default)]
    steps: u32,
    /// Terminals in which a program runs.
    #[serde(default)]
    terminals: u32,
    /// Keep awake is on, so the Mac should not sleep.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    awake: bool,
}

impl AtWork {
    /// What an update waits for, and the steps of Brain. Blocking.
    fn count(state: &Shared) -> Self {
        let busy = |terminal: &protocol::TerminalInfo| terminal.program.is_some();
        // A step runs as a turn of a chat, and is not to be counted as both.
        let (steps, theirs) = state.brain.steps_at_work();
        let active = state.runner.active();
        Self {
            chats: active
                .iter()
                .filter(|(id, ..)| !theirs.contains(id))
                .count() as u32,
            steps,
            terminals: state.terminals.list().iter().filter(|t| busy(t)).count() as u32,
            awake: state.mac.is_kept_awake(),
        }
    }

    fn is_busy(self) -> bool {
        self.chats + self.steps + self.terminals > 0
    }

    /// The silence after this answer that is news, if any is.
    fn limit(self, after: After) -> Option<Duration> {
        match self {
            work if work.is_busy() => Some(after.busy),
            Self { awake: true, .. } => Some(after.idle),
            _ => None,
        }
    }

    /// "2 chats and 1 terminal were running", or nothing for an idle host.
    fn words(self) -> Option<String> {
        let counted = [
            (self.chats, "chat"),
            (self.steps, "Brain step"),
            (self.terminals, "terminal"),
        ];
        let parts: Vec<_> = counted
            .into_iter()
            .filter(|(count, _)| *count > 0)
            .map(|(count, name)| number(u64::from(count), name))
            .collect();
        let (last, first) = parts.split_last()?;
        let verb = if self.chats + self.steps + self.terminals == 1 {
            "was"
        } else {
            "were"
        };
        Some(if first.is_empty() {
            format!("{last} {verb} running")
        } else {
            format!("{} and {last} {verb} running", first.join(", "))
        })
    }
}

/// For the answer of an active host. A host that does no work has nothing to say.
pub(crate) async fn at_work(state: &Web) -> Option<AtWork> {
    let Web::Active(app) = state else { return None };
    if !app.working() {
        return None;
    }
    let app = app.clone();
    blocking(move || AtWork::count(&app)).await.ok()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Saved {
    /// The choice on the standby page.
    #[serde(default = "yes")]
    on: bool,
    /// Kept so that a restart neither tells the devices twice nor forgets the Mac.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outage: Option<Outage>,
}

fn yes() -> bool {
    true
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            on: true,
            outage: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Outage {
    /// The last answer, by the clock of this host.
    since_ms: u64,
    /// What that answer said was at work.
    #[serde(default)]
    work: AtWork,
    /// When the devices were told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    told_ms: Option<u64>,
}

#[derive(Debug, PartialEq)]
enum Notice {
    Down { silent_ms: u64, work: AtWork },
    Back { silent_ms: u64 },
}

#[derive(Default)]
struct Watch {
    saved: Saved,
    /// The last answer since this daemon started.
    heard: Option<(u64, AtWork)>,
    /// The last poll: the clock, and the time that passed here.
    looked: Option<(u64, u64)>,
}

impl Watch {
    /// One poll of the Mac, which answered with what is at work there or not at all.
    /// Returns what to tell the devices, and whether the file has to be written.
    fn step(
        &mut self,
        wall: u64,
        passed: u64,
        answer: Option<AtWork>,
        after: After,
    ) -> (Option<Notice>, bool) {
        let slept = self.looked.is_some_and(|(then, before)| {
            wall.saturating_sub(then) > passed.saturating_sub(before) + SLEPT_MS
        });
        self.looked = Some((wall, passed));
        let Some(work) = answer else {
            return self.silent(wall, passed, slept, after);
        };
        self.heard = Some((wall, work));
        let Some(outage) = self.saved.outage.take() else {
            return (None, false);
        };
        let back = outage
            .told_ms
            .filter(|_| self.saved.on)
            .map(|_| Notice::Back {
                silent_ms: wall.saturating_sub(outage.since_ms),
            });
        (back, true)
    }

    fn silent(
        &mut self,
        wall: u64,
        passed: u64,
        slept: bool,
        after: After,
    ) -> (Option<Notice>, bool) {
        let mut changed = false;
        let heard = self.heard.filter(|_| !slept);
        let outage = self.saved.outage.get_or_insert_with(|| {
            changed = true;
            let (since_ms, work) = heard.unwrap_or((wall, AtWork::default()));
            Outage {
                since_ms,
                work,
                told_ms: None,
            }
        });
        if slept && !changed && outage.told_ms.is_none() {
            outage.since_ms = wall;
            changed = true;
        }
        let limit = outage.work.limit(after);
        let silent_ms = wall.saturating_sub(outage.since_ms);
        // After a start the network may not be up yet, and nobody listened before it.
        let listened = self.heard.is_some() || u128::from(passed) >= after.busy.as_millis();
        if !listened
            || !self.saved.on
            || outage.told_ms.is_some()
            || limit.is_none_or(|limit| u128::from(silent_ms) < limit.as_millis())
        {
            return (None, changed);
        }
        outage.told_ms = Some(wall);
        let work = outage.work;
        (Some(Notice::Down { silent_ms, work }), true)
    }
}

pub(crate) struct Alert {
    path: PathBuf,
    after: After,
    started: Instant,
    watch: Mutex<Watch>,
    /// One writer of the file at a time, in the order of the changes.
    writer: tokio::sync::Mutex<()>,
}

impl Alert {
    pub fn load(config: &Config) -> Self {
        let path = config.state_dir.join(FILE);
        // Only a paired server ever writes it. What cannot be read counts as not there.
        let saved = (config.host == HostKind::Server && config.peer.is_some())
            .then(|| fs::read(&path).ok())
            .flatten()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        Self {
            path,
            after: config.peer_alert,
            started: Instant::now(),
            watch: Mutex::new(Watch {
                saved,
                ..Default::default()
            }),
            writer: Default::default(),
        }
    }

    /// Changes what is remembered and writes it, if it is another than before.
    async fn change<T>(&self, change: impl FnOnce(&mut Watch) -> (T, bool)) -> (T, io::Result<()>) {
        let _writer = self.writer.lock().await;
        let (result, saved) = {
            let mut watch = lock(&self.watch);
            let (result, changed) = change(&mut watch);
            (result, changed.then(|| watch.saved.clone()))
        };
        let Some(saved) = saved else {
            return (result, Ok(()));
        };
        let path = self.path.clone();
        let written = tokio::task::spawn_blocking(move || save(&path, &saved)).await;
        (result, written.unwrap_or_else(|e| Err(io::Error::other(e))))
    }
}

fn save(path: &Path, saved: &Saved) -> io::Result<()> {
    write_private(path, &serde_json::to_vec(saved)?)
}

/// The same hosts for which `GET /api/host` offers Take over.
fn watches(state: &WebState) -> bool {
    let config = &state.config;
    config.host == HostKind::Server
        && config.take_over
        && config.peer.is_some()
        && config.role_file.is_some()
        && state.active() == HostKind::Mac
        && state.role.as_ref().is_none_or(|r| r.phase == Phase::Active)
}

/// After each poll of the peer. `answer` is none if no valid answer came, else what the
/// Mac said is at work there.
pub(crate) async fn observe(state: &Web, answer: Option<Option<AtWork>>) {
    let alert = &state.peer.alert;
    if !watches(state) {
        // An active host never tells. After a Take over an old outage must not come back
        // either, as "The Mac is back", once this server is on standby again.
        let forget = |watch: &mut Watch| ((), watch.saved.outage.take().is_some());
        if let ((), Err(e)) = alert.change(forget).await {
            tracing::warn!("cannot save {FILE}: {e}");
        }
        return;
    }
    let (wall, passed) = (now_ms(), alert.started.elapsed().as_millis() as u64);
    let answer = answer.map(Option::unwrap_or_default);
    let step = |watch: &mut Watch| watch.step(wall, passed, answer, alert.after);
    let (notice, written) = alert.change(step).await;
    // The devices hear it all the same: better twice after a restart than never.
    if let Err(e) = written {
        tracing::warn!("cannot save {FILE}: {e}");
    }
    let Some(notice) = notice else { return };
    let message = match notice {
        Notice::Back { silent_ms } => back(silent_ms),
        Notice::Down { silent_ms, work } => {
            let path = state
                .config
                .role_file
                .as_ref()
                .map(|p| p.with_file_name("status.json"));
            let status = blocking(move || path.and_then(|p| read_json::<Value>(&p).ok().flatten()));
            let status = status.await.ok().flatten().unwrap_or_default();
            down(silent_ms, work, &copies(&status, wall))
        }
    };
    tracing::info!("{}", message["title"].as_str().unwrap_or_default());
    push::tell(state, message);
}

/// What `crates/ui/assets/sw.js` shows. Without a chat, a tap opens the page itself, which
/// on this host is the one with Take over.
fn down(silent_ms: u64, work: AtWork, copies: &str) -> Value {
    let during = work.words().map(|words| format!(", while {words}"));
    json!({
        "title": "The Mac does not answer",
        "body": format!("No answer for {}{}. {copies}", span(silent_ms), during.unwrap_or_default()),
    })
}

fn back(silent_ms: u64) -> Value {
    json!({
        "title": "The Mac is back",
        "body": format!("It answers again, after {}.", span(silent_ms)),
    })
}

/// How old the copies are, from the `status.json` that the standby page shows too.
fn copies(status: &Value, now: u64) -> String {
    let parts = status["parts"].as_object();
    let good = |part: &Value| {
        let at = &part["good_at"];
        at.as_str()
            .and_then(parse_timestamp)
            .or_else(|| at.as_u64())
    };
    let times: Vec<_> = parts
        .into_iter()
        .flatten()
        .map(|(_, part)| good(part))
        .collect();
    let Some(newest) = times.iter().flatten().max() else {
        return "There is no good copy yet.".into();
    };
    // Each part keeps the time of its own last good version.
    let behind = times.iter().filter(|at| **at != Some(*newest)).count();
    let age = span(now.saturating_sub(*newest));
    match behind {
        0 => format!("The last good copy is {age} old."),
        1 => format!("The last good copy is {age} old, and 1 part of it is older or missing."),
        n => format!("The last good copy is {age} old, and {n} parts of it are older or missing."),
    }
}

fn number(count: u64, name: &str) -> String {
    format!("{count} {name}{}", if count == 1 { "" } else { "s" })
}

fn span(ms: u64) -> String {
    let seconds = ms / 1000;
    match seconds {
        0..90 => number(seconds, "second"),
        90..5400 => number(seconds / 60, "minute"),
        5400..172_800 => number(seconds / 3600, "hour"),
        _ => number(seconds / 86_400, "day"),
    }
}

/// For `GET /api/host`: the switch, the two waits, and what the Mac last said it was doing.
pub(crate) fn describe(state: &WebState) -> Option<Value> {
    if !watches(state) {
        return None;
    }
    let alert = &state.peer.alert;
    let watch = lock(&alert.watch);
    let was = watch.heard.and_then(|(_, work)| work.words());
    Some(json!({
        "on": watch.saved.on,
        "busy_ms": alert.after.busy.as_millis() as u64,
        "idle_ms": alert.after.idle.as_millis() as u64,
        "was": was,
    }))
}

#[derive(Deserialize)]
pub(crate) struct Choice {
    on: bool,
}

/// `PUT /api/host/alert`
pub(crate) async fn set(
    State(state): State<Web>,
    Json(Choice { on }): Json<Choice>,
) -> Reply<Value> {
    if !watches(&state) {
        // Not 409, for which the page has words of its own.
        return Err(ApiFailure(
            StatusCode::BAD_REQUEST,
            "Only a server on standby with Take over switched on watches the Mac.".into(),
        ));
    }
    let choose = |watch: &mut Watch| {
        let changed = watch.saved.on != on;
        watch.saved.on = on;
        ((), changed)
    };
    state.peer.alert.change(choose).await.1.map_err(|e| {
        tracing::error!("cannot save {FILE}: {e}");
        ApiFailure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The choice cannot be saved".into(),
        )
    })?;
    Ok(Json(json!({ "on": on })))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: u64 = 60_000;
    const AFTER: After = After {
        busy: BUSY,
        idle: IDLE,
    };
    const CHATS: AtWork = AtWork {
        chats: 2,
        steps: 0,
        terminals: 0,
        awake: false,
    };
    const AWAKE: AtWork = AtWork {
        chats: 0,
        steps: 0,
        terminals: 0,
        awake: true,
    };

    /// Polls every 5 seconds from `from` to `to`, with the clock and the time here in step.
    fn silence(watch: &mut Watch, from: u64, to: u64) -> Vec<(u64, Notice)> {
        let mut told = Vec::new();
        for at in (from..=to).step_by(5000) {
            if let (Some(notice), changed) = watch.step(at, at, None, AFTER) {
                assert!(changed, "a notice that is not saved would come twice");
                told.push((at, notice));
            }
        }
        told
    }

    #[test]
    fn a_busy_mac_is_missed_after_three_minutes_and_only_once() {
        let mut watch = Watch::default();
        assert_eq!(watch.step(0, 0, Some(CHATS), AFTER), (None, false));
        let told = silence(&mut watch, 5000, 2 * 60 * MINUTE);
        let down = Notice::Down {
            silent_ms: 3 * MINUTE,
            work: CHATS,
        };
        assert_eq!(told, [(3 * MINUTE, down)]);
        assert_eq!(
            watch.saved.outage.as_ref().unwrap().told_ms,
            Some(3 * MINUTE)
        );
    }

    #[test]
    fn an_idle_mac_is_missed_after_half_an_hour_if_it_was_kept_awake() {
        let mut watch = Watch::default();
        watch.step(0, 0, Some(AWAKE), AFTER);
        assert!(silence(&mut watch, 5000, 30 * MINUTE - 5000).is_empty());
        let told = silence(&mut watch, 30 * MINUTE, 40 * MINUTE);
        let down = Notice::Down {
            silent_ms: 30 * MINUTE,
            work: AWAKE,
        };
        assert_eq!(told, [(30 * MINUTE, down)]);
    }

    #[test]
    fn an_idle_mac_that_may_sleep_is_never_missed() {
        let mut watch = Watch::default();
        watch.step(0, 0, Some(AtWork::default()), AFTER);
        assert!(silence(&mut watch, 5000, 12 * 60 * MINUTE).is_empty());
        // In the morning it is back without a word, also if it woke for a moment at night.
        let at = 12 * 60 * MINUTE + 5000;
        let back = watch.step(at, at, Some(AtWork::default()), AFTER);
        assert_eq!(back, (None, true));
    }

    #[test]
    fn each_outage_is_told_once_and_its_end_once() {
        let mut watch = Watch::default();
        watch.step(0, 0, Some(CHATS), AFTER);
        assert_eq!(silence(&mut watch, 5000, 10 * MINUTE).len(), 1);
        let back = Notice::Back {
            silent_ms: 11 * MINUTE,
        };
        let at = 11 * MINUTE;
        assert_eq!(watch.step(at, at, Some(CHATS), AFTER), (Some(back), true));
        assert_eq!(watch.saved.outage, None);
        assert_eq!(
            watch.step(at + 5000, at + 5000, Some(CHATS), AFTER),
            (None, false)
        );
        // The next outage counts from its own last answer.
        let told = silence(&mut watch, at + 10_000, at + 10 * MINUTE);
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].0, at + 5000 + 3 * MINUTE);
    }

    #[test]
    fn a_short_silence_is_no_news_at_either_end() {
        let mut watch = Watch::default();
        watch.step(0, 0, Some(CHATS), AFTER);
        assert!(silence(&mut watch, 5000, 2 * MINUTE).is_empty());
        let at = 2 * MINUTE + 5000;
        assert_eq!(watch.step(at, at, Some(CHATS), AFTER), (None, true));
        assert_eq!(watch.saved, Saved::default());
    }

    #[test]
    fn switched_off_says_nothing_and_on_again_tells_what_is_still_true() {
        let mut watch = Watch::default();
        watch.saved.on = false;
        watch.step(0, 0, Some(CHATS), AFTER);
        assert!(silence(&mut watch, 5000, 10 * MINUTE).is_empty());
        watch.saved.on = true;
        let at = 10 * MINUTE + 5000;
        let told = silence(&mut watch, at, at);
        assert!(matches!(told[0].1, Notice::Down { silent_ms, .. } if silent_ms == at));
        // Told, then switched off: its end is no news either.
        watch.saved.on = false;
        assert_eq!(
            watch.step(at + 5000, at + 5000, Some(CHATS), AFTER),
            (None, true)
        );
    }

    #[test]
    fn a_restart_neither_repeats_an_outage_nor_forgets_it() {
        let mut watch = Watch::default();
        watch.step(0, 0, Some(CHATS), AFTER);
        assert!(silence(&mut watch, 5000, MINUTE).is_empty());
        let file = serde_json::to_string(&watch.saved).unwrap();
        // The new daemon has heard nothing itself, and its own time begins at zero.
        let restart = |file: &str| Watch {
            saved: serde_json::from_str(file).unwrap(),
            ..Default::default()
        };
        let mut watch = restart(&file);
        assert_eq!(watch.step(2 * MINUTE, 0, None, AFTER), (None, false));
        // It was not there for a while, and its network may need a moment too.
        let quiet = watch.step(4 * MINUTE, 2 * MINUTE, None, AFTER);
        assert_eq!(quiet, (None, false));
        let (told, changed) = watch.step(5 * MINUTE, 3 * MINUTE, None, AFTER);
        let down = Notice::Down {
            silent_ms: 5 * MINUTE,
            work: CHATS,
        };
        assert_eq!((told, changed), (Some(down), true));
        let mut watch = restart(&serde_json::to_string(&watch.saved).unwrap());
        assert_eq!(watch.step(6 * MINUTE, 0, None, AFTER), (None, false));
        let back = Notice::Back {
            silent_ms: 7 * MINUTE,
        };
        assert_eq!(
            watch.step(7 * MINUTE, MINUTE, Some(CHATS), AFTER),
            (Some(back), true)
        );
    }

    #[test]
    fn silence_from_the_start_is_the_silence_of_an_idle_mac() {
        let mut watch = Watch::default();
        assert_eq!(watch.step(MINUTE, 0, None, AFTER), (None, true));
        assert_eq!(watch.saved.outage.as_ref().unwrap().since_ms, MINUTE);
        assert!(silence(&mut watch, MINUTE + 5000, 60 * MINUTE).is_empty());
    }

    #[test]
    fn a_server_that_slept_does_not_count_its_own_sleep() {
        let mut watch = Watch::default();
        watch.step(0, 0, Some(CHATS), AFTER);
        // An hour on the clock, five seconds here: nothing is known about that hour.
        let hour = 60 * MINUTE;
        assert_eq!(watch.step(hour, 5000, None, AFTER), (None, true));
        assert_eq!(watch.saved.outage.as_ref().unwrap().since_ms, hour);
        assert_eq!(
            watch.step(hour + 5000, 10_000, Some(CHATS), AFTER),
            (None, true)
        );
        // The same in the middle of an outage that nobody has heard of yet.
        assert_eq!(watch.step(hour + 10_000, 15_000, None, AFTER), (None, true));
        assert_eq!(watch.step(3 * hour, 20_000, None, AFTER), (None, true));
        assert_eq!(watch.saved.outage.as_ref().unwrap().since_ms, 3 * hour);
    }

    #[test]
    fn an_answer_without_the_count_reads_as_idle() {
        let old: AtWork = serde_json::from_str("{}").unwrap();
        assert!(!old.is_busy());
        let saved: Saved = serde_json::from_str(r#"{"outage":{"since_ms":7}}"#).unwrap();
        assert!(saved.on && !saved.outage.unwrap().work.is_busy());
        let off: Saved = serde_json::from_str(r#"{"on":false}"#).unwrap();
        assert_eq!(serde_json::to_string(&off).unwrap(), r#"{"on":false}"#);
    }

    #[test]
    fn the_words_say_how_long_what_ran_and_how_old_the_copies_are() {
        let work = |chats, steps, terminals| AtWork {
            chats,
            steps,
            terminals,
            awake: false,
        };
        assert_eq!(work(0, 0, 0).words(), None);
        assert_eq!(work(1, 0, 0).words().unwrap(), "1 chat was running");
        assert_eq!(work(2, 0, 0).words().unwrap(), "2 chats were running");
        assert_eq!(
            work(2, 1, 3).words().unwrap(),
            "2 chats, 1 Brain step and 3 terminals were running"
        );
        assert_eq!(work(0, 0, 1).words().unwrap(), "1 terminal was running");

        let now = parse_timestamp("2027-01-02T03:10:00Z").unwrap();
        let status = json!({"parts": {
            "claude": {"ok": true, "good_at": "2027-01-02T03:06:00Z"},
            "codex": {"ok": true, "good_at": "2027-01-02T03:06:00Z"},
        }});
        let message = down(185_000, work(2, 0, 0), &copies(&status, now));
        assert_eq!(message["title"], "The Mac does not answer");
        assert_eq!(
            message["body"],
            "No answer for 3 minutes, while 2 chats were running. The last good copy is 4 minutes old."
        );
        assert!(message.get("session_id").is_none());
        let idle = down(30 * MINUTE, work(0, 0, 0), &copies(&Value::Null, now));
        assert_eq!(
            idle["body"],
            "No answer for 30 minutes. There is no good copy yet."
        );

        let status = json!({"parts": {
            "claude": {"ok": true, "good_at": "2027-01-02T03:06:00Z"},
            "codex": {"ok": false, "good_at": "2027-01-01T03:06:00Z"},
            "Developer/app": {"ok": false, "good_at": null},
        }});
        assert_eq!(
            copies(&status, now),
            "The last good copy is 4 minutes old, and 2 parts of it are older or missing."
        );
        assert_eq!(back(45_000)["body"], "It answers again, after 45 seconds.");
        assert_eq!(span(2 * 3_600_000), "2 hours");
        assert_eq!(span(3 * 86_400_000), "3 days");
        assert_eq!(span(90_000), "1 minute");
    }

    #[test]
    fn the_waits_can_be_shortened() {
        assert_eq!(After::parse(None), Ok(AFTER));
        let short = After::parse(Some("0.05, 1")).unwrap();
        assert_eq!(
            (short.busy, short.idle),
            (Duration::from_secs(3), Duration::from_secs(60))
        );
        for bad in ["3", "30,3", "-1,3", "a,b", "3,30,300", "3,1e9", "NaN,3"] {
            assert!(After::parse(Some(bad)).is_err(), "{bad}");
        }
    }
}
