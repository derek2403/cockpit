use super::*;
use crate::{
    config::Config,
    state::{AppState, WebState},
};
use std::{
    os::unix::fs::{PermissionsExt, symlink},
    process::Command,
    sync::Arc,
};
use tempfile::TempDir;

const APP: &str = "Developer/app";
const CHAT: &str = ".claude/projects/p/chat.jsonl";
const THREAD: &str = ".codex/sessions/year/thread.jsonl";
const JOBS: &str = ".cockpit/state/jobs.json";

fn write(dir: &Path, name: &str, text: &str) {
    let path = dir.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

// All setup commands run in disposable repositories, without user settings.
fn run(command: &mut Command, dir: &Path) -> String {
    let output = command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn git(dir: &Path, args: &[&str]) -> String {
    run(
        Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args),
        dir,
    )
}

fn init(dir: &Path) {
    write(dir, "a", "first");
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "a"]);
    git(dir, &["commit", "-qm", "base"]);
}

struct Copy {
    _temp: TempDir,
    state: Shared,
    mac: PathBuf,
    server: PathBuf,
    manifest: PathBuf,
}

impl Copy {
    fn make(setup: impl FnOnce(&Path)) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let mac = root.join("mac");
        fs::create_dir_all(mac.join("Developer")).unwrap();
        setup(&mac);
        let settings = ".cockpit/standby/settings.json";
        write(
            &mac,
            settings,
            r#"{"hosts":[],"base":"unused","history":"unused","skip":["Developer/app/cache"]}"#,
        );
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/standby/copy.sh");
        run(
            Command::new(script)
                .args([
                    "--local",
                    "--base",
                    "server",
                    "--history",
                    "history",
                    "--home",
                    "mac",
                    "--settings",
                ])
                .arg(mac.join(settings)),
            &root,
        );
        let manifest = fs::read_dir(root.join("history/copies"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            .join("manifest.json");
        let config = Config::from_lookup(&root, |key| {
            Some(match key {
                "HOME" | "WATCH_ROOT" => root.to_str()?.to_owned(),
                "CLAUDE_BIN" => "/usr/bin/false".into(),
                "AGENT_AUTH_TOKEN" => "0123456789abcdef".repeat(4),
                _ => return None,
            })
        })
        .unwrap();
        let state = Arc::new(AppState::new(WebState::new(config, None)));
        Self {
            _temp: temp,
            state,
            mac,
            server: root.join("server/home"),
            manifest,
        }
    }

    async fn report(&self, dir: &Path) -> Report {
        compare(&self.state, dir, &self.manifest).await.unwrap()
    }

    async fn app(&self, expected: Change) {
        let report = self.report(&self.mac).await;
        assert_eq!(report[&Part::Project(APP.into())], expected, "{report:?}");
    }
}

#[tokio::test]
async fn maintenance_on_both_hosts_is_not_a_change() {
    let c = Copy::make(|home| {
        let remote = home.parent().unwrap().join("other");
        init(&remote);
        let app = home.join(APP);
        init(&app);
        git(&app, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git(&app, &["branch", "topic"]);
        git(&app, &["tag", "release"]);
        write(&app, "a", "stash");
        git(&app, &["stash", "push", "-q"]);
        write(&app, "tab\tfile", "stage");
        git(&app, &["add", "tab\tfile"]);
    });
    for home in [&c.mac, &c.server] {
        let dir = home.join(APP);
        let check = async || {
            assert_eq!(
                c.report(home).await[&Part::Project(APP.into())],
                Change::Unchanged
            )
        };
        check().await;
        git(&dir, &["status", "--porcelain"]);
        check().await;
        git(&dir, &["fetch", "-q", "origin"]);
        assert!(!git(&dir, &["branch", "-r"]).is_empty());
        check().await;
        git(&dir, &["gc", "--quiet"]);
        check().await;
        write(&dir, ".git/ORIG_HEAD", "ignored");
        write(&dir, ".git/logs/HEAD", "ignored");
        write(&dir, ".DS_Store", "ignored");
        write(&dir, "target/build", "ignored");
        write(&dir, "node_modules/package/index.js", "ignored");
        check().await;
    }
    let both = combine(&c.report(&c.mac).await, &c.report(&c.server).await);
    assert_eq!(both[&Part::Project(APP.into())], Sides::Neither);
}

#[tokio::test]
async fn head_refs_stashes_and_index_are_compared_by_meaning() {
    let c = Copy::make(|home| {
        let dir = home.join(APP);
        init(&dir);
        git(&dir, &["branch", "other"]);
        write(&dir, "a", "stash");
        git(&dir, &["stash", "push", "-q"]);
        write(&dir, "a", "uncommitted");
    });
    let dir = c.mac.join(APP);
    c.app(Change::Unchanged).await;
    git(&dir, &["symbolic-ref", "HEAD", "refs/heads/other"]);
    c.app(Change::Changed).await;
    git(&dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    c.app(Change::Unchanged).await;
    let old = git(&dir, &["rev-parse", "HEAD"]);
    let next = git(
        &dir,
        &["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "new"],
    );
    git(&dir, &["update-ref", "HEAD", &next]);
    c.app(Change::Changed).await;
    git(&dir, &["update-ref", "HEAD", &old]);
    c.app(Change::Unchanged).await;
    git(&dir, &["branch", "added"]);
    c.app(Change::Changed).await;
    git(&dir, &["branch", "-D", "added"]);
    git(&dir, &["tag", "new"]);
    c.app(Change::Changed).await;
    git(&dir, &["tag", "-d", "new"]);
    c.app(Change::Unchanged).await;
    git(&dir, &["add", "a"]);
    c.app(Change::Changed).await;
    git(&dir, &["restore", "--staged", "a"]);
    c.app(Change::Unchanged).await;
    let log = dir.join(".git/logs/refs/stash");
    let saved = fs::read_to_string(&log).unwrap();
    fs::write(&log, format!("{} edited\n", saved.trim_end())).unwrap();
    c.app(Change::Changed).await;
    fs::write(&log, saved).unwrap();
    c.app(Change::Unchanged).await;
    git(&dir, &["stash", "drop", "-q"]);
    c.app(Change::Changed).await;
}

#[tokio::test]
async fn worktrees_in_excluded_directories_and_unborn_nested_repos() {
    let c = Copy::make(|home| {
        let app = home.join(APP);
        init(&app);
        git(
            &app,
            &["worktree", "add", "-q", "target/wt", "-b", "linked"],
        );
        write(&app, "target/wt/b", "untracked");
        let nested = app.join("nested");
        write(&nested, "x", "new");
        git(&nested, &["init", "-q"]);
        git(&nested, &["add", "x"]);
    });
    let dir = c.mac.join(APP);
    let linked = dir.join("target/wt");
    write(&dir, "target/noise", "ignored");
    write(&linked, "target/noise", "ignored");
    assert_eq!(
        c.report(&c.server).await[&Part::Project(APP.into())],
        Change::Unchanged
    );
    c.app(Change::Unchanged).await;
    git(&linked, &["add", "b"]);
    c.app(Change::Changed).await;
    git(&linked, &["restore", "--staged", "b"]);
    c.app(Change::Unchanged).await;
    git(&linked, &["switch", "--detach", "-q"]);
    c.app(Change::Changed).await;
    git(&linked, &["switch", "linked", "-q"]);
    c.app(Change::Unchanged).await;
    write(&linked, "b", "different");
    c.app(Change::Changed).await;
    write(&linked, "b", "untracked");
    git(&dir.join("nested"), &["rm", "--cached", "x"]);
    c.app(Change::Changed).await;
}

#[tokio::test]
async fn chats_json_and_both_sides() {
    let c = Copy::make(|home| {
        write(home, CHAT, "{}\n{\"partial");
        write(home, THREAD, "{}\n{\"partial");
        write(home, JOBS, r#"{"a":1,"b":[2,3]}"#);
        write(home, "Developer/app/local", "base");
        write(home, "Developer/removed/file", "base");
    });
    write(&c.server, CHAT, "{}\n");
    write(&c.server, THREAD, "{}\n");
    write(&c.mac, JOBS, r#"{ "b" : [2, 3], "a": 1 }"#);
    write(&c.server, ".cockpit/state/usage.json", "[1]");
    write(&c.mac, ".cockpit/state/devices.json", "{}");
    write(&c.mac, ".codex/auth.json", "{}");
    write(&c.mac, "Developer/app/cache/temp", "ignored");
    for home in [&c.mac, &c.server] {
        let report = c.report(home).await;
        assert_eq!(report.len(), 5, "{report:?}");
        assert!(
            report.values().all(|v| *v == Change::Unchanged),
            "{report:?}"
        );
    }
    write(&c.server, CHAT, "[]\n");
    write(&c.server, THREAD, "");
    write(&c.mac, CHAT, "{}\n{}\n");
    write(&c.mac, JOBS, r#"{"a":1,"b":[3,2]}"#);
    write(&c.server, "Developer/new/one", "new");
    fs::remove_dir_all(c.mac.join("Developer/removed")).unwrap();
    let mac = c.report(&c.mac).await;
    let server = c.report(&c.server).await;
    let gone = Part::Project("Developer/removed".into());
    assert_eq!(mac[&gone], Change::Gone);
    let both = combine(&mac, &server);
    assert_eq!(both[&gone], Sides::Mac);
    assert_eq!(both[&Part::Project(APP.into())], Sides::Neither);
    assert_eq!(both[&Part::Project("Developer/new".into())], Sides::Server);
    assert_eq!(both[&Part::Chat(CHAT.into())], Sides::Both);
    assert_eq!(both[&Part::Codex], Sides::Server);
    assert_eq!(both[&Part::State(JOBS.into())], Sides::Mac);
    for file in [CHAT, THREAD, JOBS] {
        fs::remove_file(c.mac.join(file)).unwrap();
    }
    let report = c.report(&c.mac).await;
    for key in [
        Part::Chat(CHAT.into()),
        Part::Codex,
        Part::State(JOBS.into()),
    ] {
        assert_eq!(report[&key], Change::Gone);
    }
}

#[tokio::test]
async fn codex_writes_can_be_in_the_wal_alone() {
    let c = Copy::make(|home| {
        fs::create_dir_all(home.join(".codex")).unwrap();
        run(
            Command::new("/usr/bin/python3").args([
                "-I", "-c",
                "import sqlite3; sqlite3.connect('.codex/state_5.sqlite').execute('create table threads(id integer)')",
            ]),
            home,
        );
    });
    let wal = ".codex/state_5.sqlite-wal";
    write(&c.server, wal, "");
    assert_eq!(c.report(&c.server).await[&Part::Codex], Change::Unchanged);
    write(&c.server, wal, "a new write");
    assert_eq!(c.report(&c.server).await[&Part::Codex], Change::Changed);
}

#[tokio::test]
async fn only_changed_size_or_mtime_needs_a_hash_and_links_are_not_followed() {
    let c = Copy::make(|home| {
        let app = home.join(APP);
        write(&app, "file", "one");
        symlink("file", app.join("link")).unwrap();
    });
    let dir = c.mac.join(APP);
    let file = dir.join("file");
    let time = file.metadata().unwrap().modified().unwrap();
    let stamp = |t| File::open(&file).unwrap().set_modified(t).unwrap();
    fs::write(&file, "two").unwrap();
    stamp(time);
    c.app(Change::Unchanged).await;
    stamp(std::time::UNIX_EPOCH);
    c.app(Change::Changed).await;
    fs::write(&file, "one").unwrap();
    stamp(std::time::UNIX_EPOCH);
    c.app(Change::Unchanged).await;
    fs::write(&file, "longer").unwrap();
    stamp(time);
    c.app(Change::Changed).await;
    fs::write(&file, "one").unwrap();
    fs::remove_file(dir.join("link")).unwrap();
    symlink("/does/not/exist", dir.join("link")).unwrap();
    c.app(Change::Changed).await;
    fs::remove_file(dir.join("link")).unwrap();
    symlink("file", dir.join("link")).unwrap();
    c.app(Change::Unchanged).await;
    fs::remove_file(file).unwrap();
    c.app(Change::Changed).await;
}

#[tokio::test]
async fn comparison_does_not_run_hooks_or_refresh_the_index() {
    let c = Copy::make(|home| {
        let app = home.join(APP);
        init(&app);
        let hook = app.join(".git/hooks/monitor");
        fs::write(&hook, "#!/bin/sh\ntouch ran\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        git(&app, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
    });
    let app = c.mac.join(APP);
    let index = app.join(".git/index");
    let before = fs::read(&index).unwrap();
    c.app(Change::Unchanged).await;
    assert!(!app.join("ran").exists() && !c.mac.join("ran").exists());
    assert_eq!(fs::read(index).unwrap(), before);
}

#[test]
fn a_database_whose_newest_pages_are_only_in_the_log_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let rel = Path::new(".codex/state_5.sqlite");
    write(dir.path(), ".codex/state_5.sqlite", "short");
    write(dir.path(), ".codex/state_5.sqlite-wal", "newest pages");
    let time = |name: &str| {
        let meta = dir.path().join(name).symlink_metadata().unwrap();
        meta.mtime() * 1_000_000_000 + meta.mtime_nsec()
    };
    let newest = time(".codex/state_5.sqlite").max(time(".codex/state_5.sqlite-wal"));
    let meta = dir.path().join(rel).symlink_metadata().unwrap();
    for (at, unchanged) in [(newest, true), (newest - 1, false)] {
        let entry = Entry('f', 0o600, at, 4096, "of the whole database".into());
        assert_eq!(
            same(dir.path(), dir.path(), rel, &entry, &meta).unwrap(),
            unchanged
        );
    }
}
