//! Turns file-system events into dashboard events, without any idle timer.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use protocol::DashboardEvent;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::{
    config::Config,
    folders, live,
    runner::Runner,
    state::{AppState, Shared, lock},
};

const DEBOUNCE: Duration = Duration::from_millis(300);

/// What happened since the last flush.
#[derive(Debug, Default, PartialEq)]
struct Changes {
    any: bool,
    transcripts: HashSet<PathBuf>,
    /// The kernel dropped events, so anything may have changed.
    lost: bool,
}

struct Places {
    projects: PathBuf,
    live: PathBuf,
    root: PathBuf,
}

impl Places {
    fn of(config: &Config) -> Self {
        Self {
            projects: config.projects_dir(),
            live: config.live_sessions_dir(),
            root: config.watch_root.clone(),
        }
    }

    fn targets(&self) -> [(&Path, RecursiveMode); 3] {
        [
            (&self.projects, RecursiveMode::Recursive),
            (&self.live, RecursiveMode::NonRecursive),
            (&self.root, RecursiveMode::NonRecursive),
        ]
    }

    /// The session that a file of the CLI belongs to: its transcript, or one beside it.
    fn session_of(&self, path: &Path) -> Option<Uuid> {
        let inside = path.strip_prefix(&self.projects).ok()?;
        let name = Path::new(inside.components().nth(1)?.as_os_str());
        folders::parse_session_id(name.file_stem()?.to_str()?)
    }

    /// Tells whoever watches a session that its files have changed.
    fn pass_on(&self, event: &notify::Event, runner: &Runner) {
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        let is_live = |path: &PathBuf| path.parent() == Some(&self.live);
        if event.need_rescan() || event.paths.iter().any(is_live) {
            return runner.touch_all();
        }
        for id in event.paths.iter().filter_map(|path| self.session_of(path)) {
            runner.touch(id);
        }
    }

    fn sort(&self, event: &notify::Event, changes: &mut Changes) {
        if event.need_rescan() {
            changes.any = true;
            changes.lost = true;
        }
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        for path in &event.paths {
            if let Ok(inside) = path.strip_prefix(&self.projects) {
                match inside.components().count() {
                    0 | 1 => changes.any = true,
                    2 if folders::session_id_of(path).is_some() => {
                        changes.any = true;
                        changes.transcripts.insert(path.clone());
                    }
                    _ => {}
                }
            } else if path.parent() == Some(&self.live) {
                changes.any |= path.extension().is_some_and(|e| e == "json");
            } else if path.parent() == Some(&self.root) {
                // Log files in there may be written to all the time.
                changes.any |= !path.is_file();
            } else {
                // From an ancestor that stands in for a directory yet to be created.
                changes.any = true;
            }
        }
    }
}

/// Everything `FoldersChanged` speaks for.
#[derive(PartialEq)]
struct Overview {
    folders: Vec<(String, u32, bool, bool, Option<String>)>,
    live: Vec<(i32, String, bool)>,
}

impl Overview {
    fn take(state: &AppState) -> Self {
        Self {
            folders: folders::list(state)
                .into_iter()
                .map(|f| (f.name, f.session_count, f.running, f.trusted, f.git_branch))
                .collect(),
            live: live::list(&state.config.live_sessions_dir(), &state.process_groups())
                .into_iter()
                .map(|s| (s.pid, s.is_busy(), s.session_id))
                .map(|(pid, busy, id)| (pid, id, busy))
                .collect(),
        }
    }
}

/// Watches paths, or the closest existing ancestor of those that do not exist yet.
struct Watches {
    watcher: RecommendedWatcher,
    armed: HashSet<PathBuf>,
    stand_ins: HashSet<PathBuf>,
}

impl Watches {
    /// Returns whether one of the places is watched only from now on.
    fn arm(&mut self, places: &Places) -> bool {
        let mut needed = HashSet::new();
        let mut is_late = false;
        for (path, mode) in places.targets() {
            if self.armed.contains(path) {
                continue;
            }
            // Looks again after watching an ancestor, in case it appeared meanwhile.
            while !path.exists() {
                let Some(ancestor) = path.ancestors().skip(1).find(|p| p.exists()) else {
                    break;
                };
                if !needed.insert(ancestor.to_path_buf()) || self.armed.contains(ancestor) {
                    break;
                }
                if !self.stand_ins.contains(ancestor)
                    && self.watch(ancestor, RecursiveMode::NonRecursive)
                {
                    self.stand_ins.insert(ancestor.to_path_buf());
                }
            }
            if path.exists() && self.watch(path, mode) {
                self.armed.insert(path.to_path_buf());
                is_late = true;
                self.stand_ins.remove(path);
            }
        }
        let (keep, stale) = std::mem::take(&mut self.stand_ins)
            .into_iter()
            .partition(|path| needed.contains(path));
        self.stand_ins = keep;
        for path in stale {
            let _ = self.watcher.unwatch(&path);
        }
        is_late
    }

    fn watch(&mut self, path: &Path, mode: RecursiveMode) -> bool {
        self.watcher
            .watch(path, mode)
            .inspect_err(|e| tracing::warn!("cannot watch {}: {e}", path.display()))
            .is_ok()
    }
}

/// Starts watching; returns once the watches that are possible now are in place.
pub async fn spawn(state: Shared) -> notify::Result<()> {
    let places = Arc::new(Places::of(&state.config));
    let changes = Arc::new(Mutex::new(Changes::default()));
    let wake = Arc::new(Notify::new());

    let watcher = notify::recommended_watcher({
        let (places, changes, wake) = (places.clone(), changes.clone(), wake.clone());
        let state = Arc::clone(&state);
        move |event: notify::Result<notify::Event>| match event {
            Ok(event) => {
                places.pass_on(&event, &state.runner);
                let mut changes = lock(&changes);
                places.sort(&event, &mut changes);
                if changes.any {
                    wake.notify_one();
                }
            }
            Err(e) => tracing::warn!("file watcher: {e}"),
        }
    })?;
    let mut watches = Watches {
        watcher,
        armed: HashSet::new(),
        stand_ins: HashSet::new(),
    };
    let mut overview = None;
    (watches, overview) = refresh(&state, &places, watches, overview, Changes::default()).await?;

    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = state.shutdown.cancelled() => return,
                () = wake.notified() => {}
            }
            tokio::time::sleep(DEBOUNCE).await;
            let batch = std::mem::take(&mut *lock(&changes));
            match refresh(&state, &places, watches, overview, batch).await {
                Ok(next) => (watches, overview) = next,
                Err(e) => {
                    tracing::error!("file watcher stopped: {e}");
                    return;
                }
            }
        }
    });
    Ok(())
}

/// Announces what a batch of changes amounts to. The file work happens off the async
/// threads, which is why the state travels through.
async fn refresh(
    state: &Shared,
    places: &Arc<Places>,
    mut watches: Watches,
    previous: Option<Overview>,
    batch: Changes,
) -> notify::Result<(Watches, Option<Overview>)> {
    let (state, places) = (Arc::clone(state), Arc::clone(places));
    tokio::task::spawn_blocking(move || {
        if watches.arm(&places) {
            // What has been written there before went unnoticed.
            state.runner.touch_all();
        }
        if batch.lost {
            state.notify(DashboardEvent::Lagged);
        }
        for path in batch.transcripts {
            if let Some(folder) = folders::owner_of(&state, &path)
                && let Some(id) = folders::session_id_of(&path)
            {
                state.notify(DashboardEvent::SessionChanged {
                    folder,
                    session_id: id.to_string(),
                });
            }
        }
        state.transcripts.prune();
        let overview = Overview::take(&state);
        if previous.is_some_and(|p| p != overview) {
            state.notify(DashboardEvent::FoldersChanged);
        }
        (watches, Some(overview))
    })
    .await
    .map_err(|e| notify::Error::generic(&e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_sorted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("build.log"), "x").unwrap();
        let places = Places {
            projects: "/c/projects".into(),
            live: "/c/sessions".into(),
            root: root.clone(),
        };
        let sort = |path: PathBuf| {
            let mut changes = Changes::default();
            let event = notify::Event::new(EventKind::Any).add_path(path);
            places.sort(&event, &mut changes);
            (changes.any, changes.transcripts.len())
        };
        let id = "2b1f7c3e-0c5e-4d83-9f0a-6a5b1d1c9e10";
        assert_eq!(sort(format!("/c/projects/-x/{id}.jsonl").into()), (true, 1));
        assert_eq!(
            sort(format!("/c/projects/-x/{id}/subagents/a.jsonl").into()),
            (false, 0)
        );
        assert_eq!(sort("/c/projects/-x/memory.md".into()), (false, 0));
        for (path, is_session) in [
            (format!("/c/projects/-x/{id}.jsonl"), true),
            (format!("/c/projects/-x/{id}/subagents/a.jsonl"), true),
            (format!("/c/projects/-x/{id}"), true),
            (format!("/c/projects/{id}"), false),
            ("/c/projects/-x/memory.md".into(), false),
        ] {
            let found = places.session_of(Path::new(&path));
            assert_eq!(found.is_some(), is_session, "{path}");
        }
        assert_eq!(sort("/c/projects/-x".into()), (true, 0));
        assert_eq!(sort("/c/sessions/12.json".into()), (true, 0));
        assert_eq!(sort("/c/sessions/12.abc.key".into()), (false, 0));
        assert_eq!(sort(root.join("build.log")), (false, 0));
        assert_eq!(sort(root.join("new-repo")), (true, 0));
    }
}
