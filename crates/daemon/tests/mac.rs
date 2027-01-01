//! The Mac section, with fakes for every tool of macOS that would change something.

use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use protocol::MacStatus;
#[cfg(target_os = "macos")]
use protocol::{AwakeEnd, AwakeFor, KeepAwake};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;

const TOKEN: &str = "0123456789abcdef-test-token-0123456789";
const PLUGGED: &str = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t80%; charging; 0:30 remaining present: true\n";
#[cfg(target_os = "macos")]
const EMPTY: &str = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t9%; discharging; 0:30 remaining present: true\n";

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Mac {
    daemon: Running,
    url: String,
    home: TempDir,
    #[cfg(target_os = "macos")]
    log: Arc<Mutex<String>>,
}

fn fake(home: &Path, name: &str, script: &str) {
    let path = home.join("tools").join(name);
    fs::write(
        &path,
        format!("#!/bin/sh\ncd '{}'\n{script}\n", home.display()),
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Mac {
    fn start() -> Self {
        let home = tempfile::tempdir().unwrap();
        for dir in ["tools", "w/app", "cc", "ui", "state"] {
            fs::create_dir_all(home.path().join(dir)).unwrap();
        }
        let path = home.path();
        fs::write(path.join("battery"), PLUGGED).unwrap();
        fake(path, "pmset", "cat battery");
        // As the real one, it ends with the process that `-w` names.
        fake(
            path,
            "caffeinate",
            "echo \"$@\" > args; echo $$ > caffeinate.pid\nwhile kill -0 \"$3\"; do sleep 0.05; done",
        );
        fake(path, "osascript", "cat kind");
        fake(path, "pbpaste", "echo \"$LC_ALL\" > locale; cat clipboard");
        fake(path, "pbcopy", "echo \"$LC_ALL\" > locale; cat > clipboard");
        Self::start_in(home)
    }

    fn start_in(home: TempDir) -> Self {
        let path = home.path();
        let mut process = Command::new(env!("CARGO_BIN_EXE_cockpit"))
            .env_clear()
            .env("HOME", path)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", path.join("tools").display()),
            )
            .env("WATCH_ROOT", path.join("w"))
            .env("CLAUDE_DIR", path.join("cc"))
            .env(
                "CLAUDE_BIN",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-claude.sh"),
            )
            .env("COCKPIT_STATE_DIR", path.join("state"))
            // Its folder is read only, which would keep the temporary one from going away.
            .env("COCKPIT_COMMIT_CHECK", "off")
            .env("UI_DIR", path.join("ui"))
            .env("BIND_ADDR", "127.0.0.1:0")
            .env("AGENT_AUTH_TOKEN", TOKEN)
            .current_dir(path)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(process.stderr.take().unwrap())
            .lines()
            .map_while(Result::ok);
        let url = lines
            .find_map(|line| Some(line.split_once("listening on ")?.1.to_owned()))
            .expect("the daemon did not start");
        let log = Arc::new(Mutex::new(String::new()));
        let kept = Arc::clone(&log);
        std::thread::spawn(move || lines.for_each(|line| *kept.lock().unwrap() += &line));
        Self {
            daemon: Running(process),
            url,
            home,
            #[cfg(target_os = "macos")]
            log,
        }
    }

    /// The daemon gets no chance to clean up.
    #[cfg(target_os = "macos")]
    fn restart(self) -> Self {
        let Self { daemon, home, .. } = self;
        drop(daemon);
        Self::start_in(home)
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let answer = reqwest::Client::new()
            .request(method, format!("{}/api/mac{path}", self.url))
            .bearer_auth(TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap();
        (answer.status(), answer.json().await.unwrap())
    }

    #[cfg(target_os = "macos")]
    async fn awake(&self) -> KeepAwake {
        let (status, body) = self.call(Method::GET, "/awake", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_value(body).unwrap()
    }

    #[cfg(target_os = "macos")]
    async fn stay_awake(&self, choice: &str) -> StatusCode {
        self.call(Method::PUT, "/awake", json!({ "choice": choice }))
            .await
            .0
    }

    async fn stop(&self, pid: u32, started_ms: u64, force: bool) -> (StatusCode, Value) {
        let body = json!({"pid": pid, "started_ms": started_ms, "force": force});
        self.call(Method::POST, "/stop", body).await
    }

    #[cfg(target_os = "macos")]
    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.home.path().join(file)).unwrap_or_default()
    }

    #[cfg(target_os = "macos")]
    fn write(&self, file: &str, content: &str) {
        fs::write(self.home.path().join(file), content).unwrap();
    }
}

#[cfg(target_os = "macos")]
async fn eventually(mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(15), "timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn started_ms(pid: u32) -> u64 {
    cockpit::live::process_start_ms(pid as i32).unwrap()
}

fn is_alive(pid: &str) -> bool {
    pid.trim()
        .parse()
        .is_ok_and(|pid| cockpit::live::process_start_ms(pid).is_some())
}

#[tokio::test]
async fn everything_needs_the_token() {
    let mac = Mac::start();
    for (method, path) in [
        (Method::GET, ""),
        (Method::GET, "/awake"),
        (Method::PUT, "/awake"),
        (Method::POST, "/stop"),
        (Method::GET, "/clipboard"),
        (Method::PUT, "/clipboard"),
    ] {
        let request = reqwest::Client::new().request(method, format!("{}/api/mac{path}", mac.url));
        assert_eq!(
            request.send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn stays_awake_across_restarts_until_told_otherwise() {
    let mac = Mac::start();
    assert_eq!(mac.awake().await, KeepAwake::default());
    assert_eq!(mac.stay_awake("one_hour").await, StatusCode::OK);
    let awake = mac.awake().await;
    let left = awake.until_ms.unwrap() - cockpit::state::now_ms();
    assert!(awake.choice == AwakeFor::OneHour && left <= 3_600_000 && left > 3_590_000);
    eventually(|| is_alive(&mac.read("caffeinate.pid"))).await;
    assert_eq!(mac.read("args"), format!("-i -w {}\n", mac.daemon.0.id()));

    let first = mac.read("caffeinate.pid");
    let mac = mac.restart();
    eventually(|| !is_alive(&first)).await;
    eventually(|| mac.read("caffeinate.pid") != first && is_alive(&mac.read("caffeinate.pid")))
        .await;
    assert_eq!(mac.awake().await, awake);

    // Another choice leaves the one process alone.
    let pid = mac.read("caffeinate.pid");
    assert_eq!(mac.stay_awake("until_off").await, StatusCode::OK);
    assert_eq!(mac.awake().await.until_ms, None);
    assert_eq!(mac.stay_awake("off").await, StatusCode::OK);
    eventually(|| !is_alive(&pid)).await;
    assert_eq!(mac.read("caffeinate.pid"), pid);
    assert_eq!(
        mac.stay_awake("forever").await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn staying_awake_ends_by_itself() {
    let mac = Mac::start();
    mac.write("battery", EMPTY);
    assert_eq!(mac.stay_awake("until_off").await, StatusCode::BAD_REQUEST);
    mac.write("battery", PLUGGED);
    assert_eq!(mac.stay_awake("until_off").await, StatusCode::OK);
    mac.write("battery", EMPTY);
    let mac = mac.restart();
    let ended = |awake: KeepAwake| (awake.choice, awake.ended);
    while mac.awake().await.choice != AwakeFor::Off {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let low = (AwakeFor::Off, Some(AwakeEnd::LowBattery));
    assert_eq!(ended(mac.awake().await), low);

    mac.write("battery", PLUGGED);
    mac.write(
        "state/awake.json",
        r#"{"choice":"four_hours","until_ms":1000,"ended":null}"#,
    );
    let mac = mac.restart();
    while mac.awake().await.choice != AwakeFor::Off {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(mac.awake().await, KeepAwake::default());

    fake(mac.home.path(), "caffeinate", "exit 1");
    assert_eq!(mac.stay_awake("until_off").await, StatusCode::OK);
    while mac.awake().await.choice != AwakeFor::Off {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        ended(mac.awake().await),
        (AwakeFor::Off, Some(AwakeEnd::Failed))
    );
}

#[tokio::test]
async fn lists_and_stops_only_what_is_the_users() {
    let mac = Mac::start();
    let port = {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        free.local_addr().unwrap().port()
    };
    #[cfg(target_os = "macos")]
    let nc = "/usr/bin/nc";
    #[cfg(target_os = "linux")]
    let nc = "nc";
    let server = Command::new(nc)
        .args(["-l", "127.0.0.1", &port.to_string()])
        .current_dir(mac.home.path().join("w/app"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut server = Running(server);
    let pid = server.0.id();
    let listed = async || {
        let (_, body) = mac.call(Method::GET, "", Value::Null).await;
        let status: MacStatus = serde_json::from_value(body).unwrap();
        assert!(status.battery.unwrap().charging && status.disk_free < status.disk_total);
        assert!(!status.busiest.is_empty() && status.busiest.len() <= 6);
        assert!(
            status
                .servers
                .iter()
                .all(|p| p.pid != mac.daemon.0.id() as i32)
        );
        status.servers.into_iter().find(|p| p.pid == pid as i32)
    };
    let start = Instant::now();
    let found = loop {
        if let Some(found) = listed().await {
            break found;
        }
        assert!(start.elapsed() < Duration::from_secs(15));
    };
    assert!(matches!(found.name.as_str(), "nc" | "nc.openbsd"));
    assert_eq!(found.ports, vec![port]);
    assert_eq!(found.folder.as_deref(), Some("~/w/app"));
    assert_eq!(
        (found.started_ms, found.kept),
        (Some(started_ms(pid)), None)
    );

    // The pid of another process by now.
    let (_, answer) = mac.stop(pid, started_ms(pid) - 1, false).await;
    assert_eq!(answer["gone"], true);
    assert!(server.0.try_wait().unwrap().is_none());
    // Killing takes a request to end first.
    let (status, _) = mac.stop(pid, started_ms(pid), true).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, answer) = mac.stop(pid, started_ms(pid), false).await;
    assert_eq!((status, &answer["gone"]), (StatusCode::OK, &json!(true)));
    server.0.wait().unwrap();

    let stubborn = Command::new("/bin/sh")
        .args(["-c", "trap '' TERM; echo; while :; do sleep 0.1; done"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stubborn = Running(stubborn);
    let mut line = String::new();
    let mut output = BufReader::new(stubborn.0.stdout.take().unwrap());
    output.read_line(&mut line).unwrap();
    let pid = stubborn.0.id();
    let (_, answer) = mac.stop(pid, started_ms(pid), false).await;
    assert_eq!(answer["gone"], false);
    let (_, answer) = mac.stop(pid, started_ms(pid), true).await;
    assert_eq!(answer["gone"], true);

    // The daemon, what started it, and what it has started.
    #[cfg(target_os = "macos")]
    let protected = {
        mac.stay_awake("until_off").await;
        eventually(|| is_alive(&mac.read("caffeinate.pid"))).await;
        let child: u32 = mac.read("caffeinate.pid").trim().parse().unwrap();
        [mac.daemon.0.id(), std::process::id(), child]
    };
    #[cfg(target_os = "linux")]
    let protected = [mac.daemon.0.id(), std::process::id()];
    for pid in protected {
        let (status, _) = mac.stop(pid, started_ms(pid), false).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(is_alive(&pid.to_string()));
    }
    for pid in [0, 1, -1] {
        let body = json!({"pid": pid, "started_ms": 0});
        let (status, _) = mac.call(Method::POST, "/stop", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn the_clipboard_goes_both_ways() {
    let mac = Mac::start();
    let get = || mac.call(Method::GET, "/clipboard", Value::Null);
    let put = |text: String| mac.call(Method::PUT, "/clipboard", json!({ "text": text }));
    let text = "gr\u{fc}n \u{1f408} secret-word\n\n";
    assert_eq!(put(text.into()).await.0, StatusCode::OK);
    assert_eq!(
        (mac.read("clipboard").as_str(), mac.read("locale").as_str()),
        (text, "en_US.UTF-8\n")
    );

    mac.write("kind", "7 text\n");
    mac.write("locale", "");
    let (status, answer) = get().await;
    assert_eq!(
        (status, answer["text"].as_str()),
        (StatusCode::OK, Some(text))
    );
    assert_eq!(mac.read("locale"), "en_US.UTF-8\n");

    for (kind, refused) in [
        ("8 concealed\n", StatusCode::FORBIDDEN),
        ("9 none\n", StatusCode::BAD_REQUEST),
        ("", StatusCode::BAD_REQUEST),
    ] {
        mac.write("kind", kind);
        let (status, answer) = get().await;
        assert_eq!((status, answer["text"].as_str()), (refused, None));
    }
    // Something is copied while the text is read.
    fake(
        mac.home.path(),
        "osascript",
        "echo x >> looks; echo \"$(wc -l < looks) text\"",
    );
    assert_eq!(get().await.0, StatusCode::CONFLICT);
    fake(mac.home.path(), "osascript", "echo 7 text");

    let most = protocol::MAX_CLIPBOARD_BYTES;
    // Escaped, it takes six bytes for one.
    assert_eq!(put("\u{1}".repeat(most)).await.0, StatusCode::OK);
    assert_eq!(get().await.1["text"].as_str().unwrap().len(), most);
    assert_eq!(
        put("x".repeat(most + 1)).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(mac.read("clipboard").len(), most);
    mac.write("clipboard", &"x".repeat(most + 1));
    assert_eq!(get().await.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(put(String::new()).await.0, StatusCode::BAD_REQUEST);

    assert!(!mac.log.lock().unwrap().contains("secret-word"));
    let state = fs::read_dir(mac.home.path().join("state")).unwrap();
    for file in state
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
    {
        assert!(!fs::read_to_string(file).unwrap().contains("secret-word"));
    }
}
