//! The changes of temporary repositories, through the real binary. The remotes are bare
//! repositories beside them, and git reads no settings but those made here.

use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

use protocol::{
    ApiError, BranchRequest, Branches, ChangeKind, ChangedFile, Changes, CommitRequest,
    CommitStopped, Committed, DiffRequest, FileDiff, History, PastFiles, PickedFile, PushRequest,
};
use reqwest::StatusCode;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tempfile::TempDir;

mod conflicts;
mod discard;
mod pulls;
mod worktrees;

const TOKEN: &str = "0123456789abcdef-test-token-0123456789";
const ODD_NAMES: [&str; 8] = [
    "with space.txt",
    "quo\"te's.txt",
    "new\nline.txt",
    "-rf",
    "\u{fc}n\u{ef}c\u{f6}de \u{1f980}.txt",
    "tab\there",
    ":(glob)*",
    "back\\slash",
];

struct Cockpit {
    process: Child,
    address: String,
    home: TempDir,
    http: reqwest::Client,
}

impl Drop for Cockpit {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Cockpit {
    fn start() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        for dir in [
            "Developer/app",
            "Developer/big/apps/web",
            "Developer/unsafe",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for dir in ["cc", "ui", "state"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        fs::write(
            root.join(".gitconfig"),
            "[user]\nname = Test\nemail = test@example.com\n[init]\ndefaultBranch = main\n",
        )
        .unwrap();
        let folder =
            |name: &str, path: &str| json!({"name": name, "path": root.join(path), "open": true});
        let folders = [
            folder("app", "Developer/app"),
            folder("web", "Developer/big/apps/web"),
            folder("unsafe", "Developer/unsafe"),
        ];
        fs::write(
            root.join("state/folders.json"),
            json!({ "folders": folders }).to_string(),
        )
        .unwrap();
        let trusted = ["Developer/app", "Developer/big/apps/web"].map(|path| {
            let path = root.join(path).to_str().unwrap().to_owned();
            (path, json!({"hasTrustDialogAccepted": true}))
        });
        let trusted: serde_json::Map<_, _> = trusted.into_iter().collect();
        fs::write(
            root.join("cc/.claude.json"),
            json!({ "projects": trusted }).to_string(),
        )
        .unwrap();

        let mut process = Command::new(env!("CARGO_BIN_EXE_cockpit"))
            .env_clear()
            .env("HOME", &root)
            // As short as launchd's.
            .env(
                "PATH",
                format!("{}/bin:/usr/bin:/bin:/usr/sbin:/sbin", root.display()),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_DIR", "/nowhere")
            .env("WATCH_ROOT", root.join("Developer"))
            .env("CLAUDE_DIR", root.join("cc"))
            .env(
                "CLAUDE_BIN",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-claude.sh"),
            )
            .env(
                "CODEX_BIN",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-codex.py"),
            )
            .env("CODEX_HOME", root.join("fake"))
            .env("COCKPIT_STATE_DIR", root.join("state"))
            // Its folder is read only, which would keep the temporary one from going away.
            .env("COCKPIT_COMMIT_CHECK", "off")
            .env("UI_DIR", root.join("ui"))
            .env("BIND_ADDR", "127.0.0.1:0")
            .env("AGENT_AUTH_TOKEN", TOKEN)
            .current_dir(&root)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(process.stderr.take().unwrap()).lines();
        let address = log
            .by_ref()
            .map_while(Result::ok)
            .find_map(|line| Some(line.split_once("listening on http://")?.1.to_owned()))
            .unwrap();
        std::thread::spawn(move || log.map_while(Result::ok).for_each(drop));
        Self {
            process,
            address,
            home,
            http: reqwest::Client::new(),
        }
    }

    /// With a repository in `app` that has one commit.
    fn with_commit() -> (Self, Work) {
        let cockpit = Self::start();
        let app = cockpit.work("app");
        app.git(&["init", "-q"]);
        for name in ["a.txt", "b.txt", "c.txt"] {
            app.write(name, "one\ntwo\nthree\n");
        }
        app.git(&["add", "."]);
        app.git(&["commit", "-qm", "First"]);
        (cockpit, app)
    }

    fn work(&self, dir: &str) -> Work {
        let home = self.home.path().canonicalize().unwrap();
        Work {
            dir: home.join("Developer").join(dir),
            home,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}/api/folders/{path}", self.address)
    }

    async fn changes_of(&self, folder: &str) -> Changes {
        let url = self.url(&format!("{folder}/changes"));
        let res = self.http.get(url).bearer_auth(TOKEN).send().await.unwrap();
        answer(res).await.unwrap()
    }

    async fn changes(&self) -> Changes {
        self.changes_of("app").await
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, (StatusCode, String)> {
        let req = self.http.get(self.url(path)).bearer_auth(TOKEN);
        answer(req.send().await.unwrap()).await
    }

    async fn history(&self, path: &str) -> History {
        self.get(path).await.unwrap()
    }

    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &impl Serialize,
    ) -> Result<T, (StatusCode, String)> {
        let req = self.http.post(self.url(path)).bearer_auth(TOKEN);
        answer(req.json(body).send().await.unwrap()).await
    }

    async fn diff(&self, file: &ChangedFile) -> Result<FileDiff, (StatusCode, String)> {
        let wanted = DiffRequest {
            path: file.path.clone(),
            from: file.from.clone(),
            fingerprint: file.fingerprint.clone(),
        };
        self.post("app/changes/diff", &wanted).await
    }

    async fn commit(
        &self,
        shown: &Changes,
        paths: &[&str],
    ) -> Result<Committed, (StatusCode, String)> {
        self.post("app/changes/commit", &request(shown, paths))
            .await
    }

    async fn push(
        &self,
        shown: &Changes,
        set_upstream: bool,
    ) -> Result<Changes, (StatusCode, String)> {
        let wanted = PushRequest {
            confirmed: false,
            branch: shown.branch.clone().unwrap(),
            head: shown.head.clone().unwrap(),
            set_upstream,
        };
        self.post("app/changes/push", &wanted).await
    }
}

async fn answer<T: DeserializeOwned>(res: reqwest::Response) -> Result<T, (StatusCode, String)> {
    if res.status().is_success() {
        return Ok(res.json().await.unwrap());
    }
    let status = res.status();
    Err((status, res.json::<ApiError>().await.unwrap().error))
}

fn request(shown: &Changes, paths: &[&str]) -> CommitRequest {
    CommitRequest {
        anyway: None,
        message: "Change things\n\n# not a comment".into(),
        branch: shown.branch.clone(),
        head: shown.head.clone(),
        files: paths
            .iter()
            .map(|path| PickedFile {
                path: (*path).to_owned(),
                fingerprint: file(shown, path).fingerprint.clone(),
                blocks: None,
            })
            .collect(),
        allow_secrets: false,
    }
}

fn file<'a>(changes: &'a Changes, path: &str) -> &'a ChangedFile {
    let mut files = changes.files.iter();
    files.find(|file| file.path == path).unwrap_or_else(|| {
        panic!("no {path:?} in {:?}", names(changes));
    })
}

fn names(changes: &Changes) -> Vec<&str> {
    changes.files.iter().map(|f| f.path.as_str()).collect()
}

fn lines(diff: &FileDiff) -> Vec<&str> {
    let lines = diff.hunks.iter().flat_map(|hunk| &hunk.lines);
    lines.map(String::as_str).collect()
}

/// A working tree.
struct Work {
    dir: PathBuf,
    home: PathBuf,
}

impl Work {
    fn at(&self, dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            home: self.home.clone(),
        }
    }

    fn try_git(&self, args: &[&str]) -> (bool, String) {
        let output = Command::new("git")
            .args(args)
            .env_clear()
            .env("PATH", "/opt/homebrew/bin:/usr/bin:/bin")
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(&self.dir)
            .output()
            .unwrap();
        let text = [output.stdout, output.stderr].concat();
        (output.status.success(), String::from_utf8(text).unwrap())
    }

    fn git(&self, args: &[&str]) -> String {
        let (ok, text) = self.try_git(args);
        assert!(ok, "git {args:?}: {text}");
        text
    }

    /// Paths and letters of the last commit.
    fn last_commit(&self) -> String {
        let show = [
            "show",
            "--name-status",
            "--format=",
            "-z",
            "--no-renames",
            "HEAD",
        ];
        self.git(&show).replace('\0', "|")
    }

    fn write(&self, name: &str, text: impl AsRef<[u8]>) {
        let path = self.dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn script(&self, name: &str, text: &str) {
        self.write(name, format!("#!/bin/sh\n{text}\n"));
        let mode = fs::Permissions::from_mode(0o755);
        fs::set_permissions(self.dir.join(name), mode).unwrap();
    }

    /// Adds a bare repository beside this one as `origin`.
    fn add_remote(&self) -> Self {
        let bare = self.home.join("remote.git");
        self.git(&["init", "-q", "--bare", bare.to_str().unwrap()]);
        self.git(&["remote", "add", "origin", bare.to_str().unwrap()]);
        self.at(&bare)
    }
}

/// Git goes by times in full seconds, and compares what is as new as its index.
#[tokio::test]
async fn a_file_changed_right_after_a_commit_is_shown() {
    let to_next_second = async || {
        let now = std::time::UNIX_EPOCH.elapsed().unwrap();
        tokio::time::sleep(std::time::Duration::from_nanos(
            1_000_000_000 - now.subsec_nanos() as u64,
        ))
        .await;
    };
    let cockpit = Cockpit::start();
    let app = cockpit.work("app");
    app.git(&["init", "-q"]);
    to_next_second().await;
    app.write("a.txt", "one\n");
    app.git(&["add", "."]);
    app.git(&["commit", "-qm", "First"]);
    app.write("a.txt", "two\n");
    to_next_second().await;
    let shown = cockpit.changes().await;
    cockpit.diff(file(&shown, "a.txt")).await.unwrap();
}

#[tokio::test]
async fn needs_the_token_an_open_folder_and_trust() {
    let (cockpit, _app) = Cockpit::with_commit();
    let url = cockpit.url("app/changes");
    let res = cockpit.http.get(url).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    for path in ["commit", "push", "diff"] {
        let url = cockpit.url(&format!("app/changes/{path}"));
        let res = cockpit
            .http
            .post(url)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }
    for (folder, status) in [
        ("unsafe", StatusCode::FORBIDDEN),
        ("nowhere", StatusCode::NOT_FOUND),
    ] {
        let url = cockpit.url(&format!("{folder}/changes"));
        let res = cockpit.http.get(url).bearer_auth(TOKEN).send().await;
        assert_eq!(res.unwrap().status(), status);
    }
    // Neither in a repository nor in an error.
    assert_eq!(cockpit.changes_of("web").await, Changes::default());
}

#[tokio::test]
async fn lists_and_shows_everything_that_differs() {
    let (cockpit, app) = Cockpit::with_commit();
    app.write("run.sh", "x\n");
    app.write("old name.txt", "1\n2\n3\n4\n5\n6\n");
    app.write("gone.txt", "bye\n");
    app.write("same.txt", "same\n");
    app.write(".gitignore", "*.log\n");
    app.git(&["add", "."]);
    app.git(&["commit", "-qm", "More"]);
    let clean = cockpit.changes().await;
    assert!(clean.is_repository && clean.files.is_empty());
    assert_eq!(clean.branch.as_deref(), Some("main"));

    // Staged and changed again.
    app.write("a.txt", "one\n2\nthree\n");
    app.git(&["add", "a.txt"]);
    app.write("a.txt", "one\n2\nthree\nfour\n");
    let mode = fs::Permissions::from_mode(0o755);
    fs::set_permissions(app.dir.join("run.sh"), mode).unwrap();
    // Not staged, so git status itself would not call it renamed.
    fs::rename(app.dir.join("old name.txt"), app.dir.join("new.txt")).unwrap();
    fs::remove_file(app.dir.join("gone.txt")).unwrap();
    app.write("picture.bin", [0, 1, 2, 0]);
    app.write("huge.txt", "line\n".repeat(20_000));
    app.write("min.js", "x".repeat(5_000));
    app.write("ignored.log", "x");
    app.write("forced.log", "x\n");
    app.git(&["add", "-f", "forced.log"]);
    // Staged, but no longer different.
    app.write("same.txt", "other\n");
    app.git(&["add", "same.txt"]);
    app.write("same.txt", "same\n");
    app.git(&["rm", "-q", "--cached", "b.txt"]);
    fs::remove_file(app.dir.join("c.txt")).unwrap();
    symlink("a.txt", app.dir.join("c.txt")).unwrap();
    app.write("nested/x", "x");
    app.at(&app.dir.join("nested")).git(&["init", "-q"]);
    app.at(&app.dir.join("nested")).git(&["add", "x"]);
    app.at(&app.dir.join("nested")).git(&["commit", "-qm", "x"]);
    app.write(".env", "KEY=1\n");
    let index = fs::read(app.dir.join(".git/index")).unwrap();

    let changes = cockpit.changes().await;
    let mut found = names(&changes);
    found.sort_unstable();
    let mut expected = vec![
        ".env",
        "a.txt",
        "c.txt",
        "forced.log",
        "gone.txt",
        "huge.txt",
        "min.js",
        "nested",
        "new.txt",
        "picture.bin",
        "run.sh",
    ];
    expected.sort_unstable();
    assert_eq!(found, expected);
    assert_eq!(changes.total, 11);

    let a = file(&changes, "a.txt");
    assert_eq!(
        (a.kind, a.added, a.removed),
        (ChangeKind::Modified, Some(2), Some(1))
    );
    let diff = cockpit.diff(a).await.unwrap();
    assert_eq!(lines(&diff), [" one", "-two", "+2", " three", "+four"]);
    let script = file(&changes, "run.sh");
    assert_eq!(script.note.as_deref(), Some("executable now"));
    assert!(cockpit.diff(script).await.unwrap().hunks.is_empty());
    let renamed = file(&changes, "new.txt");
    assert_eq!(renamed.from.as_deref(), Some("old name.txt"));
    assert_eq!(
        (renamed.kind, renamed.added),
        (ChangeKind::Renamed, Some(0))
    );
    assert!(cockpit.diff(renamed).await.unwrap().hunks.is_empty());
    let gone = file(&changes, "gone.txt");
    assert_eq!(gone.kind, ChangeKind::Deleted);
    assert_eq!(lines(&cockpit.diff(gone).await.unwrap()), ["-bye"]);
    let picture = file(&changes, "picture.bin");
    assert_eq!((picture.kind, picture.added), (ChangeKind::Added, None));
    assert!(cockpit.diff(picture).await.unwrap().binary);
    let huge = cockpit.diff(file(&changes, "huge.txt")).await.unwrap();
    assert!(huge.cut && lines(&huge).len() == 3000);
    let long = cockpit.diff(file(&changes, "min.js")).await.unwrap();
    assert!(long.cut && lines(&long)[0].len() < 1100);
    assert_eq!(file(&changes, "c.txt").kind, ChangeKind::TypeChanged);
    let link = cockpit.diff(file(&changes, "c.txt")).await.unwrap();
    assert!(lines(&link).contains(&"+a.txt"));
    assert!(file(&changes, ".env").secret && !a.secret);
    assert!(file(&changes, "nested").blocked.is_some());

    // Looking changes nothing.
    assert_eq!(fs::read(app.dir.join(".git/index")).unwrap(), index);
    assert_eq!(cockpit.changes().await, changes);
    // A diff of what is no longer there is refused.
    app.write("a.txt", "all new\n");
    let refused = cockpit.diff(a).await.unwrap_err();
    assert_eq!(refused.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn commits_only_what_was_chosen() {
    let (cockpit, app) = Cockpit::with_commit();
    app.write("staged.txt", "s\n");
    app.write("b.txt", "staged\n");
    app.git(&["add", "staged.txt", "b.txt"]);
    app.write("b.txt", "staged\nand more\n");
    app.write("a.txt", "half\n");
    app.git(&["add", "a.txt"]);
    app.write("a.txt", "half\nwhole\n");
    app.write("new/file.txt", "n\n");
    fs::remove_file(app.dir.join("c.txt")).unwrap();

    let shown = cockpit.changes().await;
    let paths = ["a.txt", "new/file.txt", "c.txt"];
    let done = cockpit.commit(&shown, &paths).await.unwrap();
    assert_eq!(done.commit.subject, "Change things");
    assert_eq!(done.warning, None);
    assert_eq!(app.last_commit(), "M|a.txt|D|c.txt|A|new/file.txt|");
    assert_eq!(app.git(&["show", "HEAD:a.txt"]), "half\nwhole\n");
    assert!(
        app.git(&["log", "-1", "--format=%B"])
            .contains("# not a comment")
    );
    // The rest is as staged as it was before, and the index knows the new files.
    assert_eq!(
        app.git(&["status", "--porcelain"]),
        "MM b.txt\nA  staged.txt\n"
    );
    assert_eq!(app.git(&["show", ":b.txt"]), "staged\n");
    assert_eq!(names(&done.changes), ["b.txt", "staged.txt"]);

    // The same request again, and one from before a change.
    let again = cockpit.commit(&shown, &["b.txt"]).await.unwrap_err();
    assert_eq!(again.0, StatusCode::CONFLICT);
    app.write("b.txt", "staged\nand less\n");
    let late = cockpit.commit(&done.changes, &["b.txt"]).await.unwrap_err();
    assert_eq!(late.0, StatusCode::CONFLICT);
    let mut silent = request(&cockpit.changes().await, &["b.txt"]);
    silent.message = " \n".into();
    let refused = cockpit
        .post::<Committed>("app/changes/commit", &silent)
        .await;
    assert_eq!(refused.unwrap_err().0, StatusCode::BAD_REQUEST);
    assert_eq!(app.git(&["rev-list", "--count", "HEAD"]), "2\n");
}

#[tokio::test]
async fn odd_names() {
    let (cockpit, app) = Cockpit::with_commit();
    // Must not be taken for a pattern.
    app.write("other.txt", "x\n");
    for name in ODD_NAMES {
        app.write(name, "one\n");
    }
    let shown = cockpit.changes().await;
    for name in ODD_NAMES {
        let diff = cockpit.diff(file(&shown, name)).await.unwrap();
        assert_eq!(lines(&diff), ["+one"], "{name:?}");
    }
    let done = cockpit.commit(&shown, &ODD_NAMES).await.unwrap();
    assert_eq!(names(&done.changes), ["other.txt"]);
    assert_eq!(app.git(&["status", "--porcelain"]), "?? other.txt\n");

    for name in ODD_NAMES {
        fs::rename(app.dir.join(name), app.dir.join(format!("{name}2"))).unwrap();
    }
    let shown = cockpit.changes().await;
    let renamed: Vec<_> = ODD_NAMES.iter().map(|name| format!("{name}2")).collect();
    let mut renamed: Vec<_> = renamed.iter().map(String::as_str).collect();
    // All have the same content, so some pairs are swapped, but none is lost.
    assert!(renamed.iter().all(|name| file(&shown, name).from.is_some()));
    renamed.truncate(3);
    let done = cockpit.commit(&shown, &renamed).await.unwrap();
    assert_eq!(done.changes.files.len(), 6);
}

#[tokio::test]
async fn cloning_opens_the_new_folder() {
    let (cockpit, app) = Cockpit::with_commit();
    let home = cockpit.home.path().canonicalize().unwrap();
    fs::rename(app.dir.join(".git"), home.join("tool.git")).unwrap();
    // As addresses of this Mac are refused, one of another stands for it.
    let config = format!(
        "[url \"{}/\"]\ninsteadOf = https://git.test/me/\n",
        home.display()
    );
    fs::write(home.join(".gitconfig"), config).unwrap();
    // An earlier folder of that name was trusted by the CLI and in cockpit.
    let tool = home.join("Developer/tool");
    let places = [&tool, &tool.join("in")].map(|p| p.to_str().unwrap().to_owned());
    let accepted = json!({ "hasTrustDialogAccepted": true });
    let theirs = json!({ "projects": { &places[0]: accepted, &places[1]: accepted } }).to_string();
    let ours = home.join("state/trusted.json");
    let before = json!({ "folders": places }).to_string();
    fs::write(home.join("cc/.claude.json"), &theirs).unwrap();
    fs::write(&ours, &before).unwrap();
    let clone = |url: &str| {
        let request = cockpit
            .http
            .post(format!("http://{}/api/clone", cockpit.address));
        request
            .json(&json!({ "url": url }))
            .bearer_auth(TOKEN)
            .send()
    };
    let res = clone("git clone https://git.test/me/tool.git")
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let info: protocol::FolderInfo = res.json().await.unwrap();
    assert_eq!(info.name, "tool");
    assert!(!info.trusted && info.path.ends_with("/Developer/tool"));
    assert!(home.join("Developer/tool/a.txt").exists());
    let saved: Value = serde_json::from_slice(&fs::read(&ours).unwrap()).unwrap();
    assert_eq!(saved, json!({ "folders": [], "renewed": [places[0]] }));
    let kept = fs::read_to_string(home.join("cc/.claude.json")).unwrap();
    assert_eq!(kept, theirs);

    for (url, status, words) in [
        ("https://git.test/me/tool", 422, "already"),
        ("https://git.test/me/none.git", 422, "none.git"),
        ("file:///etc", 400, "address"),
        ("--upload-pack=x", 400, "address"),
    ] {
        let res = clone(url).await.unwrap();
        assert_eq!(res.status(), status, "{url}");
        let ApiError { error } = res.json().await.unwrap();
        assert!(error.contains(words), "{error}");
    }
    assert!(!home.join("Developer/none").exists());

    // Nothing is cloned if that cannot be written down.
    fs::remove_dir_all(&tool).unwrap();
    fs::write(&ours, &before).unwrap();
    let state = ours.parent().unwrap();
    fs::set_permissions(state, fs::Permissions::from_mode(0o500)).unwrap();
    let res = clone("https://git.test/me/tool.git").await.unwrap();
    fs::set_permissions(state, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!tool.exists());
}

#[tokio::test]
async fn a_folder_inside_a_larger_repository() {
    let cockpit = Cockpit::start();
    let big = cockpit.work("big");
    big.git(&["init", "-q"]);
    big.write("apps/web/a.txt", "a\n");
    big.write("lib/b.txt", "b\n");
    big.git(&["add", "."]);
    big.git(&["commit", "-qm", "First"]);
    big.write("apps/web/a.txt", "aa\n");
    big.write("apps/web/new.txt", "n\n");
    big.write("lib/b.txt", "bb\n");
    big.write("lib/new.txt", "n\n");
    let shown = cockpit.changes_of("web").await;
    assert_eq!(shown.within, "apps/web");
    assert_eq!(names(&shown), ["apps/web/a.txt", "apps/web/new.txt"]);
    let wanted = request(&shown, &["apps/web/a.txt", "apps/web/new.txt"]);
    let done: Committed = cockpit.post("web/changes/commit", &wanted).await.unwrap();
    assert!(done.changes.files.is_empty());
    assert_eq!(
        big.git(&["status", "--porcelain"]),
        " M lib/b.txt\n?? lib/new.txt\n"
    );
}

#[tokio::test]
async fn before_the_first_commit_and_without_a_branch() {
    let cockpit = Cockpit::start();
    let app = cockpit.work("app");
    app.git(&["init", "-q"]);
    app.write("a.txt", "a\n");
    app.write("b.txt", "b\n");
    app.git(&["add", "b.txt"]);
    let shown = cockpit.changes().await;
    assert_eq!(
        (&shown.head, shown.branch.as_deref()),
        (&None, Some("main"))
    );
    assert_eq!(names(&shown), ["a.txt", "b.txt"]);
    let diff = cockpit.diff(&shown.files[0]).await.unwrap();
    assert_eq!(lines(&diff), ["+a"]);
    let done = cockpit.commit(&shown, &["a.txt"]).await.unwrap();
    assert_eq!(names(&done.changes), ["b.txt"]);
    assert_eq!(app.git(&["status", "--porcelain"]), "A  b.txt\n");

    app.git(&["checkout", "-q", "--detach"]);
    let shown = cockpit.changes().await;
    assert_eq!(shown.branch, None);
    assert_eq!(shown.push, protocol::PushState::default());
    cockpit.commit(&shown, &["b.txt"]).await.unwrap();
    assert_eq!(app.git(&["rev-list", "--count", "HEAD"]), "2\n");
    assert_eq!(app.git(&["rev-list", "--count", "main"]), "1\n");
}

#[tokio::test]
async fn a_merge_has_to_be_finished_first() {
    let (cockpit, app) = Cockpit::with_commit();
    app.git(&["checkout", "-qb", "side"]);
    app.write("a.txt", "side\n");
    app.git(&["commit", "-qam", "Side"]);
    app.git(&["checkout", "-q", "main"]);
    app.write("a.txt", "main\n");
    app.git(&["commit", "-qam", "Main"]);
    assert!(!app.try_git(&["merge", "side"]).0);
    app.write("b.txt", "b\n");
    let shown = cockpit.changes().await;
    assert!(shown.blocked.as_ref().unwrap().contains("A merge"));
    assert!(file(&shown, "a.txt").blocked.is_some());
    let diff = cockpit.diff(file(&shown, "a.txt")).await.unwrap();
    assert!(lines(&diff).contains(&"+<<<<<<< HEAD"));
    let refused = cockpit.commit(&shown, &["b.txt"]).await.unwrap_err();
    assert!(refused.1.contains("A merge is in progress"));
    assert!(app.dir.join(".git/MERGE_HEAD").exists());
}

#[tokio::test]
async fn submodules() {
    let (cockpit, app) = Cockpit::with_commit();
    let lib = app.at(&app.home.join("lib"));
    fs::create_dir(&lib.dir).unwrap();
    lib.git(&["init", "-q"]);
    lib.write("x", "1\n");
    lib.git(&["add", "."]);
    lib.git(&["commit", "-qm", "x"]);
    let path = lib.dir.to_str().unwrap();
    let allow = "protocol.file.allow=always";
    app.git(&["-c", allow, "submodule", "--quiet", "add", path, "lib"]);
    app.git(&["commit", "-qam", "Add lib"]);
    let inside = app.at(&app.dir.join("lib"));
    inside.write("x", "2\n");
    // Its own changes are not for this repository.
    assert!(cockpit.changes().await.files.is_empty());
    inside.git(&["commit", "-qam", "Two"]);
    let shown = cockpit.changes().await;
    let entry = file(&shown, "lib");
    assert_eq!(entry.note.as_deref(), Some("submodule"));
    let diff = cockpit.diff(entry).await.unwrap();
    assert!(lines(&diff)[1].starts_with("+Subproject commit"));
    inside.write("x", "3\n");
    inside.git(&["commit", "-qam", "Three"]);
    let late = cockpit.commit(&shown, &["lib"]).await.unwrap_err();
    assert_eq!(late.0, StatusCode::CONFLICT);
    let shown = cockpit.changes().await;
    cockpit.commit(&shown, &["lib"]).await.unwrap();
    assert_eq!(app.git(&["status", "--porcelain"]), "");
}

#[tokio::test]
async fn hooks_run_and_secrets_need_a_yes() {
    let (cockpit, app) = Cockpit::with_commit();
    app.write(".env", "KEY=1\n");
    let mut wanted = request(&cockpit.changes().await, &[".env"]);
    let commit = "app/changes/commit";
    let refused = cockpit.post::<Committed>(commit, &wanted).await;
    assert!(refused.unwrap_err().1.contains("may hold secrets"));
    wanted.allow_secrets = true;
    cockpit.post::<Committed>(commit, &wanted).await.unwrap();

    app.script(
        ".git/hooks/pre-commit",
        "echo checked >&2; echo \"see https://me:secret@host/x\"; exit 1",
    );
    app.write("a.txt", "a\n");
    let shown = cockpit.changes().await;
    let (status, words) = cockpit.commit(&shown, &["a.txt"]).await.unwrap_err();
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(words.contains("checked") && words.contains("https://host/x"));
    assert!(!words.contains("secret"));
    assert_eq!(app.git(&["status", "--porcelain"]), " M a.txt\n");

    // A hook that formats and stages, as many do.
    app.script(
        ".git/hooks/pre-commit",
        "echo formatted > a.txt; git add a.txt",
    );
    app.script(".git/hooks/post-commit", "sleep 30 &");
    let done = cockpit.commit(&shown, &["a.txt"]).await.unwrap();
    assert!(done.changes.files.is_empty());
    assert_eq!(app.git(&["show", "HEAD:a.txt"]), "formatted\n");
    assert_eq!(app.git(&["status", "--porcelain"]), "");
}

#[tokio::test]
async fn reading_runs_nothing_that_a_repository_configures() {
    let (cockpit, app) = Cockpit::with_commit();
    let trap = app.dir.join(".git/trap.sh");
    app.script(".git/trap.sh", "touch \"$HOME/sprung\"; cat \"$1\"");
    let trap = trap.to_str().unwrap();
    app.git(&["config", "diff.external", trap]);
    app.git(&["config", "diff.x.textconv", trap]);
    app.git(&["config", "diff.x.command", trap]);
    app.git(&["config", "core.fsmonitor", trap]);
    app.script(".git/hooks/post-index-change", "touch \"$HOME/sprung\"");
    app.write(".gitattributes", "* diff=x\n");
    app.write("a.txt", "a\n");
    fs::remove_file(app.home.join("sprung")).unwrap_or_default();
    let shown = cockpit.changes().await;
    let diff = cockpit.diff(file(&shown, "a.txt")).await.unwrap();
    assert_eq!(lines(&diff).last(), Some(&"+a"));
    assert!(!app.home.join("sprung").exists());
}

#[tokio::test]
async fn pushes_to_the_upstream_only() {
    let (cockpit, app) = Cockpit::with_commit();
    assert_eq!(cockpit.changes().await.push, protocol::PushState::default());
    let remote = app.add_remote();
    let shown = cockpit.changes().await;
    assert_eq!((&shown.push.upstream, shown.push.ahead), (&None, 1));
    assert_eq!(shown.push.remote.as_deref(), Some("origin"));
    assert_eq!(shown.push.commits[0].subject, "First");
    let refused = cockpit.push(&shown, false).await.unwrap_err();
    assert!(refused.1.contains("no upstream"));
    let pushed = cockpit.push(&shown, true).await.unwrap();
    assert_eq!(pushed.push.upstream.as_deref(), Some("origin/main"));
    assert_eq!((pushed.push.ahead, pushed.push.behind), (0, 0));

    // Another branch, and one whose upstream has a different name. `matching` would push all.
    app.git(&["config", "push.default", "matching"]);
    app.git(&["checkout", "-qb", "work", "--track", "origin/main"]);
    app.write("a.txt", "a\n");
    let shown = cockpit.changes().await;
    let shown = cockpit.commit(&shown, &["a.txt"]).await.unwrap().changes;
    assert_eq!((shown.push.ahead, shown.push.commits.len()), (1, 1));
    // A commit that was not shown is not pushed.
    app.write("b.txt", "b\n");
    app.git(&["commit", "-qam", "Unseen"]);
    let stale = cockpit.push(&shown, false).await.unwrap_err();
    assert_eq!(stale.0, StatusCode::CONFLICT);
    let shown = cockpit.changes().await;
    cockpit.push(&shown, false).await.unwrap();
    assert_eq!(
        remote.git(&["branch", "--format=%(refname)"]),
        "refs/heads/main\n"
    );
    let there = remote.git(&["rev-parse", "main"]);
    assert_eq!(there.trim(), shown.head.as_deref().unwrap());

    // Somebody else was faster.
    let other = app.at(&app.home.join("other"));
    app.git(&[
        "clone",
        "-q",
        remote.dir.to_str().unwrap(),
        other.dir.to_str().unwrap(),
    ]);
    other.write("a.txt", "theirs\n");
    other.git(&["commit", "-qam", "Theirs"]);
    other.git(&["push", "-q"]);
    app.write("a.txt", "mine\n");
    app.git(&["commit", "-qam", "Mine"]);
    let shown = cockpit.changes().await;
    let (status, words) = cockpit.push(&shown, false).await.unwrap_err();
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(words.contains("rejected"), "{words}");
    app.git(&["fetch", "-q"]);
    let push = cockpit.changes().await.push;
    assert_eq!((push.ahead, push.behind), (1, 1));
}

#[tokio::test]
async fn pushing_never_asks_and_hides_credentials() {
    let (cockpit, app) = Cockpit::with_commit();
    app.script(
        "../../ssh.sh",
        "echo \"$@\" > \"$HOME/ssh.log\"; echo 'Permission denied' >&2; exit 255",
    );
    let ssh = app.home.join("ssh.sh");
    app.git(&["config", "core.sshCommand", ssh.to_str().unwrap()]);
    app.git(&[
        "remote",
        "add",
        "origin",
        "ssh://git@nowhere.invalid/me/app.git",
    ]);
    let shown = cockpit.changes().await;
    let (_, words) = cockpit.push(&shown, true).await.unwrap_err();
    assert!(words.contains("Permission denied"), "{words}");
    let asked = fs::read_to_string(app.home.join("ssh.log")).unwrap();
    assert!(asked.contains("BatchMode=yes"), "{asked}");

    let url = "http://me:hunter2@127.0.0.1:9/app.git";
    app.git(&["remote", "set-url", "origin", url]);
    let shown = cockpit.changes().await;
    assert_eq!(
        shown.push.url.as_deref(),
        Some("http://127.0.0.1:9/app.git")
    );
    let (_, words) = cockpit.push(&shown, true).await.unwrap_err();
    assert!(!words.is_empty() && !words.contains("hunter2"), "{words}");
    assert_eq!(cockpit.changes().await.push.upstream, None);
}

fn subjects(history: &History) -> Vec<&str> {
    let commits = history.commits.iter();
    commits.map(|commit| commit.subject.as_str()).collect()
}

#[tokio::test]
async fn the_commits_before() {
    let (cockpit, app) = Cockpit::with_commit();
    app.git(&["tag", "v1"]);
    app.git(&["mv", "a.txt", "moved.txt"]);
    app.git(&["commit", "-qm", "Move\n\nTo a better place.\nReally."]);
    app.git(&["checkout", "-qb", "side"]);
    app.write("side.txt", "side\n");
    app.git(&["add", "."]);
    app.git(&["commit", "-qm", "Side"]);
    app.git(&["checkout", "-q", "main"]);
    app.write("b.txt", "one\n2\nthree\n");
    app.git(&["commit", "-qam", "Main"]);
    app.git(&["merge", "-q", "--no-ff", "-m", "Merge", "side"]);

    let all = cockpit.history("app/changes/history").await;
    let (merge, first) = (&all.commits[0], &all.commits[4]);
    assert_eq!((all.commits.len(), all.more), (5, false));
    assert_eq!(
        (merge.subject.as_str(), &merge.refs[..]),
        ("Merge", &["main".to_owned()][..])
    );
    assert_eq!(
        (first.subject.as_str(), &first.refs[..]),
        ("First", &["tag: v1".to_owned()][..])
    );
    assert_eq!(first.author, "Test");
    assert!(first.id.starts_with(&first.short) && first.time_ms > 0);

    let files = async |id: &str| -> PastFiles {
        let path = format!("app/changes/history/{id}");
        cockpit.get(&path).await.unwrap()
    };
    let diff = async |id: &str, file: &ChangedFile| -> FileDiff {
        let wanted = DiffRequest {
            path: file.path.clone(),
            from: file.from.clone(),
            fingerprint: "anything".into(),
        };
        let path = format!("app/changes/history/{id}/diff");
        cockpit.post(&path, &wanted).await.unwrap()
    };

    // Without a parent, everything is new.
    let shown = files(&first.short).await;
    assert_eq!((shown.total, shown.message.as_str()), (3, ""));
    assert_eq!(shown.files[0].kind, ChangeKind::Added);
    let lines_of = diff(&first.id, &shown.files[0]).await;
    assert_eq!(lines(&lines_of), ["+one", "+two", "+three"]);

    let id_of = |subject: &str| {
        let mut commits = all.commits.iter();
        &commits.find(|commit| commit.subject == subject).unwrap().id
    };
    let shown = files(id_of("Move")).await;
    assert_eq!(shown.message, "To a better place.\nReally.");
    let [moved] = &shown.files[..] else {
        panic!("{:?}", shown.files);
    };
    assert_eq!(moved.kind, ChangeKind::Renamed);
    assert_eq!(
        (moved.from.as_deref(), moved.path.as_str()),
        (Some("a.txt"), "moved.txt")
    );
    assert!(diff(id_of("Move"), moved).await.hunks.is_empty());

    let shown = files(id_of("Main")).await;
    assert_eq!(
        (shown.files[0].added, shown.files[0].removed),
        (Some(1), Some(1))
    );
    let lines_of = diff(id_of("Main"), &shown.files[0]).await;
    assert_eq!(lines(&lines_of), [" one", "-two", "+2", " three"]);

    // Only what the merge has brought to main.
    let shown = files(&merge.id).await;
    assert_eq!((shown.total, shown.files[0].path.as_str()), (1, "side.txt"));
}

#[tokio::test]
async fn older_commits_come_in_pages() {
    let (cockpit, app) = Cockpit::with_commit();
    for n in 1..=54 {
        app.git(&["commit", "-q", "--allow-empty", "-m", &format!("No {n}")]);
    }
    let newest = cockpit.history("app/changes/history").await;
    assert_eq!((newest.commits.len(), newest.more), (50, true));
    assert_eq!(newest.commits[0].subject, "No 54");
    let older = cockpit.history("app/changes/history?skip=50").await;
    assert_eq!(subjects(&older), ["No 4", "No 3", "No 2", "No 1", "First"]);
    assert!(!older.more);
    assert_eq!(
        cockpit.history("app/changes/history?skip=55").await,
        History::default()
    );
}

#[tokio::test]
async fn commits_of_a_part_of_a_repository() {
    let cockpit = Cockpit::start();
    let big = cockpit.work("big");
    big.git(&["init", "-q"]);
    let history = "web/changes/history";
    assert_eq!(cockpit.history(history).await, History::default());
    for (subject, paths) in [
        ("Web", &["apps/web/a.txt"][..]),
        ("Lib", &["lib/b.txt"]),
        ("Both", &["apps/web/c.txt", "lib/c.txt"]),
    ] {
        for path in paths {
            big.write(path, "x\n");
        }
        big.git(&["add", "."]);
        big.git(&["commit", "-qm", subject]);
    }
    let shown = cockpit.history(history).await;
    assert_eq!(subjects(&shown), ["Both", "Web"]);
    let path = format!("{history}/{}", shown.commits[0].id);
    let files: PastFiles = cockpit.get(&path).await.unwrap();
    assert_eq!(
        (files.total, files.files[0].path.as_str()),
        (1, "apps/web/c.txt")
    );
}

#[tokio::test]
async fn who_may_see_commits_and_which() {
    let (cockpit, app) = Cockpit::with_commit();
    let id = app.git(&["rev-parse", "HEAD"]);
    let id = id.trim();
    let wanted = json!({"path": "a.txt", "from": null, "fingerprint": ""});
    for path in [
        "app/changes/history".to_owned(),
        format!("app/changes/history/{id}"),
        format!("app/changes/history/{id}/diff"),
    ] {
        let is_post = path.ends_with("diff");
        let ask = |path: &str| {
            let url = cockpit.url(path);
            match is_post {
                true => cockpit.http.post(url).json(&wanted),
                false => cockpit.http.get(url),
            }
        };
        let res = ask(&path).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{path}");
        let elsewhere = path.replacen("app", "unsafe", 1);
        let res = ask(&elsewhere).bearer_auth(TOKEN).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{elsewhere}");
    }
    for bad in ["--help", "HEAD", "main", "abc", "HEAD~1", "1234567%5E"] {
        let path = format!("app/changes/history/{bad}");
        let refused = cockpit.get::<PastFiles>(&path).await.unwrap_err();
        assert_eq!(refused.0, StatusCode::BAD_REQUEST, "{bad}");
        let refused = cockpit
            .post::<FileDiff>(&format!("{path}/diff"), &wanted)
            .await;
        assert_eq!(refused.unwrap_err().0, StatusCode::BAD_REQUEST, "{bad}");
    }
    let refused = cockpit
        .get::<PastFiles>("app/changes/history/1234567")
        .await;
    assert!(refused.unwrap_err().1.contains("not here any more"));
}

fn at(shown: &Changes, name: &str, remote: Option<&str>) -> BranchRequest {
    BranchRequest {
        branch: shown.branch.clone(),
        name: name.into(),
        remote: remote.map(str::to_owned),
    }
}

#[tokio::test]
async fn the_tree_has_all_branches() {
    let (cockpit, app) = Cockpit::with_commit();
    let before = cockpit.changes().await.refs;
    app.git(&["switch", "-qc", "side"]);
    app.git(&["commit", "-q", "--allow-empty", "-m", "Side"]);
    app.git(&["switch", "-q", "main"]);
    app.git(&["commit", "-q", "--allow-empty", "-m", "Main"]);
    assert_ne!(cockpit.changes().await.refs, before);
    let all = cockpit.history("app/changes/history").await;
    let of = |subject: &str| all.commits.iter().find(|c| c.subject == subject).unwrap();
    assert_eq!(all.commits.len(), 3);
    assert_eq!(of("Side").parents, [of("First").id.clone()]);
    assert_eq!(of("Main").parents, of("Side").parents);
    assert_eq!(of("Side").refs, ["side"]);
    assert!(of("First").parents.is_empty());

    // In a part, the parents are the nearest commits of the list.
    let big = cockpit.work("big");
    big.git(&["init", "-q"]);
    for (n, path) in ["apps/web/a", "lib/b", "apps/web/c"].iter().enumerate() {
        big.write(path, "x\n");
        big.git(&["add", "."]);
        big.git(&["commit", "-qm", &format!("{n}")]);
    }
    let part = cockpit.history("web/changes/history").await.commits;
    assert_eq!(part.len(), 2);
    assert_eq!(part[0].parents, [part[1].id.clone()]);
}

#[tokio::test]
async fn switches_and_creates_branches() {
    let (cockpit, app) = Cockpit::with_commit();
    let shown = cockpit.changes().await;
    app.write("a.txt", "mine\n");
    let create = "app/changes/create";
    for bad in ["", "-f", "a b", "@{-1}", "a..b", "HEAD"] {
        let refused = cockpit
            .post::<Changes>(create, &at(&shown, bad, None))
            .await;
        assert_eq!(refused.unwrap_err().0, StatusCode::BAD_REQUEST, "{bad}");
    }
    // What is not committed comes along.
    let on: Changes = cockpit
        .post(create, &at(&shown, "fix/a", None))
        .await
        .unwrap();
    assert_eq!(
        (on.branch.as_deref(), names(&on)),
        (Some("fix/a"), vec!["a.txt"])
    );
    let again = cockpit
        .post::<Changes>(create, &at(&on, "main", None))
        .await;
    assert!(again.unwrap_err().1.contains("already exists"));

    let switch = "app/changes/switch";
    let late = cockpit
        .post::<Changes>(switch, &at(&shown, "main", None))
        .await;
    assert_eq!(late.unwrap_err().0, StatusCode::CONFLICT);
    let on = cockpit.commit(&on, &["a.txt"]).await.unwrap().changes;
    // git refuses to lose anything.
    app.write("a.txt", "newer\n");
    let refused = cockpit
        .post::<Changes>(switch, &at(&on, "main", None))
        .await;
    assert!(refused.unwrap_err().1.contains("overwritten"));
    assert_eq!(
        fs::read_to_string(app.dir.join("a.txt")).unwrap(),
        "newer\n"
    );
    app.git(&["checkout", "-q", "a.txt"]);
    let on: Changes = cockpit.post(switch, &at(&on, "main", None)).await.unwrap();
    assert_eq!(on.branch.as_deref(), Some("main"));
    let gone = cockpit
        .post::<Changes>(switch, &at(&on, "nothing", None))
        .await;
    assert!(gone.unwrap_err().1.contains("not here any more"));
}

#[tokio::test]
async fn gets_what_the_remote_has() {
    let (cockpit, app) = Cockpit::with_commit();
    let remote = app.add_remote();
    app.git(&["push", "-qu", "origin", "main"]);
    let other = app.at(&app.home.join("other"));
    let there = remote.dir.to_str().unwrap();
    app.git(&["clone", "-q", there, other.dir.to_str().unwrap()]);
    other.write("a.txt", "theirs\n");
    other.git(&["commit", "-qam", "Theirs"]);
    other.git(&["push", "-q"]);
    other.git(&["switch", "-qc", "topic/x"]);
    other.git(&["push", "-qu", "origin", "topic/x"]);

    let shown = cockpit.changes().await;
    let fetched: Changes = cockpit
        .post("app/changes/fetch", &at(&shown, "", None))
        .await
        .unwrap();
    assert_eq!((fetched.push.behind, &fetched.head), (1, &shown.head));
    assert_ne!(fetched.refs, shown.refs);
    let pull = "app/changes/pull";
    let pulled: Changes = cockpit.post(pull, &at(&fetched, "", None)).await.unwrap();
    assert_eq!((pulled.push.behind, pulled.push.ahead), (0, 0));
    assert_eq!(
        fs::read_to_string(app.dir.join("a.txt")).unwrap(),
        "theirs\n"
    );

    let all: Branches = cockpit.get("app/changes/branches").await.unwrap();
    let mut all: Vec<_> = all.list.into_iter().map(|b| (b.remote, b.name)).collect();
    all.sort();
    let origin = || Some("origin".to_owned());
    assert_eq!(
        all,
        [
            (None, "main".to_owned()),
            (origin(), "main".to_owned()),
            (origin(), "topic/x".to_owned())
        ]
    );
    let switch = "app/changes/switch";
    let on: Changes = cockpit
        .post(switch, &at(&pulled, "topic/x", Some("origin")))
        .await
        .unwrap();
    assert_eq!(on.push.upstream.as_deref(), Some("origin/topic/x"));

    // Both sides have gone on.
    other.git(&["commit", "-q", "--allow-empty", "-m", "More"]);
    other.git(&["push", "-q"]);
    app.git(&["commit", "-q", "--allow-empty", "-m", "Mine"]);
    let shown = cockpit.changes().await;
    let refused = cockpit.post::<Changes>(pull, &at(&shown, "", None)).await;
    assert!(refused.unwrap_err().1.contains("Choose Merge"));
    assert_eq!(cockpit.changes().await.head, shown.head);
}

#[tokio::test]
async fn global_push_rule_is_checked_even_for_old_clients() {
    let (cockpit, app) = Cockpit::with_commit();
    app.add_remote();
    let task: protocol::BrainTask = cockpit
        .post(
            "../brain",
            &json!({"type":"create","folder":"app","title":"Release","goal":"Check push"}),
        )
        .await
        .unwrap();
    let _: protocol::Planning = cockpit
        .post(
            "../brain/plan",
            &json!({"type":"push_blocked","id":task.id,"blocked":true}),
        )
        .await
        .unwrap();
    let shown = cockpit.changes().await;
    assert!(shown.push.needs_confirmation);
    assert!(
        cockpit
            .push(&shown, true)
            .await
            .unwrap_err()
            .1
            .contains("Confirm")
    );
    let pushed: Changes = cockpit
        .post(
            "app/changes/push",
            &json!({"branch":shown.branch,"head":shown.head,"set_upstream":true,"confirmed":true}),
        )
        .await
        .unwrap();
    assert_eq!(pushed.push.ahead, 0);
}

/// What looks like a token, and is nowhere in this file as one piece.
fn token() -> String {
    format!("gh{}_{}", "p", "a1B2c3D4e5F6".repeat(3))
}

#[tokio::test]
async fn a_commit_with_a_secret_waits_for_a_word_of_the_user() {
    let (cockpit, app) = Cockpit::with_commit();
    app.write(".gitignore", ".env\n");
    app.write(".env", &format!("PORT=3000\nSOME_KEY={}\n", token()));
    app.write("a.txt", &format!("one\n{}\n", token()));
    app.write("b.txt", "fine on port 3000\n");
    let shown = cockpit.changes().await;
    // Only what is picked counts.
    cockpit.commit(&shown, &["b.txt"]).await.unwrap();

    let shown = cockpit.changes().await;
    let mut wanted = request(&shown, &["a.txt"]);
    let stopped = async |wanted: &CommitRequest| {
        let url = cockpit.url("app/changes/commit");
        let asked = cockpit.http.post(url).bearer_auth(TOKEN).json(wanted);
        let res = asked.send().await.unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let text = res.text().await.unwrap();
        assert!(!text.contains(&token()), "{text}");
        serde_json::from_str::<CommitStopped>(&text).unwrap()
    };
    let first = stopped(&wanted).await;
    let found = first.secrets.unwrap();
    let places: Vec<String> = found
        .findings
        .iter()
        .map(|f| format!("{} {}", f.place(), f.what()))
        .collect();
    assert_eq!(
        places,
        [
            "a.txt:2 GitHub token",
            "a.txt:2 value of SOME_KEY from .env"
        ]
    );
    assert!(first.error.contains("a.txt:2 (GitHub token)"));
    assert_eq!(app.git(&["rev-list", "--count", "HEAD"]).trim(), "2");

    // The word counts for what was read, and for nothing else.
    app.write("a.txt", &format!("one\ntwo\n{}\n", token()));
    let shown = cockpit.changes().await;
    wanted = request(&shown, &["a.txt"]);
    wanted.anyway = Some(found.seen);
    let second = stopped(&wanted).await.secrets.unwrap();
    wanted.anyway = Some(second.seen);
    wanted.allow_secrets = false;
    cockpit
        .post::<Committed>("app/changes/commit", &wanted)
        .await
        .unwrap();
    assert_eq!(app.git(&["rev-list", "--count", "HEAD"]).trim(), "3");
}

#[tokio::test]
async fn files_confirmed_by_name_are_not_asked_about_twice() {
    let (cockpit, app) = Cockpit::with_commit();
    app.write(".env", &format!("SOME_KEY={}\n", token()));
    fs::write(app.dir.join("a.bin"), [0, 1, 2]).unwrap();
    let shown = cockpit.changes().await;
    let mut wanted = request(&shown, &[".env", "a.bin"]);
    assert!(
        cockpit
            .post::<Committed>("app/changes/commit", &wanted)
            .await
            .is_err()
    );
    wanted.allow_secrets = true;
    let done: Committed = cockpit.post("app/changes/commit", &wanted).await.unwrap();
    assert_eq!(done.unchecked, ["a.bin"]);
}
