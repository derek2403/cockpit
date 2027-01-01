//! Deleting what was measured. A request names nothing but ids of the last measurement, and
//! each folder is opened and recognised anew before anything in it goes.

use std::{
    collections::HashSet,
    fs,
    os::unix::fs::MetadataExt,
    time::{Duration, Instant},
};

use protocol::{NotCleared, StorageKind};

use super::{
    Item, Scan,
    dir::Remover,
    find::{self, Found},
    used::{self, Wanted},
};
use crate::state::AppState;

/// Deleting a large folder takes a while, and what is in use changes meanwhile.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
pub(super) struct Outcome {
    pub freed: u64,
    pub cleared: Vec<String>,
    pub refused: Vec<NotCleared>,
    /// The ids of what is no longer on the list.
    pub gone: Vec<String>,
    /// And of what is still there, but not as large as it was.
    pub smaller: Vec<String>,
}

impl Outcome {
    fn refuse(&mut self, item: &Item, why: &str) {
        self.refused.push(NotCleared {
            id: item.id.clone(),
            label: Some(item.label.clone()),
            why: why.to_owned(),
        });
    }
}

/// Blocking, for as long as deleting takes.
pub(super) fn run(state: &AppState, scan: Option<&Scan>, ids: Vec<String>) -> Outcome {
    let mut outcome = Outcome::default();
    let mut asked = HashSet::new();
    let mut items = Vec::new();
    for id in ids {
        if !asked.insert(id.clone()) {
            continue;
        }
        let known = scan.and_then(|scan| scan.items.iter().find(|item| item.id == id));
        match known {
            Some(item) => items.push(item),
            None => outcome.refused.push(NotCleared {
                id,
                label: None,
                why: "It is not on the list of the last measurement. Measure again.".into(),
            }),
        }
    }
    let home = &state.config.home;
    let Ok(disk) = fs::metadata(home).map(|meta| meta.dev()) else {
        for item in items {
            outcome.refuse(item, "The home folder cannot be read");
        }
        return outcome;
    };
    let wanted: Vec<Wanted> = items
        .iter()
        .map(|item| Wanted {
            kind: item.kind,
            root: &item.path,
        })
        .collect();
    let mut looked: Option<(Instant, Vec<Option<String>>)> = None;
    for (at, item) in items.iter().enumerate() {
        if state.shutdown.is_cancelled() {
            outcome.refuse(item, "cockpit is stopping");
            continue;
        }
        if looked
            .as_ref()
            .is_none_or(|(when, _)| when.elapsed() >= LOOK_AGAIN)
        {
            looked = Some((Instant::now(), used::reasons(state, &wanted)));
        }
        let found = Found {
            kind: item.kind,
            path: item.path.clone(),
        };
        let opened = match find::open(&found, home, disk) {
            Ok(opened) => opened,
            Err(why) => {
                outcome.refuse(item, why);
                outcome.gone.push(item.id.clone());
                continue;
            }
        };
        let in_use = looked.as_ref().and_then(|(_, why)| why[at].as_deref());
        if let Some(why) = in_use {
            outcome.refuse(item, why);
            continue;
        }
        let mut remover = Remover::new(&state.shutdown, disk);
        let mut is_building = false;
        let done = find::parts(item.kind, &opened.root, &mut |dir, name| {
            // A build may have started since the processes were looked at.
            let _held = match item.kind {
                StorageKind::Rust => match dir.child(name).map(|build| build.hold_builds()) {
                    Ok(None) => {
                        is_building = true;
                        return Ok(());
                    }
                    held => held.ok().flatten(),
                },
                _ => None,
            };
            remover.remove(dir, name, 0)
        });
        let is_gone = done.is_ok() && remover.left == 0;
        if is_gone && item.kind == StorageKind::Next {
            // Empty now, and Next.js makes it anew. Only an empty folder goes this way.
            let _ = opened.parent.remove(&opened.name, true);
        }
        tracing::info!("cleared {}: {} bytes", item.label, remover.freed);
        outcome.freed += remover.freed;
        match (done, remover.left) {
            (Ok(()), _) if is_building => {
                outcome.refuse(item, "cargo is building in it");
                outcome.smaller.push(item.id.clone());
            }
            (Ok(()), 0) => {
                outcome.cleared.push(item.id.clone());
                outcome.gone.push(item.id.clone());
            }
            (Ok(()), _) => {
                outcome.refuse(item, "Some of it could not be removed");
                outcome.smaller.push(item.id.clone());
            }
            (Err(_), _) => {
                outcome.refuse(item, "cockpit is stopping");
                outcome.smaller.push(item.id.clone());
            }
        }
    }
    outcome
}
