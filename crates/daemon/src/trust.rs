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
pub(crate) struct Confirmed {
    folders: BTreeSet<String>,
    /// Folders made anew by cockpit. What the CLI knows of them and of what is in them is
    /// about earlier ones at the same place.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    renewed: BTreeSet<String>,
}

impl Confirmed {
    fn is_renewed(&self, folder: &str) -> bool {
        let mut places = Path::new(folder).ancestors().filter_map(Path::to_str);
        places.any(|place| self.renewed.contains(place))
    }
}

type Stamp = (SystemTime, u64, u64);

/// What a file says about trust, read again only when the file has changed.
struct Source<T> {
    path: PathBuf,
    parse: fn(&[u8]) -> Option<T>,
    cache: Mutex<Option<(Stamp, Option<T>)>>,
}

impl<T: Default> Source<T> {
    fn new(path: PathBuf, parse: fn(&[u8]) -> Option<T>) -> Self {
        Self {
            path,
            parse,
            cache: Mutex::default(),
        }
    }

    /// Asks what the file holds: nothing if there is none, `None` if it is unreadable.
    fn ask<R>(&self, question: impl FnOnce(&T) -> R) -> Option<R> {
        let mut cache = lock(&self.cache);
        let stamp = fs::metadata(&self.path)
            .ok()
            .filter(fs::Metadata::is_file)
            .and_then(|m| Some((m.modified().ok()?, m.len(), m.ino())));
        let Some(stamp) = stamp else {
            *cache = None;
            return Some(question(&T::default()));
        };
        if cache.as_ref().is_none_or(|(seen, _)| *seen != stamp) {
            // Taken before reading, so a write in between is noticed next time.
            let content = fs::read(&self.path).ok().and_then(|raw| (self.parse)(&raw));
            if content.is_none() {
                tracing::warn!("cannot read trusted folders from {}", self.path.display());
            }
            *cache = Some((stamp, content));
        }
        let (_, content) = cache.as_ref()?;
        content.as_ref().map(question)
    }
}

pub struct TrustStore {
    /// The CLI's file, and its older name, which wins while it exists.
    claude: Source<HashSet<String>>,
    claude_legacy: Source<HashSet<String>>,
    confirmed: Source<Confirmed>,
    copied: Option<PathBuf>,
    writer: Mutex<()>,
}

impl TrustStore {
    pub fn new(config: &Config) -> Self {
        Self {
            claude: Source::new(config.claude_json.clone(), parse_claude),
            claude_legacy: Source::new(config.claude_dir.join(".config.json"), parse_claude),
            copied: (config.host == protocol::HostKind::Server)
                .then(|| config.home.join(".cockpit/standby/trusted-folders.txt")),
            confirmed: Source::new(config.state_dir.join("trusted.json"), parse),
            writer: Mutex::default(),
        }
    }

    /// `folder` must be canonical. Blocking, but just three `stat`s if nothing changed.
    pub fn is_trusted(&self, folder: &Path) -> bool {
        let Some(folder) = folder.to_str() else {
            return false;
        };
        let ours = self
            .confirmed
            .ask(|ours| (ours.folders.contains(folder), ours.is_renewed(folder)));
        match ours {
            Some((true, _)) => true,
            Some((false, false)) => {
                let theirs = self.claude().ask(|trusted| trusted.contains(folder));
                theirs == Some(true)
                    || self.copied.as_ref().is_some_and(|path| {
                        crate::safe_fs::read(path, 16 << 20).is_ok_and(|data| {
                            data.split(|b| *b == b'\n')
                                .any(|line| line == folder.as_bytes())
                        })
                    })
            }
            // Without our file nobody knows whether the CLI means this very folder.
            Some((false, true)) | None => false,
        }
    }

    fn claude(&self) -> &Source<HashSet<String>> {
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
        let folder = utf8(folder)?;
        self.change(|ours| ours.folders.insert(folder.to_owned()))
    }

    /// Forgets that `folder` and those in it were trusted, by whomever, as something else is
    /// about to take its place. It must be canonical but need not exist. Blocking.
    pub fn doubt(&self, folder: &Path) -> io::Result<()> {
        let name = utf8(folder)?;
        self.change(|ours| {
            let before = ours.folders.len();
            ours.folders
                .retain(|known| !Path::new(known).starts_with(folder));
            ours.renewed.insert(name.to_owned()) || ours.folders.len() != before
        })
    }

    /// Saves our file if `edit` says that it has changed something.
    fn change(&self, edit: impl FnOnce(&mut Confirmed) -> bool) -> io::Result<()> {
        let _writer = lock(&self.writer);
        let mut confirmed: Confirmed = match fs::read(&self.confirmed.path) {
            // Starting over would forget what was doubted, and the CLI's trust would be back.
            Ok(raw) => parse(&raw).ok_or_else(|| io::Error::other("the file is damaged"))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Confirmed::default(),
            Err(e) => return Err(e),
        };
        if !edit(&mut confirmed) {
            return Ok(());
        }
        write_private(&self.confirmed.path, &serde_json::to_vec(&confirmed)?)
    }
}

fn utf8(folder: &Path) -> io::Result<&str> {
    folder
        .to_str()
        .ok_or_else(|| io::Error::other("the folder's path is not valid UTF-8"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    fn store(dir: &Path) -> TrustStore {
        TrustStore {
            claude: Source::new(dir.join(".claude.json"), parse_claude),
            claude_legacy: Source::new(dir.join(".config.json"), parse_claude),
            copied: None,
            confirmed: Source::new(dir.join("state/trusted.json"), parse),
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

    #[test]
    fn a_renewed_folder_is_trusted_by_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join("state/trusted.json");
        let trusts = |path: &str| store(dir.path()).is_trusted(Path::new(path));
        let accepted = json!({"hasTrustDialogAccepted": true});
        let theirs = json!({"projects": {
            "/w/a": accepted, "/w/a/in": accepted, "/w/ab": accepted}});
        fs::write(dir.path().join(".claude.json"), theirs.to_string()).unwrap();
        // As written before there was `renewed`.
        fs::create_dir(dir.path().join("state")).unwrap();
        fs::write(&ours, r#"{"folders":["/w/a","/w/a/own","/w/b"]}"#).unwrap();
        for path in ["/w/a", "/w/a/in", "/w/ab", "/w/a/own", "/w/b"] {
            assert!(trusts(path), "{path}");
        }

        let first = store(dir.path());
        first.doubt(Path::new("/w/a")).unwrap();
        assert!(!first.is_trusted(Path::new("/w/a")));
        for path in ["/w/a", "/w/a/in", "/w/a/own"] {
            assert!(!trusts(path), "{path}");
        }
        assert!(trusts("/w/ab") && trusts("/w/b"));

        // The user has the last word, until the folder is made anew once more.
        first.confirm(Path::new("/w/a")).unwrap();
        assert!(trusts("/w/a") && !trusts("/w/a/in"));
        first.doubt(Path::new("/w/a")).unwrap();
        assert!(!trusts("/w/a"));
        let kept = fs::read(dir.path().join(".claude.json")).unwrap();
        assert_eq!(kept, theirs.to_string().into_bytes());

        fs::write(&ours, "{").unwrap();
        assert!(!trusts("/w/a") && !trusts("/w/ab"));
        // Nothing overwrites it, or the CLI's word would count again.
        assert!(first.confirm(Path::new("/w/b")).is_err());
        assert!(first.doubt(Path::new("/w/b")).is_err());
        assert_eq!(fs::read(&ours).unwrap(), b"{");
        assert!(!trusts("/w/a"));
    }
}
