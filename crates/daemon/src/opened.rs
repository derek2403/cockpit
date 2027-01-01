//! The folders the user has opened. No other folder can be used: every name from a client
//! goes through [`OpenFolders::resolve`], and [`OpenFolders::permit`] alone decides which
//! folders can be opened. A folder that is closed keeps its name, so that old links never
//! lead into another one.

use std::{
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use protocol::OpenFolder;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::{
    config::Config,
    folders::last_part,
    state::{lock, now_ms, read_private, write_private},
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Folder {
    /// The last part of the path, with the parent added if another folder has that name.
    pub name: String,
    /// Canonical.
    pub path: PathBuf,
    open: bool,
    /// Since when it is, if it is pinned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_ms: Option<u64>,
}

/// `folders.json` in the state directory.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Known {
    folders: Vec<Folder>,
}

pub struct OpenFolders {
    file: PathBuf,
    /// Canonical, like `start`.
    home: PathBuf,
    /// `WATCH_ROOT`, where choosing a folder begins.
    start: PathBuf,
    /// Held while the file is written, so memory and file change together.
    known: Mutex<Known>,
    /// Tells the file watcher.
    pub changed: Notify,
}

#[derive(Debug)]
pub enum Refusal {
    NotAllowed,
    Io(io::Error),
}

impl OpenFolders {
    pub fn load(config: &Config) -> Self {
        let file = config.state_dir.join("folders.json");
        Self {
            known: Mutex::new(read_private(&file)),
            file,
            home: config.home.clone(),
            start: config.watch_root.clone(),
            changed: Notify::new(),
        }
    }

    /// The path of an open folder. `None` as well if it is gone or has become a symlink.
    pub fn resolve(&self, name: &str) -> Option<PathBuf> {
        let folder = self.all().into_iter().find(|f| f.name == name)?;
        self.is_there(&folder).then_some(folder.path)
    }

    /// Every open folder, also those that are gone from the disk.
    pub fn all(&self) -> Vec<Folder> {
        let known = lock(&self.known);
        known.folders.iter().filter(|f| f.open).cloned().collect()
    }

    /// The paths of `all`.
    pub fn paths(&self) -> Vec<PathBuf> {
        self.all().into_iter().map(|folder| folder.path).collect()
    }

    /// The names of this folder and of those below it, also of closed ones, as what runs in
    /// a folder goes on when it is closed.
    pub fn names_within(&self, path: &Path) -> Vec<String> {
        let known = lock(&self.known);
        let within = known.folders.iter().filter(|f| f.path.starts_with(path));
        within.map(|folder| folder.name.clone()).collect()
    }

    /// The open folders that can be used.
    pub fn usable(&self) -> Vec<Folder> {
        let mut folders = self.all();
        folders.retain(|folder| self.is_there(folder));
        folders
    }

    pub fn is_there(&self, folder: &Folder) -> bool {
        self.permit(&folder.path).as_ref() == Some(&folder.path)
    }

    /// The real path of a directory that can be opened: one below the home directory, but
    /// neither hidden nor in `~/Library`.
    pub fn permit(&self, path: &Path) -> Option<PathBuf> {
        self.reach(path).filter(|real| *real != self.home)
    }

    /// Like `permit`, with the home directory itself, which can only be looked into.
    pub fn reach(&self, path: &Path) -> Option<PathBuf> {
        let real = path.is_absolute().then(|| path.canonicalize().ok())??;
        let inside = real.strip_prefix(&self.home).ok()?.to_str()?;
        let mut names = inside.split('/');
        let is_hidden = names.clone().any(|name| name.starts_with('.'));
        let in_library = names
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("Library"));
        (!is_hidden && !in_library && real.is_dir()).then_some(real)
    }

    /// The home directory, and where choosing a folder begins.
    pub fn places(&self) -> (&Path, &Path) {
        let start = self.reach(&self.start).is_some();
        (&self.home, if start { &self.start } else { &self.home })
    }

    /// Opens a folder and returns it. Blocking, like `close`.
    pub fn open(&self, wanted: &OpenFolder) -> Result<Folder, Refusal> {
        let mut known = lock(&self.known);
        let path = match wanted {
            OpenFolder::Path(path) => PathBuf::from(path),
            // Known from before, or from when all folders in `WATCH_ROOT` were there.
            OpenFolder::Name(name) => match known.folders.iter().find(|f| f.name == *name) {
                Some(folder) => folder.path.clone(),
                None if name.contains('/') => return Err(Refusal::NotAllowed),
                None => self.start.join(name),
            },
        };
        let path = self.permit(&path).ok_or(Refusal::NotAllowed)?;
        let mut folders = known.folders.clone();
        let at = folders.iter().position(|f| f.path == path);
        let at = at.unwrap_or_else(|| {
            folders.push(Folder {
                name: self.name_for(&path, &folders),
                path,
                open: false,
                pinned_ms: None,
            });
            folders.len() - 1
        });
        let is_new = !std::mem::replace(&mut folders[at].open, true);
        let folder = folders[at].clone();
        if is_new {
            self.store(&mut known, folders).map_err(Refusal::Io)?;
        }
        Ok(folder)
    }

    /// Returns whether it was open. What runs in it goes on.
    pub fn close(&self, name: &str) -> io::Result<bool> {
        let mut known = lock(&self.known);
        let mut folders = known.folders.clone();
        let Some(folder) = folders.iter_mut().find(|f| f.open && f.name == name) else {
            return Ok(false);
        };
        folder.open = false;
        folder.pinned_ms = None;
        self.store(&mut known, folders)?;
        Ok(true)
    }

    /// Returns whether there is such an open folder. Blocking.
    pub fn pin(&self, name: &str, pinned: bool) -> io::Result<bool> {
        let mut known = lock(&self.known);
        let mut folders = known.folders.clone();
        let Some(folder) = folders.iter_mut().find(|f| f.open && f.name == name) else {
            return Ok(false);
        };
        if folder.pinned_ms.is_some() != pinned {
            folder.pinned_ms = pinned.then(now_ms);
            self.store(&mut known, folders)?;
        }
        Ok(true)
    }

    fn store(&self, known: &mut Known, folders: Vec<Folder>) -> io::Result<()> {
        let next = Known { folders };
        write_private(&self.file, &serde_json::to_vec(&next)?)?;
        *known = next;
        self.changed.notify_one();
        Ok(())
    }

    fn name_for(&self, path: &Path, known: &[Folder]) -> String {
        // Links from before folders were opened mean the ones in `WATCH_ROOT`.
        let is_taken = |name: &String| {
            let child = self.permit(&self.start.join(name));
            known.iter().any(|f| f.name == *name) || child.is_some_and(|child| child != path)
        };
        let base = last_part(path);
        let full = format!("{base} ({})", last_part(path.parent().unwrap_or(path)));
        let numbered = (2..).map(|n| format!("{full} {n}"));
        let mut names = [base, full.clone()].into_iter().chain(numbered);
        names.find(|name| !is_taken(name)).unwrap_or(full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    fn store(home: &Path) -> OpenFolders {
        let file = home.join("state/folders.json");
        OpenFolders {
            known: Mutex::new(read_private(&file)),
            file,
            home: home.to_path_buf(),
            start: home.join("root"),
            changed: Notify::new(),
        }
    }

    fn home() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap().join("home");
        for dir in ["root/app/deep", "work/app", ".hidden/in", "Library/in"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        fs::create_dir(tmp.path().join("outside")).unwrap();
        (tmp, home)
    }

    fn open(folders: &OpenFolders, path: &Path) -> Result<Folder, Refusal> {
        folders.open(&OpenFolder::Path(path.to_str().unwrap().into()))
    }

    #[test]
    fn only_plain_folders_below_home_can_be_opened() {
        let (tmp, home) = home();
        let folders = store(&home);
        fs::write(home.join("file"), "").unwrap();
        symlink(tmp.path().join("outside"), home.join("escape")).unwrap();
        symlink(home.join(".hidden/in"), home.join("peek")).unwrap();
        symlink(home.join("work/app"), home.join("alias")).unwrap();
        for bad in [
            "",
            "..",
            "../outside",
            "root/../../outside",
            "file",
            "missing",
            "escape",
            "peek",
            ".hidden",
            ".hidden/in",
            "Library",
            "library",
            "Library/in",
            "root/../Library/in",
        ] {
            let path = home.join(bad);
            assert!(open(&folders, &path).is_err(), "{bad:?}");
        }
        assert!(folders.open(&OpenFolder::Path("root".into())).is_err());
        assert!(folders.open(&OpenFolder::Path("/etc".into())).is_err());
        assert!(folders.all().is_empty() && !folders.file.exists());
        assert_eq!(open(&folders, &home.join("root")).unwrap().name, "root");
        let real = open(&folders, &home.join("alias")).unwrap();
        assert_eq!(real.path, home.join("work/app"));
    }

    #[test]
    fn only_open_folders_resolve() {
        let (tmp, home) = home();
        let folders = store(&home);
        let app = home.join("root/app");
        assert_eq!(folders.resolve("app"), None);
        open(&folders, &app).unwrap();
        assert_eq!(folders.resolve("app"), Some(app.clone()));
        for bad in ["", ".", "..", "app/deep", "app/", "./app", "/", "App"] {
            assert_eq!(folders.resolve(bad), None, "{bad:?}");
        }
        assert_eq!(store(&home).resolve("app"), Some(app.clone()));

        // Replaced by a symlink, or gone: still listed, but of no use.
        fs::rename(&app, home.join("moved")).unwrap();
        assert_eq!(folders.resolve("app"), None);
        symlink(tmp.path().join("outside"), &app).unwrap();
        assert_eq!(folders.resolve("app"), None);
        assert_eq!((folders.all().len(), folders.usable().len()), (1, 0));
        assert!(folders.close("app").unwrap() && !folders.close("app").unwrap());
        assert!(folders.all().is_empty());
    }

    #[test]
    fn names_are_distinct_and_stay() {
        let (_tmp, home) = home();
        let folders = store(&home);
        // The name belongs to the one in `WATCH_ROOT`, open or not.
        let other = open(&folders, &home.join("work/app")).unwrap();
        assert_eq!(other.name, "app (work)");
        let first = folders.open(&OpenFolder::Name("app".into())).unwrap();
        assert_eq!(first.path, home.join("root/app"));
        for up in ["a", "b"] {
            fs::create_dir_all(home.join(up).join("x/deep")).unwrap();
        }
        assert_eq!(open(&folders, &home.join("a/x/deep")).unwrap().name, "deep");
        let third = open(&folders, &home.join("b/x/deep")).unwrap();
        assert_eq!(third.name, "deep (x)");
        fs::create_dir_all(home.join("c/x/deep")).unwrap();
        let fourth = open(&folders, &home.join("c/x/deep")).unwrap();
        assert_eq!(fourth.name, "deep (x) 2");

        folders.close("deep").unwrap();
        fs::create_dir_all(home.join("d/deep")).unwrap();
        assert_eq!(
            open(&folders, &home.join("d/deep")).unwrap().name,
            "deep (d)"
        );
        let again = store(&home);
        let back = again.open(&OpenFolder::Name("deep".into())).unwrap();
        assert_eq!(back.path, home.join("a/x/deep"));
        assert!(again.open(&OpenFolder::Name("../work".into())).is_err());
        assert!(again.open(&OpenFolder::Name("gone".into())).is_err());
    }
}
