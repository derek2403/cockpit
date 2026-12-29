use super::*;
use std::os::unix::fs::MetadataExt;

const BACK: &str = "/api/host/return";
const MAC_ROLE: &str = ".cockpit/standby/role.json";
fn put(home: &Path, path: &str, data: &str) {
    let p = home.join(path);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}
fn read(path: PathBuf) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
fn start_pair(home: TempDir, mac: bool, addr: &str, url: &str) -> Cockpit {
    let (kind, key, outgoing, role, root) = if mac {
        ("mac", MAC, SERVER, MAC_ROLE, home.path().to_owned())
    } else {
        ("server", SERVER, MAC, ROLE, home.path().join("home"))
    };
    let path = home.path().join(role);
    Cockpit::start_with(
        home,
        &[
            ("HOME", root.to_str().unwrap()),
            ("COCKPIT_ROLE_FILE", path.to_str().unwrap()),
            ("COCKPIT_HOST", kind),
            ("COCKPIT_PEER_URL", url),
            ("COCKPIT_PEER_KEY", key),
            ("COCKPIT_PEER_SEND_KEY", outgoing),
            ("BIND_ADDR", addr),
            ("COCKPIT_TAKE_OVER", "on"),
        ],
    )
}
fn restart(c: &mut Cockpit, mac: bool, peer: &Cockpit) {
    let home = std::mem::replace(&mut c.home, tempfile::tempdir().unwrap());
    *c = start_pair(home, mac, &c.address, &peer.url(""));
}

fn git(home: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(home.join("Developer/app"))
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn sqlite(home: &Path, statement: &str) {
    assert!(Command::new("/usr/bin/python3").args(["-I","-c",&format!("import sqlite3; db=sqlite3.connect('.codex/thread_history_1.sqlite'); {statement}; db.commit()")])
        .env_clear().current_dir(home).status().unwrap().success());
}

fn setup() -> (Cockpit, Cockpit) {
    prepared(true)
}

/// A Mac with a complete copy on its server, before or after Take over.
fn prepared(away: bool) -> (Cockpit, Cockpit) {
    let home = prepare();
    let server = prepare();
    let mac = home.path().canonicalize().unwrap();
    let base = server.path().canonicalize().unwrap();
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../deploy/standby")
        .canonicalize()
        .unwrap();
    put(&mac, "Developer/app/code", "original");
    put(&mac, "Developer/app/.env", "SETTING=original\n");
    git(&mac, &["init", "-q", "-b", "main"]);
    git(&mac, &["add", "code"]);
    git(&mac, &["commit", "-qm", "original"]);
    put(&mac, "Developer/my_app/code", "original");
    put(&mac, ".claude/projects/app/session.jsonl", "{}\n");
    put(&mac, ".codex/sessions/rollout.jsonl", "{}\n");
    put(&mac, ".codex/sessions/unchanged.jsonl", "{}\n");
    sqlite(&mac, "db.execute('create table turns (id integer)')");
    put(&mac, ".codex/auth.json", "{}");
    put(
        &mac,
        ".codex/config.toml",
        "model = 'demo'\n# local settings\n",
    );
    put(&mac, ".cockpit/state/data.json", "{}");
    put(
        &mac,
        ".cockpit/standby/settings.json",
        r#"{"hosts":[],"skip":[],"base":"unused","history":"unused"}"#,
    );
    let wrapper = mac.join(".cockpit/standby/copy.sh");
    fs::write(&wrapper,format!(r#"#!/bin/sh
exec "{}/copy.sh" --local --base "{}" --history "{}/history" --settings "$HOME/.cockpit/standby/settings.json" "$@"
"#,scripts.display(),base.display(),base.display())).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        Command::new(&wrapper)
            .env_clear()
            .env("HOME", &mac)
            .env("PATH", "/usr/bin:/bin")
            .status()
            .unwrap()
            .success()
    );
    if away {
        let id = read(base.join("control/home.json"))["copy"]
            .as_str()
            .unwrap()
            .to_owned();
        switch(
            &base.join(ROLE),
            None,
            HostKind::Server,
            Phase::Active,
            Some(id),
        )
        .unwrap();
        fs::copy(base.join(ROLE), mac.join(MAC_ROLE)).unwrap();
    }
    let port = reserved_address();
    let a = start_pair(home, true, "127.0.0.1:0", &format!("http://{port}"));
    let b = start_pair(server, false, &port, &a.url(""));
    (a, b)
}

async fn action(host: &Cockpit, action: &str) {
    let (status, reply) = host
        .call(TOKEN, Method::POST, BACK, json!({"action":action}))
        .await;
    assert_eq!(status, 200, "{reply}");
}

async fn freeze(mac: &Cockpit, server: &mut Cockpit, from_server: bool) {
    action(if from_server { server } else { mac }, "return").await;
    stopped(server).await;
    restart(server, false, mac);
    assert_eq!(server.get("/api/folders").await.status(), 409);
}

async fn wait_for_review(mac: &mut Cockpit, server: &mut Cockpit) {
    for _ in 0..150 {
        if mac.process.try_wait().unwrap().is_some() {
            break;
        }
        if let Ok(res) = mac
            .http
            .get(mac.url("/api/host"))
            .bearer_auth(TOKEN)
            .send()
            .await
            && let Ok(info) = res.json::<Value>().await
        {
            assert!(
                info["return_home"]["error"].is_null(),
                "{info} {}",
                mac.log.lock().unwrap()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stopped(mac).await;
    stopped(server).await;
    let next = read(mac.path(MAC_ROLE));
    assert_eq!(next["active"], "mac");
    assert_eq!(read(server.path(ROLE)), next);
    restart(server, false, mac);
    restart(mac, true, server);
    let copy = read(mac.path(".cockpit/standby/return.json"))["copy"].clone();
    assert!(
        read(server.path("history/returns.json"))
            .as_object()
            .unwrap()
            .values()
            .any(|pin| pin["final"] == copy)
    );
    let status = mac.json::<Value>("/api/host").await;
    assert_eq!(status["return_home"]["confirm"], true);
}

async fn finish(mac: &mut Cockpit, server: &mut Cockpit) {
    wait_for_review(mac, server).await;
    action(mac, "confirm").await;
    assert_eq!(
        read(mac.path(".cockpit/standby/return.json"))["confirmed"],
        true
    );
    assert_eq!(read(server.path("history/returns.json")), json!({}));
}

#[tokio::test]
async fn unchanged_server_never_installs_even_when_mac_changed() {
    for change in [false, true] {
        let (mut mac, mut server) = setup();
        let path = mac.path("Developer/app");
        let ino = path.metadata().unwrap().ino();
        if change {
            put(&path, "code", "Mac only");
        }
        freeze(&mac, &mut server, false).await;
        finish(&mut mac, &mut server).await;
        assert_eq!(path.metadata().unwrap().ino(), ino);
        assert_eq!(
            fs::read(path.join("code")).unwrap(),
            if change { "Mac only" } else { "original" }.as_bytes()
        );
        assert_eq!(
            read(mac.path(".cockpit/standby/return.json"))["finished"],
            json!([])
        );
    }
}

#[tokio::test]
async fn server_only_changes_return_and_conflicts_keep_both_versions() {
    let (mut mac, mut server) = setup();
    let root = server.path("home");
    put(&root, "Developer/app/code", "server code");
    git(&root, &["add", "code"]);
    sqlite(&root, "db.execute('insert into turns values (1)')");
    put(&root, "Developer/app/new/file", "new");
    // What git would run on the Mac does not come along, but a branch of such a name does.
    git(&root, &["branch", "hooks/config"]);
    let config = fs::read(mac.path("Developer/app/.git/config")).unwrap();
    git(&root, &["config", "core.fsmonitor", "/bin/false"]);
    put(&root, "Developer/app/.git/hooks/pre-commit", "x");
    put(&root, "Developer/my_app/code", "their edit");
    put(&mac.path(""), "Developer/my_app/code", "my edit");
    for name in ["node_modules", "target", ".next", ".venv"] {
        put(
            &mac.path(""),
            &format!("Developer/app/{name}/local"),
            "local",
        );
        put(&root, &format!("Developer/app/{name}/remote"), "server");
    }
    for path in [
        ".claude/projects/app/session.jsonl",
        ".cockpit/state/data.json",
        ".codex/sessions/rollout.jsonl",
    ] {
        put(&root, path, "{\"server\":1}\n");
    }
    freeze(&mac, &mut server, true).await;
    finish(&mut mac, &mut server).await;
    let j = read(mac.path(".cockpit/standby/return.json"));
    let backup = j["backups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["rel"] == "Developer/app")
        .unwrap();
    assert_eq!(
        fs::read(Path::new(backup["stage"].as_str().unwrap()).join("code")).unwrap(),
        b"original"
    );
    assert_eq!(
        fs::read(
            Path::new(j["incoming"].as_str().unwrap()).join("final/files/Developer/my_app/code")
        )
        .unwrap(),
        b"their edit"
    );
    sqlite(
        &mac.path(""),
        "assert db.execute('select * from turns').fetchall()==[(1,)]",
    );
    assert_eq!(read(mac.path(".codex/auth.json")), json!({}));
    assert_eq!(
        fs::read(mac.path(".codex/config.toml")).unwrap(),
        b"model = 'demo'\n# local settings\n"
    );
    for path in [
        ".claude/projects/app/session.jsonl",
        ".cockpit/state/data.json",
        ".codex/sessions/rollout.jsonl",
        "Developer/app/.git/index",
        "Developer/app/code",
        "Developer/app/new/file",
    ] {
        assert_eq!(
            fs::read(mac.path(path)).unwrap(),
            fs::read(root.join(path)).unwrap(),
            "{path}"
        );
    }
    assert_eq!(
        fs::read(mac.path("Developer/app/.git/config")).unwrap(),
        config
    );
    assert!(!mac.path("Developer/app/.git/hooks/pre-commit").exists());
    git(&mac.path(""), &["rev-parse", "--verify", "hooks/config"]);
    for name in ["node_modules", "target", ".next", ".venv"] {
        assert!(mac.path(&format!("Developer/app/{name}/local")).exists());
        assert!(!mac.path(&format!("Developer/app/{name}/remote")).exists());
    }
    assert_eq!(
        fs::read(mac.path("Developer/my_app/code")).unwrap(),
        b"my edit"
    );
    assert_eq!(
        read(mac.path(".cockpit/standby/return.json"))["conflicts"],
        json!([{"Project":"Developer/my_app"}])
    );
}

#[tokio::test]
async fn interrupted_after_one_project_resumes_without_replaying_it() {
    let (mut mac, mut server) = setup();
    for app in ["app", "my_app"] {
        put(
            &server.path("home"),
            &format!("Developer/{app}/code"),
            "server",
        );
    }
    let mut busy = Command::new("/bin/sleep")
        .arg("45")
        .current_dir(mac.path("Developer/my_app"))
        .spawn()
        .unwrap();
    freeze(&mac, &mut server, false).await;
    eventually(|| fs::read(mac.path("Developer/app/code")).unwrap() == b"server").await;
    let ino = mac.path("Developer/app").metadata().unwrap().ino();
    timeout(PATIENCE, async {
        loop {
            let info = mac.json::<Value>("/api/host").await;
            if let Some(error) = info["return_home"]["error"].as_str() {
                assert!(error.contains("Close terminals"), "{error}");
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    mac.process.kill().unwrap();
    mac.process.wait().unwrap();
    busy.kill().unwrap();
    busy.wait().unwrap();
    assert_eq!(
        fs::read(mac.path("Developer/my_app/code")).unwrap(),
        b"original"
    );
    restart(&mut mac, true, &server);
    action(&mac, "return").await;
    finish(&mut mac, &mut server).await;
    assert_eq!(mac.path("Developer/app").metadata().unwrap().ino(), ino);
    assert_eq!(
        fs::read(mac.path("Developer/my_app/code")).unwrap(),
        b"server"
    );
}

#[tokio::test]
async fn continue_here_after_copy_failure_keeps_the_server_active() {
    let (mac, mut server) = setup();
    put(
        &mac.path(""),
        ".cockpit/standby/copy.sh",
        "#!/bin/sh\nexit 1\n",
    );
    freeze(&mac, &mut server, false).await;
    action(&server, "continue").await;
    stopped(&mut server).await;
    restart(&mut server, false, &mac);
    assert_eq!(server.get("/api/folders").await.status(), 200);
    assert_eq!(read(mac.path(MAC_ROLE))["active"], "server");
    assert_eq!(read(server.path(ROLE))["phase"], "active");
}

fn returned(mac: &Cockpit, name: &str) -> PathBuf {
    let journal = read(mac.path(".cockpit/standby/return.json"));
    let id = journal["copy"].as_str().unwrap();
    mac.path(&format!(
        "Cockpit Returned/{name} {}-{}-{}",
        &id[..4],
        &id[4..6],
        &id[6..8]
    ))
}

#[tokio::test]
async fn conflict_preserves_dirty_checkouts_and_imports_all_server_tips_without_hooks() {
    let (mut mac, mut server) = setup();
    let left = mac.path("");
    let right = server.path("home");
    for (home, text) in [(&left, "mac"), (&right, "server")] {
        put(home, "Developer/app/code", text);
        git(home, &["commit", "-qam", text]);
        put(home, "Developer/app/.env", text);
    }
    let local = git(&left, &["rev-parse", "HEAD"]);
    let branch = git(&right, &["rev-parse", "HEAD"]);
    let mut tips = vec![("heads/main", branch)];
    for (text, name) in [("first stash", "stashes/1"), ("second stash", "stashes/0")] {
        put(&right, "Developer/app/code", text);
        git(&right, &["stash", "push", "-q"]);
        tips.push((name, git(&right, &["rev-parse", "refs/stash"])));
    }
    git(&right, &["switch", "--detach", "-q"]);
    put(&right, "Developer/app/code", "detached");
    git(&right, &["commit", "-qam", "another"]);
    tips.push(("detached/main", git(&right, &["rev-parse", "HEAD"])));
    git(&right, &["worktree", "add", "-q", "--detach", "linked"]);
    put(&right, "Developer/app/linked/code", "worktree commit");
    git(&right, &["-C", "linked", "commit", "-qam", "linked"]);
    let linked = git(&right, &["-C", "linked", "rev-parse", "HEAD"]);
    tips.push(("detached/worktrees/linked", linked.clone()));
    put(&right, "Developer/app/linked/code", "dirty worktree");
    put(&right, "Developer/app/code", "staged");
    git(&right, &["add", "code"]);
    put(&right, "Developer/app/code", "dirty server");
    put(&left, "Developer/app/code", "dirty Mac");
    let repo = left.join("Developer/app");
    let before = fs::read(repo.join(".git/index")).unwrap();
    let marker = left.join("hook-fired");
    for dir in [&left, &right] {
        let hook = "Developer/app/.git/hooks/reference-transaction";
        put(
            dir,
            hook,
            &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        );
        fs::set_permissions(dir.join(hook), fs::Permissions::from_mode(0o755)).unwrap();
    }
    freeze(&mac, &mut server, false).await;
    finish(&mut mac, &mut server).await;
    let other = returned(&mac, "app");
    assert!(!marker.exists());
    assert_eq!(git(&left, &["rev-parse", "HEAD"]), local);
    assert_eq!(fs::read(repo.join(".git/index")).unwrap(), before);
    assert_eq!(fs::read(repo.join("code")).unwrap(), b"dirty Mac");
    assert_eq!(fs::read(repo.join(".env")).unwrap(), b"mac");
    assert_eq!(fs::read(other.join(".env")).unwrap(), b"server");
    assert_eq!(fs::read(other.join("code")).unwrap(), b"dirty server");
    assert_eq!(
        fs::read(other.join("linked/code")).unwrap(),
        b"dirty worktree"
    );
    let other = other.canonicalize().unwrap();
    assert_eq!(
        git(&left, &["-C", other.to_str().unwrap(), "show", ":code"]),
        "staged"
    );
    let wt = other.join("linked");
    assert_eq!(
        git(&left, &["-C", wt.to_str().unwrap(), "rev-parse", "HEAD"]),
        linked
    );
    assert_eq!(
        git(
            &left,
            &[
                "-C",
                wt.to_str().unwrap(),
                "rev-parse",
                "--path-format=absolute",
                "--git-common-dir"
            ]
        ),
        other.join(".git").to_str().unwrap()
    );
    assert_eq!(
        fs::read_to_string(other.join(".git/worktrees/linked/gitdir"))
            .unwrap()
            .trim(),
        wt.join(".git").to_str().unwrap()
    );
    let journal = read(mac.path(".cockpit/standby/return.json"));
    assert!(
        journal["notices"]
            .to_string()
            .contains("Developer/app/.env")
    );
    for (name, oid) in tips {
        let reference = format!(
            "refs/cockpit/server/{}/{name}",
            journal["copy"].as_str().unwrap()
        );
        assert_eq!(git(&left, &["rev-parse", &reference]), oid);
        git(&left, &["cat-file", "-e", &oid]);
    }
    assert!(!repo.join(".git/FETCH_HEAD").exists());
}

#[tokio::test]
async fn deletions_do_not_erase_the_surviving_side() {
    let (mut mac, mut server) = setup();
    let right = server.path("home");
    fs::remove_file(mac.path("Developer/app/code")).unwrap();
    put(&right, "Developer/app/code", "still here");
    fs::remove_dir_all(right.join("Developer/my_app")).unwrap();
    put(&mac.path(""), "Developer/my_app/code", "Mac survives");
    freeze(&mac, &mut server, false).await;
    finish(&mut mac, &mut server).await;
    assert!(!mac.path("Developer/app/code").exists());
    assert_eq!(
        fs::read(returned(&mac, "app").join("code")).unwrap(),
        b"still here"
    );
    assert_eq!(
        fs::read(mac.path("Developer/my_app/code")).unwrap(),
        b"Mac survives"
    );
    assert!(!returned(&mac, "my_app").exists());
}

#[tokio::test]
async fn server_only_edits_do_not_overwrite_mac_env() {
    let (mut mac, mut server) = setup();
    let right = server.path("home");
    put(&right, "Developer/app/.env", "SETTING=remote\n");
    put(&right, "Developer/app/code", "new content");
    freeze(&mac, &mut server, false).await;
    finish(&mut mac, &mut server).await;
    assert_eq!(
        fs::read(mac.path("Developer/app/.env")).unwrap(),
        b"SETTING=original\n"
    );
    assert_eq!(
        fs::read(mac.path("Developer/app/code")).unwrap(),
        b"new content"
    );
    let journal = read(mac.path(".cockpit/standby/return.json"));
    assert_eq!(
        fs::read(
            Path::new(journal["incoming"].as_str().unwrap()).join("final/files/Developer/app/.env")
        )
        .unwrap(),
        b"SETTING=remote\n"
    );
    assert!(
        journal["notices"]
            .to_string()
            .contains("Developer/app/.env")
    );
}

#[tokio::test]
async fn external_and_hidden_worktrees_follow_the_returned_repository() {
    let (mut mac, mut server) = setup();
    let right = server.path("home").canonicalize().unwrap();
    let left = mac.path("").canonicalize().unwrap();
    put(&left, "Developer/app/code", "local changes");
    for path in ["Cockpit Worktrees/separate", "Developer/app/target/hidden"] {
        git(
            &right,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                right.join(path).to_str().unwrap(),
            ],
        );
        put(&right, &format!("{path}/code"), path);
        // This is how a copied .git looks when the container uses the Mac mount path.
        let pointer = right.join(path).join(".git");
        let text = fs::read_to_string(&pointer)
            .unwrap()
            .replace(right.to_str().unwrap(), left.to_str().unwrap());
        fs::write(&pointer, text).unwrap();
    }
    freeze(&mac, &mut server, false).await;
    finish(&mut mac, &mut server).await;
    let other = returned(&mac, "app").canonicalize().unwrap();
    assert!(!other.join("target").exists());
    assert!(!left.join("Cockpit Worktrees/separate").exists());
    for (name, original) in [
        ("hidden", "Developer/app/target/hidden"),
        ("separate", "Cockpit Worktrees/separate"),
    ] {
        let path = fs::read_to_string(other.join(format!(".git/worktrees/{name}/gitdir"))).unwrap();
        let checkout = Path::new(path.trim()).parent().unwrap();
        assert!(checkout.starts_with(&other));
        assert_eq!(
            fs::read(checkout.join("code")).unwrap(),
            original.as_bytes()
        );
        assert_eq!(
            git(
                &left,
                &[
                    "-C",
                    checkout.to_str().unwrap(),
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-common-dir"
                ]
            ),
            other.join(".git").to_str().unwrap()
        );
    }
    assert_eq!(
        fs::read(left.join("Developer/app/code")).unwrap(),
        b"local changes"
    );
}

#[tokio::test]
async fn case_collision_stays_in_server_history_after_confirmation() {
    let (mut mac, mut server) = setup();
    let home = server.path("home");
    put(&mac.path(""), "Developer/app/code", "Mac version");
    put(&home, "Developer/app/Docs/one", "upper");
    put(&home, "Developer/app/docs/two", "lower");
    put(&home, "Developer/my_app/code", "other project");
    // Pause after the server has pinned its final snapshot. On a default
    // Mac volume the two folders share an inode. Represent both spellings
    // in the manifest exactly as they would arrive from Linux.
    let script = mac.path(".cockpit/standby/copy.sh");
    let real = fs::read_to_string(&script).unwrap();
    fs::write(
        &script,
        format!(
            "{} --to \"$HOME/fixture\"\nexit 1\n",
            real.trim_end().replace("exec ", "")
        ),
    )
    .unwrap();
    freeze(&mac, &mut server, false).await;
    timeout(PATIENCE, async {
        loop {
            let status = mac.json::<Value>("/api/host").await;
            if status["return_home"]["error"].is_string() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    fs::write(&script, real).unwrap();
    let pins = read(server.path("history/returns.json"));
    let id = pins.as_object().unwrap().values().next().unwrap()["final"]
        .as_str()
        .unwrap();
    let copy = server.path(&format!("history/copies/{id}"));
    let manifest = copy.join("manifest.json");
    let mut value = read(manifest.clone());
    let files = value["files"].as_object_mut().unwrap();
    if !files.contains_key("Developer/app/docs") {
        files.insert(
            "Developer/app/docs".into(),
            files["Developer/app/Docs"].clone(),
        );
        let entry = files.remove("Developer/app/Docs/two").unwrap();
        files.insert("Developer/app/docs/two".into(), entry);
        fs::write(manifest, serde_json::to_vec(&value).unwrap()).unwrap();
    }
    action(&mac, "return").await;
    finish(&mut mac, &mut server).await;
    assert_eq!(
        fs::read(mac.path("Developer/app/code")).unwrap(),
        b"Mac version"
    );
    assert_eq!(
        fs::read(mac.path("Developer/my_app/code")).unwrap(),
        b"other project"
    );
    assert!(!returned(&mac, "app").exists());
    let j = read(mac.path(".cockpit/standby/return.json"));
    assert!(j["notices"].to_string().contains("differ only by case"));
    assert!(
        !Path::new(j["incoming"].as_str().unwrap())
            .join("final/files/Developer/app")
            .exists()
    );
    assert_eq!(
        read(server.path("history/case-conflicts.json"))[id],
        json!(["Developer/app"])
    );
    assert_eq!(
        fs::read(copy.join("files/Developer/app/Docs/one")).unwrap(),
        b"upper"
    );
    assert_eq!(
        fs::read(copy.join("files/Developer/app/docs/two")).unwrap(),
        b"lower"
    );
}

const RESULTS: &str = "/api/host/return/results";
const CHAT: &str = ".claude/projects/app/session.jsonl";
const DATA: &str = ".cockpit/state/data.json";
const THREAD: &str = ".codex/sessions/rollout.jsonl";

#[tokio::test]
async fn divergent_chats_state_and_codex_survive_review_and_confirmation() {
    let (mut mac, mut server) = setup();
    let left = mac.path("");
    let right = server.path("home");
    let a = "{}\n{\"type\":\"user\",\"message\":{\"content\":\"Mac prompt\"}}\n";
    let b = "{}\n{\"type\":\"user\",\"message\":{\"content\":\"Server prompt\"}}\n";
    let local = r#"{"onlyMac":42,"same":true,"nested":{"jobs":[1,2]}}"#;
    let remote = r#"{"onlyServer":"private text","same":true,"nested":{"jobs":[1,3]}}"#;
    put(&left, CHAT, a);
    put(&right, CHAT, b);
    put(&left, DATA, local);
    put(&right, DATA, remote);
    put(&left, THREAD, "{}\n{\"mac\":true}\n");
    let rollout = "{}\n{\"server\":true}\n";
    put(&right, THREAD, rollout);
    sqlite(&left, "db.execute('insert into turns values (10)')");
    sqlite(&right, "db.execute('insert into turns values (20)')");
    let database = fs::read(left.join(".codex/thread_history_1.sqlite")).unwrap();
    freeze(&mac, &mut server, false).await;
    wait_for_review(&mut mac, &mut server).await;
    let report = mac.json::<Value>(RESULTS).await;
    assert_eq!(report["Developer/app"]["action"], "Unchanged.");
    assert!(
        report[CHAT]["action"]
            .as_str()
            .unwrap()
            .contains("diverged")
    );
    assert_eq!(
        report[DATA]["entries"],
        json!([
            "/nested/jobs/1 — changed",
            "/onlyMac — Mac only",
            "/onlyServer — server only"
        ])
    );
    assert!(!report.to_string().contains("private text"));
    let download = |part: &str| {
        format!(
            "/api/host/return/export/{}",
            report[part]["exports"][0]["id"].as_str().unwrap()
        )
    };
    let md = mac.get(&download(CHAT)).await.text().await.unwrap();
    assert!(
        md.contains("## You") && md.contains("Mac prompt") && !md.contains("Server prompt"),
        "{md}"
    );
    assert_eq!(report["Codex data"]["exports"].as_array().unwrap().len(), 1);
    let thread = download("Codex data");
    assert_eq!(mac.get(&thread).await.bytes().await.unwrap(), rollout);
    assert!(
        !mac.get("/api/host/return/export/unknown")
            .await
            .status()
            .is_success()
    );
    assert_eq!(mac.json::<Value>(RESULTS).await, report);
    action(&mac, "confirm").await;
    assert!(!mac.get(RESULTS).await.status().is_success());
    assert!(!mac.get(&thread).await.status().is_success());
    let backup = |path: &str| {
        let original = left.join(path);
        let name = original.file_name().unwrap().to_str().unwrap();
        fs::read_dir(original.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name().unwrap().to_str().unwrap().starts_with(name)
                    && p.extension().unwrap() == "backup"
            })
            .unwrap()
    };
    assert_eq!(fs::read(left.join(CHAT)).unwrap(), b.as_bytes());
    assert_eq!(fs::read(backup(CHAT)).unwrap(), a.as_bytes());
    assert_eq!(
        fs::read_to_string(backup(CHAT).with_extension("md")).unwrap(),
        md
    );
    assert_eq!(fs::read(left.join(DATA)).unwrap(), local.as_bytes());
    assert_eq!(fs::read(backup(DATA)).unwrap(), remote.as_bytes());
    assert_eq!(
        fs::read(left.join(THREAD)).unwrap(),
        b"{}\n{\"mac\":true}\n"
    );
    assert_eq!(
        fs::read(left.join(".codex/thread_history_1.sqlite")).unwrap(),
        database
    );
    let copy = left.join(report["Codex data"]["exports"][0]["path"].as_str().unwrap());
    assert_eq!(fs::read(copy).unwrap(), rollout.as_bytes());
}

#[tokio::test]
async fn exact_chat_prefix_uses_the_longer_file_in_either_direction() {
    let (mut mac, mut server) = setup();
    let other = ".claude/projects/app/other.jsonl";
    let short = format!("{{}}\n{{\"text\":\"{}\"}}\n", "a".repeat(10000));
    let long = format!("{short}{{\"more\":true}}\n");
    for (path, a, b) in [(CHAT, &short, &long), (other, &long, &short)] {
        put(&mac.path(""), path, a);
        put(&server.path("home"), path, b);
    }
    freeze(&mac, &mut server, false).await;
    finish(&mut mac, &mut server).await;
    let j = read(mac.path(".cockpit/standby/return.json"));
    for path in [CHAT, other] {
        assert_eq!(fs::read(mac.path(path)).unwrap(), long.as_bytes());
        assert!(
            j["results"][path]["action"]
                .as_str()
                .unwrap()
                .contains("longer")
        );
        assert_eq!(j["results"][path]["exports"], json!([]));
    }
    assert_eq!(
        fs::read_dir(mac.path(".claude/projects/app"))
            .unwrap()
            .count(),
        2
    );
}

mod cases;
