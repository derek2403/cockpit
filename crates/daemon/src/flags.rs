//! Which chats have ended a run that nobody has looked at yet. Kept here, so that a device
//! that was asleep finds out, and all of them forget it once one has shown the chat.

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
struct Raised {
    flag: RunFlag,
    at_ms: u64,
}

#[derive(Default)]
struct Current {
    flags: HashMap<String, Raised>,
    /// On how many devices a chat is visible right now.
    viewers: HashMap<String, usize>,
}

pub struct FlagStore {
    path: PathBuf,
    current: Mutex<Current>,
    writer: Mutex<()>,
}

impl FlagStore {
    pub fn load(state_dir: &Path) -> Self {
        let path = state_dir.join("flags.json");
        Self {
            current: Mutex::new(Current {
                flags: read_private(&path),
                viewers: HashMap::new(),
            }),
            path,
            writer: Mutex::default(),
        }
    }

    pub fn get(&self, id: Uuid) -> Option<RunFlag> {
        let current = lock(&self.current);
        Some(current.flags.get(&id.to_string())?.flag)
    }

    /// Returns whether the flag was raised: not if somebody is looking.
    fn raise(&self, id: String, flag: RunFlag) -> bool {
        let mut current = lock(&self.current);
        if current.viewers.contains_key(&id) {
            return false;
        }
        let at_ms = now_ms();
        current.flags.insert(id, Raised { flag, at_ms });
        while current.flags.len() > MAX_FLAGS {
            let oldest = current.flags.iter().min_by_key(|(_, raised)| raised.at_ms);
            let Some(oldest) = oldest.map(|(id, _)| id.clone()) else {
                break;
            };
            current.flags.remove(&oldest);
        }
        true
    }

    /// Returns whether that took a flag down.
    fn look(&self, id: &str) -> bool {
        let mut current = lock(&self.current);
        *current.viewers.entry(id.to_owned()).or_default() += 1;
        current.flags.remove(id).is_some()
    }

    fn look_away(&self, id: &str) {
        let viewers = &mut lock(&self.current).viewers;
        if let Some(count) = viewers.get_mut(id) {
            *count -= 1;
            if *count == 0 {
                viewers.remove(id);
            }
        }
    }

    /// Blocking.
    fn persist(&self) {
        let _writer = lock(&self.writer);
        let flags = lock(&self.current).flags.clone();
        let written = serde_json::to_vec(&flags)
            .map_err(Into::into)
            .and_then(|json| write_private(&self.path, &json));
        if let Err(e) = written {
            tracing::warn!("cannot save {}: {e}", self.path.display());
        }
    }
}

fn persist(state: &Shared) {
    let shared = Arc::clone(state);
    state.tasks.spawn_blocking(move || shared.flags.persist());
}

/// Call before announcing the end of a run that the user has not stopped.
pub fn raise(state: &Shared, id: Uuid, is_error: bool) {
    let flag = if is_error {
        RunFlag::Failed
    } else {
        RunFlag::Finished
    };
    if state.flags.raise(id.to_string(), flag) {
        persist(state);
    }
}

/// A device, and the chat that is visible on it.
pub struct Viewer {
    state: Shared,
    chat: Option<String>,
}

impl Viewer {
    pub fn new(state: &Shared) -> Self {
        Self {
            state: Arc::clone(state),
            chat: None,
        }
    }

    pub fn show(&mut self, chat: Option<Uuid>) {
        let chat = chat.map(|id| id.to_string());
        if let Some(chat) = &chat
            && self.state.flags.look(chat)
        {
            persist(&self.state);
            self.state.notify(DashboardEvent::FoldersChanged);
        }
        if let Some(before) = std::mem::replace(&mut self.chat, chat) {
            self.state.flags.look_away(&before);
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.show(None);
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
        // On two devices, one of which goes away.
        assert!(!store.look(&name) && !store.look(&name));
        store.look_away(&name);
        assert!(!store.raise(name.clone(), RunFlag::Finished));
        store.look_away(&name);
        assert!(store.raise(name.clone(), RunFlag::Finished));
        assert!(store.raise(name.clone(), RunFlag::Failed));
        store.persist();

        let store = FlagStore::load(dir.path());
        assert_eq!(store.get(id), Some(RunFlag::Failed));
        assert!(store.look(&name) && !store.look(&name));
        assert_eq!(store.get(id), None);
    }

    #[test]
    fn the_number_of_flags_is_limited() {
        let dir = tempfile::tempdir().unwrap();
        let store = FlagStore::load(dir.path());
        for n in 0..MAX_FLAGS + 5 {
            store.raise(n.to_string(), RunFlag::Finished);
        }
        assert_eq!(lock(&store.current).flags.len(), MAX_FLAGS);
    }
}
