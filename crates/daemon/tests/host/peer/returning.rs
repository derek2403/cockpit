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
        ],
    )
}
fn restart(c: &mut Cockpit, mac: bool, peer: &Cockpit) {
    let home = std::mem::replace(&mut c.home, tempfile::tempdir().unwrap());
    *c = start_pair(home, mac, &c.address, &peer.url(""));
}

fn git(home: &Path, args: &[&str]) {
    assert!(
        Command::new("git")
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
                "user.email=test@example.org"
            ])
            .args(args)
            .status()
            .unwrap()
            .success()
    );
}

fn sqlite(home: &Path, statement: &str) {
    assert!(Command::new("/usr/bin/python3").args(["-I","-c",&format!("import sqlite3; db=sqlite3.connect('.codex/thread_history_1.sqlite'); {statement}; db.commit()")])
        .env_clear().current_dir(home).status().unwrap().success());
}

fn setup() -> (Cockpit, Cockpit) {
    let home = prepare();
    let server = prepare();
    let mac = home.path().canonicalize().unwrap();
    let base = server.path().canonicalize().unwrap();
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../deploy/standby")
        .canonicalize()
        .unwrap();
    put(&mac, "Developer/app/code", "original");
    git(&mac, &["init", "-q", "-b", "main"]);
    git(&mac, &["add", "code"]);
    git(&mac, &["commit", "-qm", "original"]);
    put(&mac, "Developer/my_app/code", "original");
    put(&mac, ".claude/projects/app/session.jsonl", "{}\n");
    put(&mac, ".codex/sessions/rollout.jsonl", "{}\n");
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

async fn finish(mac: &mut Cockpit, server: &mut Cockpit) {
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
    assert!(
        read(server.path("history/returns.json"))
            .as_object()
            .unwrap()
            .len()
            == 1
    );
    assert_eq!(
        mac.json::<Value>("/api/host").await["return_home"]["confirm"],
        true
    );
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
