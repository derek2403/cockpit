//! Which chats have ended a run that nobody has looked at yet. Kept here, so that a device
//! that was asleep finds out, and all of them forget it once the user has opened the
//! chat on one. That it is on some screen when the run ends does not count.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use protocol::{DashboardEvent, RunFlag};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::state::{Shared, lock, now_ms, read_private, write_private};

/// The oldest go first; chats that were deleted keep theirs.
const MAX_FLAGS: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Raised {
    flag: RunFlag,
    at_ms: u64,
}

pub struct FlagStore {
    path: PathBuf,
    flags: Mutex<HashMap<String, Raised>>,
    writer: Mutex<()>,
}

impl FlagStore {
    pub fn load(state_dir: &Path) -> Self {
        let path = state_dir.join("flags.json");
        Self {
            flags: Mutex::new(read_private(&path)),
            path,
            writer: Mutex::default(),
        }
    }

    pub fn get(&self, id: Uuid) -> Option<RunFlag> {
        Some(lock(&self.flags).get(&id.to_string())?.flag)
    }

    fn raise(&self, id: String, flag: RunFlag) {
        let mut flags = lock(&self.flags);
        let at_ms = now_ms();
        flags.insert(id, Raised { flag, at_ms });
        while flags.len() > MAX_FLAGS {
            let oldest = flags.iter().min_by_key(|(_, raised)| raised.at_ms);
            let Some(oldest) = oldest.map(|(id, _)| id.clone()) else {
                break;
            };
            flags.remove(&oldest);
        }
    }

    /// Returns whether there was one.
    fn take_down(&self, id: &str) -> bool {
        lock(&self.flags).remove(id).is_some()
    }

    /// Blocking.
    fn persist(&self) -> std::io::Result<()> {
        let _writer = lock(&self.writer);
        let flags = lock(&self.flags).clone();
        write_private(&self.path, &serde_json::to_vec(&flags)?)
    }
}

fn persist(state: &Shared) {
    let shared = Arc::clone(state);
    state.tasks.spawn_blocking(move || {
        if let Err(e) = shared.flags.persist() {
            shared.save_failed();
            tracing::warn!("cannot save {}: {e}", shared.flags.path.display());
        }
    });
}

/// Call before announcing the end of a run that the user has not stopped.
pub fn raise(state: &Shared, id: Uuid, is_error: bool) {
    let flag = if is_error {
        RunFlag::Failed
    } else {
        RunFlag::Finished
    };
    state.flags.raise(id.to_string(), flag);
    persist(state);
}

/// The user has opened the chat.
pub fn seen(state: &Shared, id: Uuid) {
    if state.flags.take_down(&id.to_string()) {
        persist(state);
        state.notify(DashboardEvent::FoldersChanged);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_wait_until_somebody_looks() {
        let dir = tempfile::tempdir().unwrap();
        let store = FlagStore::load(dir.path());
        let id = Uuid::from_u128(1);
        let name = id.to_string();
        assert!(!store.take_down(&name));
        store.raise(name.clone(), RunFlag::Finished);
        store.raise(name.clone(), RunFlag::Failed);
        store.persist().unwrap();

        let store = FlagStore::load(dir.path());
        assert_eq!(store.get(id), Some(RunFlag::Failed));
        assert!(store.take_down(&name) && !store.take_down(&name));
        assert_eq!(store.get(id), None);
    }

    #[test]
    fn the_number_of_flags_is_limited() {
        let dir = tempfile::tempdir().unwrap();
        let store = FlagStore::load(dir.path());
        for n in 0..MAX_FLAGS + 5 {
            store.raise(n.to_string(), RunFlag::Finished);
        }
        assert_eq!(lock(&store.flags).len(), MAX_FLAGS);
    }
}
