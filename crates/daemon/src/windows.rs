//! How large the context window of each model is, as the CLI reported it after a run.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use crate::state::{lock, write_private};

pub struct WindowStore {
    path: PathBuf,
    known: Mutex<BTreeMap<String, u64>>,
    writer: Mutex<()>,
}

/// The name in messages, without the variant that `claude-opus-5-6[1m]` asks for.
pub fn base_name(model: &str) -> &str {
    model.split_once('[').map_or(model, |(base, _)| base)
}

impl WindowStore {
    pub fn load(state_dir: &Path) -> Self {
        let path = state_dir.join("windows.json");
        let known = match fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw).unwrap_or_else(|e| {
                tracing::warn!("ignoring {}: {e}", path.display());
                BTreeMap::new()
            }),
            Err(_) => BTreeMap::new(),
        };
        Self {
            path,
            known: Mutex::new(known),
            writer: Mutex::new(()),
        }
    }

    pub fn get(&self, model: &str) -> Option<u64> {
        lock(&self.known).get(base_name(model)).copied()
    }

    /// Returns whether that was news.
    pub fn learn(&self, model: &str, tokens: u64) -> bool {
        let name = base_name(model).to_owned();
        tokens > 0 && lock(&self.known).insert(name, tokens) != Some(tokens)
    }

    /// Writes what is known. Blocking.
    pub fn persist(&self) {
        let _writer = lock(&self.writer);
        let known = lock(&self.known).clone();
        let written = serde_json::to_vec(&known)
            .map_err(Into::into)
            .and_then(|json| write_private(&self.path, &json));
        if let Err(e) = written {
            tracing::warn!("cannot save {}: {e}", self.path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn remembers_per_model() {
        let dir = tempfile::tempdir().unwrap();
        let store = WindowStore::load(dir.path());
        assert_eq!(store.get("m"), None);
        assert!(store.learn("m[1m]", 1_000_000));
        assert!(!store.learn("m", 1_000_000));
        assert!(!store.learn("other", 0));
        store.persist();
        let path = dir.path().join("windows.json");
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let again = WindowStore::load(dir.path());
        assert_eq!(
            (again.get("m"), again.get("other")),
            (Some(1_000_000), None)
        );
    }
}
