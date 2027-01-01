//! What takes the space: measured, and cleared only as far as it is safe.

use std::{
    collections::HashMap,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use cockpit::{Daemon, config::Config};
use futures_util::{SinkExt, StreamExt};
use protocol::{Cleared, StorageItem, StorageStatus, WS_PROTOCOL};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

const TOKEN: &str = "0123456789abcdef-test-token-0123456789";
const ID: &str = "2b1f7c3e-0c5e-4d83-9f0a-6a5b1d1c9e10";
const PATIENCE: Duration = Duration::from_secs(20);
const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";
/// In each target folder.
const BUILT: usize = 300_000;

struct Cockpit {
    daemon: Daemon,
    address: String,
    http: reqwest::Client,
    /// Without links in its path.
    root: PathBuf,
    home: TempDir,
}

fn write(path: &Path, content: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn target(path: &Path) {
    write(&path.join("CACHEDIR.TAG"), TAG);
    write(&path.join("debug/.cargo-lock"), "");
    write(&path.join("debug/app"), vec![1; BUILT]);
}

/// A process that is ended with the test.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Cockpit {
    /// With the folder `app` open, and what `fill` puts into the home folder.
    async fn start(fill: impl FnOnce(&Path)) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        for dir in ["dev/app", "cc", "ui", "state"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let app = root.join("dev/app");
        let trusted =
            json!({"projects": {app.to_str().unwrap(): {"hasTrustDialogAccepted": true}}});
        write(&root.join("cc/.claude.json"), trusted.to_string());
        let open = json!({"folders": [{"name": "app", "path": app, "open": true}]});
        write(&root.join("state/folders.json"), open.to_string());
        let chats = json!({(ID): {"folder": "app", "agent": "claude"}});
        write(&root.join("state/chats.json"), chats.to_string());
        let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-claude.sh");
        // It looks for its files in $HOME, which is not the test's own.
        let script = format!(
            "#!/bin/sh\nexport HOME='{}'\nexec '{fake}' \"$@\"\n",
            root.display()
        );
        let cli = root.join("claude.sh");
        write(&cli, script);
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        fill(&root);

        let at = |path: &str| root.join(path).to_str().unwrap().to_owned();
        let config = Config::from_lookup(&root, |key| {
            Some(match key {
                "HOME" => at(""),
                "WATCH_ROOT" => at("dev"),
                "CLAUDE_DIR" => at("cc"),
                "CLAUDE_BIN" => at("claude.sh"),
                "COCKPIT_STATE_DIR" => at("state"),
                "UI_DIR" => at("ui"),
                "BIND_ADDR" => "127.0.0.1:0".into(),
                "AGENT_AUTH_TOKEN" => TOKEN.into(),
                _ => return None,
            })
        });
        let mut config = config.unwrap();
        config.disk = |_| Some((400_000_000_000, 1_000_000_000_000));
        let daemon = Daemon::start(config).await.unwrap();
        Self {
            address: daemon.addresses[0].to_string(),
            daemon,
            http: reqwest::Client::new(),
            root,
            home,
        }
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (StatusCode, String) {
        let url = format!("http://{}{path}", self.address);
        let request = self.http.request(method, url).bearer_auth(TOKEN);
        let answer = request.json(&body).send().await.unwrap();
        (answer.status(), answer.text().await.unwrap())
    }

    async fn ask<T: DeserializeOwned>(&self, method: Method, path: &str, body: Value) -> T {
        let (status, text) = self.call(method, path, body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        serde_json::from_str(&text).unwrap()
    }

    async fn status(&self) -> StorageStatus {
        self.ask(Method::GET, "/api/storage", Value::Null).await
    }

    async fn measure(&self) -> StorageStatus {
        let _: StorageStatus = self
            .ask(Method::POST, "/api/storage/measure", Value::Null)
            .await;
        let start = Instant::now();
        loop {
            let status = self.status().await;
            if !status.measuring {
                return status;
            }
            assert!(start.elapsed() < PATIENCE);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn clear(&self, ids: &[&str]) -> Cleared {
        let body = json!({"ids": ids});
        self.ask(Method::POST, "/api/storage/clear", body).await
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    async fn stop(self) {
        self.daemon.shutdown().await;
        drop(self.home);
    }
}

/// The items by their label.
fn items(status: &StorageStatus) -> HashMap<String, StorageItem> {
    let all = status.build.iter().chain(&status.caches).cloned();
    all.map(|item| (item.label.clone(), item)).collect()
}

/// Why each was not cleared.
fn refusals(cleared: &Cleared) -> HashMap<&str, &str> {
    let refused = cleared.refused.iter();
    refused
        .map(|one| (one.label.as_deref().unwrap_or(&one.id), one.why.as_str()))
        .collect()
}

#[tokio::test]
async fn measures_and_clears_what_can_be_made_again() {
    let cockpit = Cockpit::start(|root| {
        target(&root.join("dev/app/target"));
        write(&root.join("dev/app/target/my-script.sh"), "mine");
        write(&root.join("dev/site/package.json"), "{}");
        write(&root.join("dev/site/.next/BUILD_ID"), "1");
        write(&root.join("dev/site/.next/server/page.js"), vec![1; 50_000]);
        write(&root.join(".npm/_cacache/content/a"), vec![1; 90_000]);
        write(&root.join(".npm/_logs/log"), "stays");
        write(&root.join("dev/notes.md"), "mine");
        // What a link in a build folder leads to is not part of it.
        symlink(root.join("dev"), root.join("dev/app/target/debug/linked")).unwrap();
    })
    .await;
    let before = cockpit.status().await;
    assert_eq!(before.measured_ms, None);
    assert_eq!(before.age_ms, None);
    assert!(before.build.is_empty() && !before.measuring && !before.low);
    assert_eq!(before.free, Some(400_000_000_000));
    assert_eq!(before.total, Some(1_000_000_000_000));

    let mut request = format!("ws://{}/ws/events", cockpit.address)
        .into_client_request()
        .unwrap();
    let protocols = format!("{WS_PROTOCOL}, bearer.{TOKEN}");
    let headers = request.headers_mut();
    headers.insert("sec-websocket-protocol", protocols.parse().unwrap());
    let (mut events, _) = connect_async(request).await.unwrap();
    events.next().await.unwrap().unwrap();

    let status = cockpit.measure().await;
    let told = tokio::time::timeout(PATIENCE, async {
        let mut told = 0;
        // One as it starts, and one as it is done.
        while told < 2 {
            let message = events.next().await.unwrap().unwrap();
            told += usize::from(message.to_string().contains("storage_changed"));
        }
    });
    told.await.unwrap();
    assert!(status.measured_ms.is_some() && status.age_ms.unwrap() < 20_000);
    assert_eq!(status.problem, None);
    let found = items(&status);
    let mut labels: Vec<_> = found.keys().map(String::as_str).collect();
    labels.sort_unstable();
    assert_eq!(
        labels,
        ["~/.npm/_cacache", "~/dev/app/target", "~/dev/site/.next"]
    );
    let built = &found["~/dev/app/target"];
    let size = built.size.unwrap();
    assert!((BUILT as u64..400_000).contains(&size), "{size}");
    assert!(built.changed_ms.is_some() && built.in_use.is_none());

    let ids: Vec<_> = found.values().map(|item| item.id.as_str()).collect();
    let cleared = cockpit.clear(&ids).await;
    assert!(cleared.refused.is_empty(), "{cleared:?}");
    assert_eq!(cleared.cleared.len(), 3);
    let sizes: u64 = found.values().filter_map(|item| item.size).sum();
    assert!(cleared.freed.abs_diff(sizes) < 40_000);
    assert!(cleared.status.build.is_empty() && cleared.status.caches.is_empty());
    assert!(!cleared.status.clearing);

    for gone in [
        "dev/app/target/debug",
        "dev/site/.next",
        ".npm/_cacache/content",
    ] {
        assert!(!cockpit.at(gone).exists(), "{gone}");
    }
    for kept in [
        "dev/app/target/my-script.sh",
        "dev/app/target/CACHEDIR.TAG",
        "dev/site/package.json",
        ".npm/_logs/log",
        "dev/notes.md",
    ] {
        assert!(cockpit.at(kept).is_file(), "{kept}");
    }
    // The same once more: the ids are no longer on the list.
    let again = cockpit.clear(&ids).await;
    assert_eq!((again.freed, again.refused.len()), (0, 3));
    cockpit.stop().await;
}

#[tokio::test]
async fn nothing_but_the_last_measurement_can_be_cleared() {
    let cockpit = Cockpit::start(|root| {
        for project in ["app", "moved", "marks", "above"] {
            target(&root.join("dev").join(project).join("target"));
        }
        target(&root.join("safe/target"));
    })
    .await;
    // Before a measurement there is nothing to name.
    let path = cockpit.at("dev/app/target");
    let path = path.to_str().unwrap();
    assert_eq!(cockpit.clear(&[path]).await.refused.len(), 1);

    let found = items(&cockpit.measure().await);
    assert_eq!(found.len(), 4);
    let odd = [path, "~/dev/app/target", "..", "/", "", "0000000000000000"];
    let cleared = cockpit.clear(&odd).await;
    assert_eq!((cleared.freed, cleared.refused.len()), (0, odd.len()));
    for body in [
        json!({"paths": [path]}),
        json!({"ids": path}),
        json!([path]),
        json!(null),
    ] {
        let (status, _) = cockpit.call(Method::POST, "/api/storage/clear", body).await;
        assert!(status.is_client_error());
    }
    let many: Vec<_> = (0..1_001).map(|n| n.to_string()).collect();
    let many = json!({"ids": many});
    let (status, _) = cockpit.call(Method::POST, "/api/storage/clear", many).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Since the measurement one became a link, one lost its marks, and above one is a link.
    fs::remove_dir_all(cockpit.at("dev/moved/target")).unwrap();
    symlink(cockpit.at("safe/target"), cockpit.at("dev/moved/target")).unwrap();
    fs::remove_file(cockpit.at("dev/marks/target/CACHEDIR.TAG")).unwrap();
    fs::remove_dir_all(cockpit.at("dev/above")).unwrap();
    symlink(cockpit.at("safe"), cockpit.at("dev/above")).unwrap();
    let ids: Vec<_> = found.values().map(|item| item.id.as_str()).collect();
    let cleared = cockpit.clear(&ids).await;
    assert_eq!(cleared.cleared, [found["~/dev/app/target"].id.clone()]);
    assert_eq!(
        refusals(&cleared),
        HashMap::from([
            ("~/dev/moved/target", "It has become a link"),
            (
                "~/dev/marks/target",
                "It no longer looks like a build folder"
            ),
            ("~/dev/above/target", "A link leads to it now"),
        ])
    );
    for kept in ["safe/target/debug/app", "dev/marks/target/debug/app"] {
        assert!(cockpit.at(kept).is_file(), "{kept}");
    }
    cockpit.stop().await;
}

#[tokio::test]
async fn what_is_in_use_stays() {
    let cockpit = Cockpit::start(|root| {
        for project in ["app", "tool", "reader", "free"] {
            target(&root.join("dev").join(project).join("target"));
        }
    })
    .await;
    let found = items(&cockpit.measure().await);
    assert!(found.values().all(|item| item.in_use.is_none()));

    // A chat at work, a program in the project, and one elsewhere with a file open.
    let mut request = format!("ws://{}/ws/chat/{ID}", cockpit.address)
        .into_client_request()
        .unwrap();
    let protocols = format!("{WS_PROTOCOL}, bearer.{TOKEN}");
    let headers = request.headers_mut();
    headers.insert("sec-websocket-protocol", protocols.parse().unwrap());
    let (mut ws, _) = connect_async(request).await.unwrap();
    let prompt = json!({"type": "prompt", "folder": "app", "text": "hold"});
    ws.send(Message::text(prompt.to_string())).await.unwrap();
    let sleeper = |folder: &str, input: Stdio| {
        let mut command = Command::new("/bin/sleep");
        command.arg("60").current_dir(cockpit.at(folder));
        Running(command.stdin(input).spawn().unwrap())
    };
    let _tool = sleeper("dev/tool", Stdio::null());
    let open = fs::File::open(cockpit.at("dev/reader/target/debug/app")).unwrap();
    let _reader = sleeper("", Stdio::from(open));
    let start = Instant::now();
    while !cockpit.at("started").exists() {
        assert!(start.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let ids: Vec<_> = found.values().map(|item| item.id.as_str()).collect();
    let cleared = cockpit.clear(&ids).await;
    let expected = HashMap::from([
        ("~/dev/app/target", "A chat is at work in this project"),
        ("~/dev/tool/target", "sleep is running in this project"),
        ("~/dev/reader/target", "sleep has files open in it"),
    ]);
    assert_eq!(refusals(&cleared), expected);
    assert_eq!(cleared.cleared, [found["~/dev/free/target"].id.clone()]);
    for kept in ["app", "tool", "reader"] {
        let file = format!("dev/{kept}/target/debug/app");
        assert!(cockpit.at(&file).is_file(), "{kept}");
    }
    // The list says the same.
    let listed = items(&cleared.status);
    let listed: HashMap<_, _> = listed
        .iter()
        .map(|(label, item)| (label.as_str(), item.in_use.as_deref().unwrap_or("")))
        .collect();
    assert_eq!(listed, expected);
    write(&cockpit.at("go"), "");
    cockpit.stop().await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn the_build_of_an_update_stays_until_it_is_installed() {
    let cockpit = Cockpit::start(|root| {
        target(&root.join("dev/free/target"));
        target(&root.join("dev/source/target"));
        // Built at once, and never installed, as a chat is at work.
        let installer = "#!/bin/bash\n[ \"$1\" = --build-only ]\n";
        write(&root.join("dev/source/deploy/install.sh"), installer);
        write(&root.join("dev/source/.gitignore"), "target\n");
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=a", "-c", "user.email=a@example.com"])
                .args(args)
                .current_dir(root.join("dev/source"))
                .env("HOME", root)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-qb", "main"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "One"]);
        let head = git(&["rev-parse", "HEAD"]);
        // Something that the program itself is built from, so all of it is built.
        write(&root.join("dev/source/Cargo.lock"), "two");
        git(&["add", "."]);
        git(&["commit", "-qm", "Two"]);
        let (source, prefix) = (root.join("dev/source"), root.join("prefix"));
        let text = format!("{}\n{head}\n{}\n", source.display(), prefix.display());
        write(&root.join("state/source"), text);
    })
    .await;
    let found = items(&cockpit.measure().await);
    let id = found["~/dev/source/target"].id.as_str();
    let mut request = format!("ws://{}/ws/chat/{ID}", cockpit.address)
        .into_client_request()
        .unwrap();
    let protocols = format!("{WS_PROTOCOL}, bearer.{TOKEN}");
    let headers = request.headers_mut();
    headers.insert("sec-websocket-protocol", protocols.parse().unwrap());
    let (mut ws, _) = connect_async(request).await.unwrap();
    let prompt = json!({"type": "prompt", "folder": "app", "text": "hold"});
    ws.send(Message::text(prompt.to_string())).await.unwrap();
    let start = Instant::now();
    while !cockpit.at("started").exists() {
        assert!(start.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let _: Value = cockpit
        .ask(Method::PUT, "/api/update", json!({"on": true}))
        .await;
    // While it is built, and then while it waits.
    let building = cockpit.clear(&[id]).await;
    assert!(
        refusals(&building)["~/dev/source/target"].contains("update of cockpit"),
        "{building:?}"
    );
    loop {
        let update: Value = cockpit.ask(Method::GET, "/api/update", Value::Null).await;
        if update["step"] == "waiting" {
            break;
        }
        assert!(start.elapsed() < PATIENCE, "{update}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let free = found["~/dev/free/target"].id.as_str();
    let waiting = cockpit.clear(&[id, free]).await;
    assert_eq!(
        refusals(&waiting)["~/dev/source/target"],
        "An update of cockpit that was built there waits to be installed"
    );
    assert_eq!(waiting.cleared, [free]);
    assert!(cockpit.at("dev/source/target/debug/app").is_file());

    // Called off, it is a build folder like any other.
    let _: Value = cockpit
        .ask(Method::PUT, "/api/update", json!({"on": false}))
        .await;
    assert_eq!(cockpit.clear(&[id]).await.cleared, [id]);
    write(&cockpit.at("go"), "");
    cockpit.stop().await;
}
