//! What takes the space on the disk: the build folders of projects and what package managers
//! have downloaded. Both can be cleared, as they are made again when needed. And a warning
//! before the disk is full.

mod clear;
mod dir;
mod find;
mod used;

use std::{
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    routing::{get, post},
};
use protocol::{
    ClearStorage, Cleared, DashboardEvent, HostKind, LOW_SPACE_BYTES, LOW_SPACE_MARGIN_BYTES,
    LOW_SPACE_MARGIN_PERCENT, LOW_SPACE_PERCENT, MAX_CLEARED_AT_ONCE, StorageItem, StorageKind,
    StorageStatus, is_low_space,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::{
    push,
    routes::{ApiFailure, Reply, bad_request, blocking, internal},
    state::{AppState, Shared, Web, lock, now_ms, read_private, write_private},
};
use dir::{Budget, Meter, Stopped};

/// How often the free space is looked at. It is one call, and the one thing that the daemon
/// does by the clock while nothing else goes on.
const LOOK_EVERY: Duration = Duration::from_secs(300);
/// Who uses what is not asked of the system again for pages that ask this soon.
const USES_FOR: Duration = Duration::from_secs(5);
/// A measurement ends after this long, or this many files, with what it has.
const MEASURE_LIMIT: Duration = Duration::from_secs(600);
const MAX_ENTRIES: u64 = 30_000_000;

/// A folder that was found and measured.
#[derive(Debug, Clone)]
struct Item {
    id: String,
    kind: StorageKind,
    path: PathBuf,
    label: String,
    size: Option<u64>,
    changed_ms: Option<u64>,
}

/// One measurement. Only what is in the last one can be cleared.
#[derive(Debug)]
struct Scan {
    at_ms: u64,
    items: Vec<Item>,
    problem: Option<String>,
}

/// In the state directory. Each host has a disk of its own, and the copies for the standby
/// server leave out what begins with `push.`.
pub(crate) const FILE: &str = "push.storage.json";

/// What [`FILE`] holds.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub(crate) struct Told {
    /// The devices were told that the disk is nearly full, and it has not recovered since.
    low: bool,
    #[serde(default)]
    at_ms: u64,
}

/// Why the folders of a measurement are in use, as of a moment ago.
struct Uses {
    at: Instant,
    of: Arc<Scan>,
    why: Arc<Vec<Option<String>>>,
}

pub struct Storage {
    file: PathBuf,
    /// Held while the file is written, so memory and file change together.
    told: Mutex<Told>,
    /// As of the last look, to tell the pages when it changes.
    was_low: AtomicBool,
    last: Mutex<Option<Arc<Scan>>>,
    /// The measurement that runs, by its number.
    measuring: Mutex<Option<(u64, CancellationToken)>>,
    started: AtomicU64,
    clearing: AtomicBool,
    uses: Mutex<Option<Uses>>,
}

impl Storage {
    pub fn load(state_dir: &Path) -> Self {
        let file = state_dir.join(FILE);
        Self {
            told: Mutex::new(read_private(&file)),
            file,
            was_low: AtomicBool::new(false),
            last: Mutex::default(),
            measuring: Mutex::default(),
            started: AtomicU64::new(0),
            clearing: AtomicBool::new(false),
            uses: Mutex::default(),
        }
    }

    pub fn is_clearing(&self) -> bool {
        self.clearing.load(Ordering::SeqCst)
    }

    fn is_measuring(&self) -> bool {
        let measuring = lock(&self.measuring);
        measuring
            .as_ref()
            .is_some_and(|(_, cancel)| !cancel.is_cancelled())
    }

    /// Returns whether one ran. Its result is dropped.
    fn stop_measuring(&self) -> bool {
        let measuring = lock(&self.measuring);
        match measuring.as_ref() {
            Some((_, cancel)) if !cancel.is_cancelled() => {
                cancel.cancel();
                true
            }
            _ => false,
        }
    }

    /// Why each folder of the measurement is in use. Blocking.
    fn uses(&self, state: &AppState, scan: &Arc<Scan>) -> Arc<Vec<Option<String>>> {
        let mut uses = lock(&self.uses);
        if let Some(known) = &*uses
            && Arc::ptr_eq(&known.of, scan)
            && known.at.elapsed() < USES_FOR
        {
            return Arc::clone(&known.why);
        }
        let wanted: Vec<_> = scan.items.iter().map(Item::wanted).collect();
        let why = Arc::new(used::reasons(state, &wanted));
        *uses = Some(Uses {
            at: Instant::now(),
            of: Arc::clone(scan),
            why: Arc::clone(&why),
        });
        why
    }

    /// Takes what was cleared off the list, which is otherwise as it was measured.
    fn forget(&self, scan: &Arc<Scan>, outcome: &clear::Outcome) {
        let mut items = scan.items.clone();
        items.retain(|item| !outcome.gone.contains(&item.id));
        for item in &mut items {
            if outcome.smaller.contains(&item.id) {
                (item.size, item.changed_ms) = (None, None);
            }
        }
        let next = Scan {
            at_ms: scan.at_ms,
            items,
            problem: scan.problem.clone(),
        };
        let mut last = lock(&self.last);
        // No measurement ends while something is cleared, so it is still this one.
        if last.as_ref().is_some_and(|last| Arc::ptr_eq(last, scan)) {
            *last = Some(Arc::new(next));
        }
    }
}

impl Item {
    fn wanted(&self) -> used::Wanted<'_> {
        used::Wanted {
            kind: self.kind,
            root: &self.path,
        }
    }
}

/// The same for the same folder, so that a choice on a page outlives a new measurement.
/// It stands for nothing by itself: the path is the one that the measurement has found.
fn id_of(kind: StorageKind, path: &Path) -> String {
    let mut hash = Sha256::new();
    hash.update(kind.name());
    hash.update([0]);
    hash.update(path.as_os_str().as_bytes());
    let hash = hash.finalize();
    hash[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}

fn label(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(inside) => format!("~/{}", inside.display()),
        Err(_) => path.display().to_string(),
    }
}

/// An amount of storage in thousands, as disks are sold.
fn amount(bytes: u64) -> String {
    const GB: u64 = 1_000_000_000;
    match bytes {
        b if b >= 10 * GB => format!("{} GB", b / GB),
        b if b >= GB => format!("{}.{} GB", b / GB, b % GB / (GB / 10)),
        b => format!("{} MB", b / 1_000_000),
    }
}

// ---------------------------------------------------------------- Low space

/// Enough is free again for a later shortage to be news.
fn has_recovered(free: u64, total: u64) -> bool {
    let share = u128::from(LOW_SPACE_PERCENT + LOW_SPACE_MARGIN_PERCENT);
    free >= LOW_SPACE_BYTES + LOW_SPACE_MARGIN_BYTES
        && u128::from(free) * 100 >= u128::from(total) * share
}

/// What `crates/ui/assets/sw.js` shows.
fn notice(host: HostKind, free: u64) -> Value {
    let (yours, page) = match host {
        HostKind::Mac => ("Your Mac", "Mac"),
        HostKind::Server => ("Your server", "Server"),
    };
    json!({
        "title": format!("{yours} is almost full: {} free", amount(free)),
        "body": format!("Build files and downloads can be cleared on the {page} page of cockpit."),
    })
}

/// Looks at the free space. Tells the devices once when it gets low, and not again until it
/// has recovered, and the pages whenever low or not has changed. Blocking.
fn look(state: &Shared) -> Option<(u64, u64)> {
    let (free, total) = (state.config.disk)(&state.config.home)?;
    let storage = &state.storage;
    let low = is_low_space(free, total);
    let is_news = {
        let mut told = lock(&storage.told);
        let next = match (told.low, low) {
            (false, true) => Some(true),
            (true, false) if has_recovered(free, total) => Some(false),
            _ => None,
        };
        if let Some(low) = next {
            *told = Told {
                low,
                at_ms: now_ms(),
            };
            // A full disk may not take it. Then a restart tells it once more.
            let saved = serde_json::to_vec(&*told).map_err(io::Error::from);
            if let Err(e) = saved.and_then(|json| write_private(&storage.file, &json)) {
                tracing::warn!("cannot save {}: {e}", storage.file.display());
            }
        }
        next == Some(true)
    };
    if is_news {
        tracing::warn!("the disk is almost full: {} free", amount(free));
        push::tell(&Web::Active(state.clone()), notice(state.config.host, free));
    }
    if storage.was_low.swap(low, Ordering::AcqRel) != low {
        state.notify(DashboardEvent::StorageChanged);
    }
    Some((free, total))
}

/// Looks at the free space now and then, until the daemon stops.
pub async fn watch(state: Shared) {
    let mut shown = None;
    loop {
        let shared = state.clone();
        let Ok(disk) = blocking(move || look(&shared)).await else {
            return;
        };
        let low = disk.filter(|&(free, total)| is_low_space(free, total));
        let low = low.map(|(free, _)| amount(free));
        // The button on every page says how little is left. Only the clock tells this, as a
        // page that is told asks, and would be told again.
        if low.is_some() && shown.is_some() && low != shown {
            state.notify(DashboardEvent::StorageChanged);
        }
        shown = low;
        tokio::select! {
            () = state.shutdown.cancelled() => return,
            () = tokio::time::sleep(LOOK_EVERY) => {}
        }
    }
}

// ---------------------------------------------------------------- Measuring

/// The thread that measures gives way to everything else.
#[cfg(target_os = "macos")]
fn give_way() {
    /// `QOS_CLASS_UTILITY` of `sys/qos.h`: for long work that somebody waits for. The system
    /// also slows its reads down when others read.
    const UTILITY: u32 = 0x11;
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
    }
    // SAFETY: only changes how the calling thread is scheduled.
    unsafe { pthread_set_qos_class_self_np(UTILITY, 0) };
}

#[cfg(target_os = "linux")]
fn give_way() {
    // SAFETY: only changes how the calling thread is scheduled: on Linux a thread has a
    // niceness of its own, and 0 names the caller.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
}

/// Finds and measures everything. `None` if it was told to stop. Blocking, for minutes.
fn measure(state: &AppState, cancel: &CancellationToken) -> Option<Scan> {
    let home = &state.config.home;
    let disk = fs::metadata(home).ok()?.dev();
    let started = Instant::now();
    let mut budget = Budget::new(cancel, MEASURE_LIMIT, MAX_ENTRIES);
    let mut roots = state.opened.paths();
    roots.push(state.config.watch_root.clone());
    let (mut found, is_whole) = find::build_folders(home, roots, disk, &mut budget).ok()?;
    found.extend(find::caches(home));
    let mut items = Vec::new();
    for found in found {
        let Ok(opened) = find::open(&found, home, disk) else {
            continue;
        };
        if !find::has_parts(found.kind, &opened.root) {
            continue;
        }
        let mut meter = Meter::new(&mut budget, disk);
        let measured = find::parts(found.kind, &opened.root, &mut |dir, name| {
            meter.add(dir, name, 0)
        });
        let (size, changed_ms) = match measured {
            Ok(()) => (
                Some(meter.bytes),
                Some(meter.changed_ms).filter(|&at| at > 0),
            ),
            Err(Stopped::Cancelled) => return None,
            Err(Stopped::TooMuch) => (None, None),
        };
        items.push(Item {
            id: id_of(found.kind, &found.path),
            kind: found.kind,
            label: label(&found.path, home),
            path: found.path,
            size,
            changed_ms,
        });
    }
    // The largest first, and what was not measured last.
    items.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.label.cmp(&b.label)));
    let is_whole = is_whole && items.iter().all(|item| item.size.is_some());
    tracing::info!(
        "measured {} folders in {:.1?}",
        items.len(),
        started.elapsed()
    );
    Some(Scan {
        at_ms: now_ms(),
        items,
        problem: (!is_whole)
            .then(|| "There was too much to look at and measure all of it.".to_owned()),
    })
}

/// Starts a measurement on a thread of its own, unless one runs.
fn start(state: &Shared) -> Result<(), ApiFailure> {
    let storage = &state.storage;
    let cancel = state.shutdown.child_token();
    let stop = cancel.clone();
    let number = {
        let mut measuring = lock(&storage.measuring);
        // Looked at under the lock: whoever clears sets its flag first and then stops what
        // is here, so that none goes on beside it.
        if storage.is_clearing()
            || state.shutdown.is_cancelled()
            || measuring
                .as_ref()
                .is_some_and(|(_, running)| !running.is_cancelled())
        {
            return Ok(());
        }
        let number = storage.started.fetch_add(1, Ordering::AcqRel) + 1;
        *measuring = Some((number, cancel.clone()));
        number
    };
    let end = move |state: &Shared, scan: Option<Scan>| {
        let mut measuring = lock(&state.storage.measuring);
        // In one step with its end, as it can be stopped until then.
        if let Some(scan) = scan.filter(|_| !cancel.is_cancelled()) {
            *lock(&state.storage.last) = Some(Arc::new(scan));
        }
        // One that was stopped may have made room for the next already.
        if measuring.as_ref().is_some_and(|(n, _)| *n == number) {
            *measuring = None;
        }
    };
    let (done, result) = tokio::sync::oneshot::channel();
    let shared = state.clone();
    let thread = std::thread::Builder::new().name("storage".into());
    let spawned = thread.spawn(move || {
        give_way();
        let _ = done.send(measure(&shared, &stop));
    });
    if let Err(e) = spawned {
        tracing::error!("cannot start measuring: {e}");
        end(state, None);
        return Err(internal());
    }
    let shared = state.clone();
    // The thread ends soon after the daemon is told to stop, which waits for this.
    state.tasks.spawn(async move {
        let scan = result.await.ok().flatten();
        end(&shared, scan);
        shared.notify(DashboardEvent::StorageChanged);
    });
    state.notify(DashboardEvent::StorageChanged);
    Ok(())
}

// ---------------------------------------------------------------- Requests

/// Blocking.
fn describe(state: &Shared) -> StorageStatus {
    let disk = look(state);
    let storage = &state.storage;
    let mut status = StorageStatus {
        free: disk.map(|(free, _)| free),
        total: disk.map(|(_, total)| total),
        low: disk.is_some_and(|(free, total)| is_low_space(free, total)),
        measuring: storage.is_measuring(),
        clearing: storage.is_clearing(),
        ..StorageStatus::default()
    };
    let Some(scan) = lock(&storage.last).clone() else {
        return status;
    };
    status.measured_ms = Some(scan.at_ms);
    status.age_ms = Some(now_ms().saturating_sub(scan.at_ms));
    status.problem.clone_from(&scan.problem);
    let why = storage.uses(state, &scan);
    for (item, in_use) in scan.items.iter().zip(why.iter()) {
        let shown = StorageItem {
            id: item.id.clone(),
            kind: item.kind,
            label: item.label.clone(),
            size: item.size,
            changed_ms: item.changed_ms,
            in_use: in_use.clone(),
        };
        match item.kind.is_build() {
            true => status.build.push(shown),
            false => status.caches.push(shown),
        }
    }
    status
}

/// `GET /api/storage`
async fn status(State(state): State<Shared>) -> Reply<StorageStatus> {
    blocking(move || describe(&state)).await.map(Json)
}

/// `POST /api/storage/measure`
async fn measure_now(State(state): State<Shared>) -> Reply<StorageStatus> {
    start(&state)?;
    blocking(move || describe(&state)).await.map(Json)
}

/// Lets go of the flag however the work ends.
struct Busy<'a>(&'a AtomicBool);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// `POST /api/storage/clear`
async fn clear_some(
    State(state): State<Shared>,
    body: Result<Json<ClearStorage>, JsonRejection>,
) -> Reply<Cleared> {
    let Json(ClearStorage { ids }) = body.map_err(|e| ApiFailure(e.status(), e.body_text()))?;
    if ids.len() > MAX_CLEARED_AT_ONCE {
        return Err(bad_request("That is too much to clear at once."));
    }
    if state.storage.clearing.swap(true, Ordering::SeqCst) {
        return Err(ApiFailure(
            StatusCode::CONFLICT,
            "Something is being cleared already.".into(),
        ));
    }
    // What a measurement counts now is about to go.
    let was_measuring = state.storage.stop_measuring();
    state.notify(DashboardEvent::StorageChanged);
    let shared = state.clone();
    // All of it is done there, as the page may be gone before the answer.
    let work = state.tasks.spawn_blocking(move || {
        let storage = &shared.storage;
        let busy = Busy(&storage.clearing);
        let scan = lock(&storage.last).clone();
        let outcome = clear::run(&shared, scan.as_deref(), ids);
        if let Some(scan) = &scan {
            storage.forget(scan, &outcome);
        }
        drop(busy);
        if was_measuring {
            let _ = start(&shared);
        }
        let status = describe(&shared);
        shared.notify(DashboardEvent::StorageChanged);
        Cleared {
            freed: outcome.freed,
            cleared: outcome.cleared,
            refused: outcome.refused,
            status,
        }
    });
    work.await.map(Json).map_err(|_| internal())
}

pub fn router() -> Router<Shared> {
    Router::new()
        .route("/api/storage", get(status))
        .route("/api/storage/measure", post(measure_now))
        .route("/api/storage/clear", post(clear_some))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_the_same_for_the_same_folder() {
        let one = id_of(StorageKind::Rust, Path::new("/home/me/app/target"));
        assert_eq!(one.len(), 16);
        assert_eq!(
            one,
            id_of(StorageKind::Rust, Path::new("/home/me/app/target"))
        );
        assert_ne!(
            one,
            id_of(StorageKind::Next, Path::new("/home/me/app/target"))
        );
        assert_ne!(
            one,
            id_of(StorageKind::Rust, Path::new("/home/me/app/targe"))
        );
    }

    #[test]
    fn words_for_places_and_amounts() {
        let home = Path::new("/home/me");
        assert_eq!(
            label(Path::new("/home/me/app/target"), home),
            "~/app/target"
        );
        assert_eq!(
            label(Path::new("/home/men/target"), home),
            "/home/men/target"
        );
        assert_eq!(amount(14_900_000_000), "14 GB");
        assert_eq!(amount(9_960_000_000), "9.9 GB");
        assert_eq!(amount(1_000_000_000), "1.0 GB");
        assert_eq!(amount(999_999_999), "999 MB");
        let mac = notice(HostKind::Mac, 14_200_000_000);
        assert_eq!(mac["title"], "Your Mac is almost full: 14 GB free");
        let server = notice(HostKind::Server, 800_000_000);
        assert_eq!(server["title"], "Your server is almost full: 800 MB free");
        assert!(server["body"].as_str().unwrap().contains("Server page"));
    }

    #[test]
    fn recovering_takes_more_than_not_being_low() {
        let gb = 1_000_000_000;
        // A large disk: the share counts.
        assert!(!is_low_space(100 * gb, 1_000 * gb) && !has_recovered(100 * gb, 1_000 * gb));
        assert!(!has_recovered(119 * gb, 1_000 * gb) && has_recovered(120 * gb, 1_000 * gb));
        // A small one: the amount counts.
        assert!(!is_low_space(15 * gb, 100 * gb) && !has_recovered(19 * gb, 100 * gb));
        assert!(has_recovered(20 * gb, 100 * gb));
    }
}
