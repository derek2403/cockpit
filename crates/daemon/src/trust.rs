//! Which folders may run Claude. `claude -p` skips the CLI's workspace trust dialog, so it
//! would run the hooks of any freshly cloned repository. The daemon asks instead.
//!
//! Trust belongs to exactly one folder. The CLI lets a trusted parent silence its dialog
//! only while the folder has no hooks, allow rules or MCP servers of its own (checked in
//! 2.1.302), which are the very things trust is about, so parents do not count here.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    config::Config,
    state::{lock, write_private},
};

/// What the CLI keeps in `.claude.json`. That file also holds credentials: nothing else of
/// it is kept, and parse errors, which can quote it, are never shown.
#[derive(Deserialize)]
struct ClaudeState {
    #[serde(default)]
    projects: HashMap<String, Project>,
}

#[derive(Deserialize)]
struct Project {
    #[serde(default, rename = "hasTrustDialogAccepted")]
    trusted: Value,
}

/// `trusted.json` in the state directory.
#[derive(Default, Serialize, Deserialize)]
struct Confirmed {
    folders: BTreeSet<String>,
}

type Stamp = (SystemTime, u64, u64);

/// The trusted paths in a file, read again only when the file has changed.
struct Source {
    path: PathBuf,
    parse: fn(&[u8]) -> Option<HashSet<String>>,
    cache: Mutex<Option<(Stamp, HashSet<String>)>>,
}

impl Source {
    fn new(path: PathBuf, parse: fn(&[u8]) -> Option<HashSet<String>>) -> Self {
        Self {
            path,
            parse,
            cache: Mutex::default(),
        }
    }

    /// An unreadable file trusts nothing.
    fn contains(&self, folder: &str) -> bool {
        let mut cache = lock(&self.cache);
        let stamp = fs::metadata(&self.path)
            .ok()
            .filter(fs::Metadata::is_file)
            .and_then(|m| Some((m.modified().ok()?, m.len(), m.ino())));
        let Some(stamp) = stamp else {
            *cache = None;
            return false;
        };
        if cache.as_ref().is_none_or(|(seen, _)| *seen != stamp) {
            // Taken before reading, so a write in between is noticed next time.
            let folders = fs::read(&self.path).ok().and_then(|raw| (self.parse)(&raw));
            if folders.is_none() {
                tracing::warn!("cannot read trusted folders from {}", self.path.display());
            }
            *cache = Some((stamp, folders.unwrap_or_default()));
        }
        cache
            .as_ref()
            .is_some_and(|(_, folders)| folders.contains(folder))
    }
}

pub struct TrustStore {
    /// The CLI's file, and its older name, which wins while it exists.
    claude: Source,
    claude_legacy: Source,
    confirmed: Source,
    writer: Mutex<()>,
}

impl TrustStore {
    pub fn new(config: &Config) -> Self {
        Self {
            claude: Source::new(config.claude_json.clone(), parse_claude),
            claude_legacy: Source::new(config.claude_dir.join(".config.json"), parse_claude),
            confirmed: Source::new(config.state_dir.join("trusted.json"), parse_confirmed),
            writer: Mutex::default(),
        }
    }

    /// `folder` must be canonical. Blocking, but just three `stat`s if nothing changed.
    pub fn is_trusted(&self, folder: &Path) -> bool {
        let Some(folder) = folder.to_str() else {
            return false;
        };
        self.claude().contains(folder) || self.confirmed.contains(folder)
    }

    fn claude(&self) -> &Source {
        let has_legacy = fs::metadata(&self.claude_legacy.path).is_ok_and(|m| m.len() > 0);
        if has_legacy {
            &self.claude_legacy
        } else {
            &self.claude
        }
    }

    /// The paths that Claude Code has worked in, trusted or not. Blocking.
    pub fn known_projects(&self) -> Vec<String> {
        let raw = fs::read(&self.claude().path).unwrap_or_default();
        let state = parse::<ClaudeState>(&raw);
        state.map_or(Vec::new(), |state| state.projects.into_keys().collect())
    }

    /// Remembers that the user trusts `folder`, which must be canonical. Blocking.
    pub fn confirm(&self, folder: &Path) -> io::Result<()> {
        let folder = folder
            .to_str()
            .ok_or_else(|| io::Error::other("the folder's path is not valid UTF-8"))?;
        let _writer = lock(&self.writer);
        let mut confirmed: Confirmed = match fs::read(&self.confirmed.path) {
            Ok(raw) => parse(&raw).unwrap_or_default(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Confirmed::default(),
            Err(e) => return Err(e),
        };
        if !confirmed.folders.insert(folder.to_owned()) {
            return Ok(());
        }
        write_private(&self.confirmed.path, &serde_json::to_vec(&confirmed)?)
    }
}

fn parse<T: DeserializeOwned>(raw: &[u8]) -> Option<T> {
    serde_json::from_slice(raw).ok()
}

fn parse_claude(raw: &[u8]) -> Option<HashSet<String>> {
    let state: ClaudeState = parse(raw)?;
    Some(
        state
            .projects
            .into_iter()
            .filter(|(_, project)| project.trusted == Value::Bool(true))
            .map(|(path, _)| path)
            .collect(),
    )
}

fn parse_confirmed(raw: &[u8]) -> Option<HashSet<String>> {
    Some(parse::<Confirmed>(raw)?.folders.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    fn store(dir: &Path) -> TrustStore {
        TrustStore {
            claude: Source::new(dir.join(".claude.json"), parse_claude),
            claude_legacy: Source::new(dir.join(".config.json"), parse_claude),
            confirmed: Source::new(dir.join("state/trusted.json"), parse_confirmed),
            writer: Mutex::default(),
        }
    }

    #[test]
    fn follows_the_cli() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let trusted = |path: &str| store.is_trusted(Path::new(path));
        assert!(!trusted("/w/yes"));
        let state = json!({"secret": "x", "projects": {
            "/w/yes": {"hasTrustDialogAccepted": true, "allowedTools": []},
            "/w/no": {"hasTrustDialogAccepted": false},
            "/w/odd": {"hasTrustDialogAccepted": "true"},
            "/w/none": {}}});
        fs::write(dir.path().join(".claude.json"), state.to_string()).unwrap();
        assert!(trusted("/w/yes"));
        for other in ["/w/no", "/w/odd", "/w/none", "/w", "/w/yes/sub", "/w/yes2"] {
            assert!(!trusted(other), "{other}");
        }

        fs::write(dir.path().join(".claude.json"), "{\"projects\":").unwrap();
        assert!(!trusted("/w/yes"));

        let old = json!({"projects": {"/w/old": {"hasTrustDialogAccepted": true}}});
        fs::write(dir.path().join(".claude.json"), state.to_string()).unwrap();
        fs::write(dir.path().join(".config.json"), old.to_string()).unwrap();
        assert!(trusted("/w/old") && !trusted("/w/yes"));
        fs::write(dir.path().join(".config.json"), "").unwrap();
        assert!(trusted("/w/yes") && !trusted("/w/old"));
    }

    #[test]
    fn remembers_confirmations() {
        let dir = tempfile::tempdir().unwrap();
        let first = store(dir.path());
        first.confirm(Path::new("/w/a")).unwrap();
        first.confirm(Path::new("/w/b")).unwrap();
        first.confirm(Path::new("/w/a")).unwrap();
        for store in [first, store(dir.path())] {
            assert!(store.is_trusted(Path::new("/w/a")) && store.is_trusted(Path::new("/w/b")));
            assert!(!store.is_trusted(Path::new("/w")) && !store.is_trusted(Path::new("/w/a/b")));
        }
        let mode = |p: &str| {
            fs::metadata(dir.path().join(p))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!((mode("state"), mode("state/trusted.json")), (0o700, 0o600));
        assert!(!dir.path().join(".claude.json").exists());
        assert!(!dir.path().join("state/trusted.json.tmp").exists());
    }
}
