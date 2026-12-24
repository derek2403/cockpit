//! Files and folders of a project for `@` in the prompt box. Only names leave this module,
//! never contents.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

use axum::{
    Json,
    extract::{Path as UrlPath, Query, State, rejection::QueryRejection},
};
use protocol::FileMatch;
use serde::Deserialize;
use tokio::{io::AsyncReadExt, process::Command};

use crate::{
    config::scrubbed_env,
    routes::{ApiFailure, Reply, blocking, parsed, resolve},
    state::{Shared, lock},
};

const MAX_MATCHES: usize = 30;
/// Folders at the top that follow the recent files while nothing is typed yet.
const TOP_FOLDERS: usize = 10;
/// Matches that are gone, or lead out of the project, are passed over up to this many.
const MAX_CHECKED: usize = 300;
const MAX_QUERY: usize = 200;
const MAX_PATHS: usize = 200_000;
const MAX_BYTES: usize = 16 << 20;
/// What has been found by then has to do.
const LIST_LIMIT: Duration = Duration::from_secs(3);
const DATES_LIMIT: Duration = Duration::from_millis(400);
/// A list is used again for this long, and then forgotten.
const KEEP: Duration = Duration::from_secs(8);

/// Lists of the folders that are being searched right now.
#[derive(Default)]
pub struct Mentions(Mutex<HashMap<PathBuf, Arc<Slot>>>);

/// Requests that come while a list is made wait for it.
type Slot = tokio::sync::Mutex<Option<(Instant, Arc<Paths>)>>;

#[derive(Deserialize)]
pub struct FilesQuery {
    #[serde(default)]
    q: String,
}

/// `GET /api/folders/{name}/files?q=<text>`
pub async fn find(
    State(state): State<Shared>,
    UrlPath(name): UrlPath<String>,
    query: Result<Query<FilesQuery>, QueryRejection>,
) -> Reply<Vec<FileMatch>> {
    let query: String = parsed(query)?.q.chars().take(MAX_QUERY).collect();
    let root = resolve(&state, &name).await?;
    let paths = paths(&state, &root).await?;
    blocking(move || paths.search(&root, &query))
        .await
        .map(Json)
}

async fn paths(state: &Shared, root: &Path) -> Result<Arc<Paths>, ApiFailure> {
    let slot = Arc::clone(lock(&state.mentions.0).entry(root.into()).or_default());
    let mut kept = slot.lock().await;
    if let Some((made, paths)) = &*kept
        && made.elapsed() < KEEP
    {
        return Ok(Arc::clone(paths));
    }
    let listed = match has_repository(root) {
        true => git_files(root).await,
        false => None,
    };
    let folder = root.to_path_buf();
    let paths = blocking(move || Paths::new(listed.unwrap_or_else(|| walk(&folder)))).await?;
    let paths = Arc::new(paths);
    *kept = Some((Instant::now(), Arc::clone(&paths)));
    let (state, root) = (Arc::clone(state), root.to_path_buf());
    tokio::spawn(async move {
        tokio::time::sleep(KEEP).await;
        lock(&state.mentions.0).remove(&root);
    });
    Ok(paths)
}

fn has_repository(root: &Path) -> bool {
    root.ancestors().any(|dir| dir.join(".git").exists())
}

/// What git tracks or would add. `None` if it cannot tell, or if the folder itself is ignored
/// by a repository around it.
async fn git_files(root: &Path) -> Option<Vec<String>> {
    let mut command = Command::new("git");
    for key in scrubbed_env() {
        command.env_remove(key);
    }
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
    // Nothing that the repository configures may run.
    let mut child = command
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "protocol.allow=never"])
        .args(["ls-files", "-z", "--cached", "--others"])
        .arg("--exclude-standard")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut output = Vec::new();
    let mut reader = child.stdout.take()?.take(MAX_BYTES as u64);
    let read = reader.read_to_end(&mut output);
    let _ = tokio::time::timeout(LIST_LIMIT, read).await;
    // The last one may be cut off.
    let end = output.iter().rposition(|b| *b == 0)?;
    let files = output[..end].split(|b| *b == 0);
    let files = files.filter_map(|path| str::from_utf8(path).ok());
    Some(files.take(MAX_PATHS).map(str::to_owned).collect())
}

/// All files outside a repository, those near the top first.
fn walk(root: &Path) -> Vec<String> {
    let started = Instant::now();
    let mut files = Vec::new();
    let mut bytes = 0;
    let mut dirs = VecDeque::from([String::new()]);
    while let Some(dir) = dirs.pop_front() {
        let Ok(entries) = fs::read_dir(root.join(&dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            if files.len() + dirs.len() >= MAX_PATHS
                || bytes >= MAX_BYTES
                || started.elapsed() > LIST_LIMIT
            {
                files.extend(dirs);
                return files;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') || name == "node_modules" || name == "target" {
                continue;
            }
            bytes += dir.len() + name.len();
            // A symlink counts as a file, so the walk never leaves the project.
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                dirs.push_back(format!("{dir}{name}/"));
            } else {
                files.push(format!("{dir}{name}"));
            }
        }
    }
    files
}

/// Relative to the project; those of folders end with a slash.
struct Paths {
    all: Vec<String>,
    /// The files that changed last, once somebody asks.
    recent: OnceLock<Vec<usize>>,
}

impl Paths {
    fn new(mut all: Vec<String>) -> Self {
        all.retain(|path| can_be_mentioned(path));
        let mut folders = HashSet::new();
        for path in &all {
            let slashes = path.trim_end_matches('/').rmatch_indices('/');
            for (slash, _) in slashes {
                if !folders.insert(&path[..=slash]) {
                    break;
                }
            }
        }
        let folders: Vec<String> = folders.into_iter().map(str::to_owned).collect();
        all.extend(folders);
        all.sort_unstable();
        all.dedup();
        Self {
            all,
            recent: OnceLock::new(),
        }
    }

    /// Blocking.
    fn search(&self, root: &Path, query: &str) -> Vec<FileMatch> {
        let Ok(root) = root.canonicalize() else {
            return Vec::new();
        };
        let query = query.strip_prefix("./").unwrap_or(query);
        if query.is_empty() {
            return self.suggestions(&root);
        }
        let query: Vec<char> = query.chars().map(lower).collect();
        let mut found: Vec<_> = self
            .all
            .iter()
            .filter_map(|path| rank(path, &query).map(|rank| (rank, path)))
            .collect();
        found.sort_unstable();
        let paths = found.iter().take(MAX_CHECKED).map(|(_, path)| *path);
        paths
            .filter_map(|path| checked(&root, path))
            .take(MAX_MATCHES)
            .map(|path| FileMatch {
                marks: marks(&path, &query),
                path,
            })
            .collect()
    }

    fn suggestions(&self, root: &Path) -> Vec<FileMatch> {
        let recent = self.recent.get_or_init(|| {
            let started = Instant::now();
            let files = self.all.iter().enumerate();
            let mut dated: Vec<(Reverse<SystemTime>, usize)> = files
                .filter(|(_, path)| !path.ends_with('/'))
                .take_while(|_| started.elapsed() < DATES_LIMIT)
                .filter_map(|(at, path)| {
                    let meta = root.join(path).symlink_metadata().ok()?;
                    Some((Reverse(meta.modified().ok()?), at))
                })
                .collect();
            dated.sort_unstable();
            dated.truncate(MAX_CHECKED);
            dated.into_iter().map(|(_, at)| at).collect()
        });
        let is_top = |path: &&String| path.find('/') == Some(path.len() - 1);
        let folders = self.all.iter().filter(is_top);
        let folders: Vec<String> = folders
            .filter_map(|path| checked(root, path))
            .take(TOP_FOLDERS)
            .collect();
        let recent = recent.iter().map(|at| &self.all[*at]);
        recent
            .filter_map(|path| checked(root, path))
            .take(MAX_MATCHES - folders.len())
            .collect::<Vec<_>>()
            .into_iter()
            .chain(folders)
            .map(|path| FileMatch {
                path,
                marks: Vec::new(),
            })
            .collect()
    }
}

/// Neither form of a mention can hold a quote or a line break. A repository may claim to have
/// its files elsewhere.
fn can_be_mentioned(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(|c: char| c == '"' || c.is_control())
        && !path.starts_with('/')
        && !path.split('/').any(|part| part == "..")
}

/// The path if it still exists in the project, with a slash if it is a folder after all.
fn checked(root: &Path, path: &str) -> Option<String> {
    let real = root.join(path).canonicalize().ok()?;
    if !real.starts_with(root) {
        return None;
    }
    let slash = if real.is_dir() && !path.ends_with('/') {
        "/"
    } else {
        ""
    };
    Some(format!("{path}{slash}"))
}

fn lower(c: char) -> char {
    if c.is_ascii() {
        c.to_ascii_lowercase()
    } else {
        c.to_lowercase().next().unwrap_or(c)
    }
}

/// How well a path fits, the best first: what matched, how far it is spread, how deep the path
/// is where that matters, and its length.
type Rank = (u8, usize, usize, usize);

/// The start of the name, without the slash of a folder.
fn name_start(path: &str) -> usize {
    let path = path.strip_suffix('/').unwrap_or(path);
    path.rfind('/').map_or(0, |slash| slash + 1)
}

fn rank(path: &str, query: &[char]) -> Option<Rank> {
    // Most paths end here.
    let mut wanted = query.iter();
    let mut next = wanted.next();
    for c in path.chars() {
        if next.is_some_and(|q| *q == lower(c)) {
            next = wanted.next();
        }
    }
    if next.is_some() {
        return None;
    }

    let depth = path.trim_end_matches('/').matches('/').count();
    let whole: Vec<char> = path.chars().map(lower).collect();
    if query.contains(&'/') {
        if whole == query && path.ends_with('/') {
            // It has been chosen; what is in it is wanted now.
            return None;
        }
        let (class, spread) = match place(&whole, query) {
            Some(0) => (0, 0),
            Some(at) if whole[at - 1] == '/' => (1, 0),
            Some(_) => (2, 0),
            None => (7, spread(&whole, query)?),
        };
        return Some((class, spread, depth, path.len()));
    }
    let start = path[..name_start(path)].chars().count();
    let name = whole[start..]
        .strip_suffix(&['/'])
        .unwrap_or(&whole[start..]);
    let (class, spread) = match place(name, query) {
        Some(0) if name.len() == query.len() || name[query.len()] == '.' => (0, 0),
        Some(0) => (1, 0),
        Some(at) if !name[at - 1].is_alphanumeric() => (2, 0),
        Some(_) => (3, 0),
        None => match spread(name, query) {
            Some(spread) => (4, spread),
            None if place(&whole, query).is_some() => (5, 0),
            None => (6, self::spread(&whole, query)?),
        },
    };
    Some((class, spread, 0, path.len()))
}

/// Where `query` stands in one piece, at the start of a word if possible.
fn place(text: &[char], query: &[char]) -> Option<usize> {
    let mut places = (0..text.len()).filter(|at| text[*at..].starts_with(query));
    let first = places.next()?;
    if first == 0 || !text[first - 1].is_alphanumeric() {
        return Some(first);
    }
    let better = places.find(|at| !text[at - 1].is_alphanumeric());
    better.or(Some(first))
}

fn spread(text: &[char], query: &[char]) -> Option<usize> {
    let places = scattered(text, query)?;
    Some(places.last()? - places.first()?)
}

/// Where the letters of `query` stand in this order, close to each other.
fn scattered(text: &[char], query: &[char]) -> Option<Vec<usize>> {
    let mut from = 0;
    for q in query {
        from += text[from..].iter().position(|c| c == q)? + 1;
    }
    // Backwards from the first end, which leaves out needless early ones.
    let mut places = Vec::with_capacity(query.len());
    for q in query.iter().rev() {
        from = text[..from].iter().rposition(|c| c == q)?;
        places.push(from);
    }
    places.reverse();
    Some(places)
}

/// The characters of `path` that matched, by the same order of preference as [`rank`].
fn marks(path: &str, query: &[char]) -> Vec<u32> {
    let whole: Vec<char> = path.chars().map(lower).collect();
    let start = match query.contains(&'/') {
        true => 0,
        false => path[..name_start(path)].chars().count(),
    };
    let in_one = |from: usize| {
        let at = place(&whole[from..], query)? + from;
        Some((at..at + query.len()).collect::<Vec<_>>())
    };
    let in_name = || {
        let places = scattered(&whole[start..], query)?;
        Some(places.into_iter().map(|at| at + start).collect())
    };
    let places = in_one(start)
        .or_else(in_name)
        .or_else(|| in_one(0))
        .or_else(|| scattered(&whole, query));
    let places = places.unwrap_or_default();
    places.into_iter().map(|at| at as u32).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(files: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for file in files {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        dir
    }

    fn best(files: &[&str], query: &str) -> Vec<String> {
        let dir = project(files);
        let files = files.iter().map(|file| (*file).to_owned()).collect();
        let found = Paths::new(files).search(dir.path(), query);
        found.into_iter().map(|found| found.path).collect()
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status();
        assert!(status.unwrap().success());
    }

    #[test]
    fn names_come_before_paths() {
        let files = [
            "main/other.txt",
            "src/domain.rs",
            "src/very/deep/main.rs",
            "src/main.rs",
            "src/main_loop.rs",
            "src/the_main.rs",
            "src/m_a_i_n.rs",
            "maths/in.rs",
            "nothing.rs",
        ];
        assert_eq!(
            best(&files, "Main"),
            [
                "main/",
                "src/main.rs",
                "src/very/deep/main.rs",
                "src/main_loop.rs",
                "src/the_main.rs",
                "src/domain.rs",
                "src/m_a_i_n.rs",
                "main/other.txt",
                "maths/in.rs",
            ]
        );
    }

    #[test]
    fn a_slash_searches_the_path() {
        let files = ["src/a.rs", "src/ui/b.rs", "lib/src/c.rs", "x/usrc/d.rs"];
        assert_eq!(
            best(&files, "src/"),
            [
                "src/ui/",
                "src/a.rs",
                "src/ui/b.rs",
                "lib/src/",
                "lib/src/c.rs",
                "x/usrc/",
                "x/usrc/d.rs"
            ]
        );
        assert_eq!(best(&files, "src/ui/"), ["src/ui/b.rs"]);
        assert_eq!(best(&files, "./s/b"), ["src/ui/b.rs"]);
        assert_eq!(best(&files, "zzz"), [""; 0]);
    }

    #[test]
    fn marked_letters() {
        let marks = |path, query: &str| marks(path, &query.chars().collect::<Vec<_>>());
        assert_eq!(marks("main/src/main.rs", "main"), [9, 10, 11, 12]);
        assert_eq!(marks("\u{e4}/a_b.rs", "ab"), [2, 4]);
        assert_eq!(marks("src/x.rs", "src/"), [0, 1, 2, 3]);
        assert_eq!(marks("ab/x.rs", "ab"), [0, 1]);
    }

    #[test]
    fn recent_files_come_first() {
        let files = ["old.rs", "new.rs", "src/newest.rs"];
        let dir = project(&files);
        for (age, file) in [300, 200, 100].into_iter().zip(files) {
            let file = fs::File::options().write(true).open(dir.path().join(file));
            let time = SystemTime::now() - Duration::from_secs(age);
            file.unwrap().set_modified(time).unwrap();
        }
        let found = Paths::new(walk(dir.path())).search(dir.path(), "");
        let found: Vec<_> = found.into_iter().map(|found| found.path).collect();
        assert_eq!(found, ["src/newest.rs", "new.rs", "old.rs", "src/"]);
    }

    #[test]
    fn a_walk_skips_what_nobody_wants() {
        let dir = project(&[
            "a.rs",
            "node_modules/x.js",
            "target/y",
            ".git/z",
            "b/.env",
            "b/c",
        ]);
        let outside = project(&["secret"]);
        for (to, name) in [
            (outside.path().to_path_buf(), "folder"),
            (outside.path().join("secret"), "file"),
            (dir.path().join("a.rs"), "inside"),
            (dir.path().join("gone"), "dangling"),
        ] {
            std::os::unix::fs::symlink(to, dir.path().join(name)).unwrap();
        }
        let paths = Paths::new(walk(dir.path()));
        assert!(!paths.all.iter().any(|path| path.contains("secret")));
        let search = |query| paths.search(dir.path(), query);
        let mut found: Vec<_> = search("").into_iter().map(|found| found.path).collect();
        found.sort();
        assert_eq!(found, ["a.rs", "b/", "b/c", "inside"]);
        assert!(search("folder").is_empty() && search("file").is_empty());
    }

    #[test]
    fn nothing_outside_the_project() {
        let names = ["../x", "/etc/passwd", "a/../../b", "a\"b", "a\nb", ""];
        assert!(!names.into_iter().any(can_be_mentioned));
        assert!(can_be_mentioned("a..b/\u{e9} c.txt"));
        let dir = project(&["a"]);
        assert_eq!(checked(dir.path(), "../"), None);
    }

    #[tokio::test]
    async fn git_decides_what_is_ignored_and_runs_nothing() {
        let dir = project(&[
            "kept.rs",
            "new file.rs",
            "out/x",
            "gone.rs",
            "sub/y.log",
            "sub/z",
        ]);
        let root = dir.path();
        git(root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "/out\n*.log\n").unwrap();
        git(root, &["add", "kept.rs", "gone.rs"]);
        fs::remove_file(root.join("gone.rs")).unwrap();
        let ran = root.join("out/ran");
        let hook = root.join("out/hook.sh");
        fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
        fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        git(root, &["config", "core.fsmonitor", hook.to_str().unwrap()]);

        assert!(has_repository(&root.join("sub")));
        let mut files = git_files(root).await.unwrap();
        files.sort();
        assert_eq!(
            files,
            [".gitignore", "gone.rs", "kept.rs", "new file.rs", "sub/z"]
        );
        assert!(!ran.exists());
        assert!(
            Paths::new(files)
                .search(&root.canonicalize().unwrap(), "gone")
                .is_empty()
        );
        assert_eq!(git_files(&root.join("sub")).await.unwrap(), ["z"]);
        assert_eq!(git_files(&root.join("out")).await, None);
    }

    #[test]
    fn large_projects_are_searched_quickly() {
        let files = (0..MAX_PATHS).map(|i| format!("crates/part{}/src/file_{i}.rs", i % 500));
        let paths = Paths::new(files.collect());
        let query: Vec<char> = "pfile9".chars().collect();
        let started = Instant::now();
        let count = paths
            .all
            .iter()
            .filter_map(|path| rank(path, &query))
            .count();
        assert!(count > 0);
        // Without optimisation, and beside other tests.
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
