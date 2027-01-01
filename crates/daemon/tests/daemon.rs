//! Drives the real binary over HTTP and WebSockets, with a fake `claude` and temp dirs.

use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::{SinkExt, StreamExt};
use protocol::{
    About, Activity, ActivityState, ChatEvent, ChatFrame, ContextUsage, DashboardEvent, FolderInfo,
    HistoryBody, HistoryPage, Job, Listing, LiveMessage, MAX_JOBS, NewSession, Place,
    PromptOptions, Prompts, Question, QuestionOutcome, RunFlag, RunState, SessionSummary, TaskInfo,
    TaskKind, TaskState, TerminalEvent, TerminalInfo, UpdateStatus, UpdateStep, UsageSnapshot,
    WS_PROTOCOL, Window, WorkingTask,
};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{self, Message, client::IntoClientRequest, http::HeaderValue},
};

const TOKEN: &str = "0123456789abcdef-test-token-0123456789";
const ORIGIN: &str = "https://cockpit.example";
const ID: &str = "2b1f7c3e-0c5e-4d83-9f0a-6a5b1d1c9e10";
const PATIENCE: Duration = Duration::from_secs(15);

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Cockpit {
    process: Child,
    address: String,
    home: TempDir,
    http: reqwest::Client,
    log: Arc<Mutex<String>>,
}

impl Drop for Cockpit {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn prepare() -> TempDir {
    let home = tempfile::tempdir().unwrap();
    for dir in [
        "Developer/app",
        "Developer/my_app",
        "Developer/.hidden",
        "outside",
        "cc",
        "ui",
        "state",
    ] {
        fs::create_dir_all(home.path().join(dir)).unwrap();
    }
    // These fixed ids stand for empty chats returned by POST before the first prompt.
    let mut chats = json!({});
    for (id, folder) in [
        (ID, "app"),
        ("3c2a8d4f-1d6f-4e94-8a1b-7b6c2e2daf21", "app"),
        ("5b1f7c3e-0c5e-4d83-9f0a-6a5b1d1c9e10", "my_app"),
    ] {
        chats[id] = json!({"folder":folder,"agent":"claude"});
    }
    fs::write(home.path().join("state/chats.json"), chats.to_string()).unwrap();
    trust_in_cli(home.path(), &["app", "my_app"]);
    let root = home.path().canonicalize().unwrap().join("Developer");
    let open = ["app", "my_app"].map(|f| json!({"name": f, "path": root.join(f), "open": true}));
    fs::write(
        home.path().join("state/folders.json"),
        json!({ "folders": open }).to_string(),
    )
    .unwrap();
    fs::write(home.path().join("Developer/build.log"), "log").unwrap();
    fs::write(home.path().join(".zshrc"), "PS1='ready> '\n").unwrap();
    std::os::unix::fs::symlink(
        home.path().join("outside"),
        home.path().join("Developer/escape"),
    )
    .unwrap();
    home
}

/// Records folders as trusted the way the CLI does.
fn trust_in_cli(home: &Path, folders: &[&str]) {
    let root = home.canonicalize().unwrap().join("Developer");
    let projects: serde_json::Map<_, _> = folders
        .iter()
        .map(|f| {
            (
                root.join(f).to_str().unwrap().to_owned(),
                json!({"hasTrustDialogAccepted": true}),
            )
        })
        .collect();
    let state = json!({"oauthAccount": {"x": "secret"}, "projects": projects});
    fs::write(home.join("cc/.claude.json"), state.to_string()).unwrap();
}

impl Cockpit {
    fn start() -> Self {
        Self::start_in(prepare())
    }

    fn start_in(home: TempDir) -> Self {
        Self::start_with(home, &[])
    }

    /// Terminals outlive their sockets by this many minutes.
    fn keeping_terminals(minutes: &str) -> Self {
        Self::start_with(prepare(), &[("COCKPIT_TERMINAL_KEEP_MINUTES", minutes)])
    }

    fn start_with(home: TempDir, settings: &[(&str, &str)]) -> Self {
        // With the limit on open files that launchd sets.
        let mut process = Command::new("/bin/sh")
            .args(["-c", "ulimit -Sn 256; exec \"$0\""])
            .arg(env!("CARGO_BIN_EXE_cockpit"))
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("CLAUDECODE", "1")
            .env("WATCH_ROOT", home.path().join("Developer"))
            .env("CLAUDE_DIR", home.path().join("cc"))
            .env(
                "CLAUDE_BIN",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-claude.sh"),
            )
            .env("CLAUDE_PERMISSION_MODE", "acceptEdits")
            // Never the real one, whose configuration it could change.
            .env("TAILSCALE_BIN", "/nonexistent/tailscale")
            .env("COCKPIT_STATE_DIR", home.path().join("state"))
            // Its folder is read only, which would keep the temporary one from going away.
            .env("COCKPIT_COMMIT_CHECK", "off")
            .env("UI_DIR", home.path().join("ui"))
            .env("BIND_ADDR", "127.0.0.1:0")
            .env("ALLOWED_ORIGIN", ORIGIN)
            .env("AGENT_AUTH_TOKEN", TOKEN)
            .envs(settings.iter().copied())
            .current_dir(home.path())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(process.stderr.take().unwrap()).lines();
        let address = log
            .by_ref()
            .map_while(Result::ok)
            .find_map(|line| {
                line.split_once("listening on http://")
                    .map(|(_, a)| a.to_owned())
            })
            .expect("the daemon did not start");
        // Keeps the pipe from filling up, and checks what must never be logged.
        let kept = Arc::new(Mutex::new(String::new()));
        let lines = Arc::clone(&kept);
        std::thread::spawn(move || {
            for line in log.map_while(Result::ok) {
                assert!(!line.contains(TOKEN), "token in the log");
                *lines.lock().unwrap() += &format!("{line}\n");
            }
        });
        Self {
            process,
            address,
            home,
            http: reqwest::Client::new(),
            log: kept,
        }
    }

    fn restart(mut self) -> Self {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let home = std::mem::replace(&mut self.home, tempfile::tempdir().unwrap());
        Self::start_in(home)
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.home.path().canonicalize().unwrap().join(relative)
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.http
            .get(self.url(path))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
    }

    async fn json<T: serde::de::DeserializeOwned>(&self, path: &str) -> T {
        let res = self.get(path).await;
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        res.json().await.unwrap()
    }

    async fn history(&self, id: &str) -> HistoryPage {
        self.json(&format!("/api/sessions/{id}/history")).await
    }

    async fn ws(&self, path: &str) -> Ws {
        self.try_ws(path, Some(TOKEN), None).await.unwrap()
    }

    async fn try_ws(
        &self,
        path: &str,
        token: Option<&str>,
        origin: Option<&str>,
    ) -> Result<Ws, tungstenite::Error> {
        let mut req = format!("ws://{}{path}", self.address)
            .into_client_request()
            .unwrap();
        let protocols = match token {
            Some(token) => format!("{WS_PROTOCOL}, bearer.{token}"),
            None => WS_PROTOCOL.to_owned(),
        };
        let headers = req.headers_mut();
        headers.insert("sec-websocket-protocol", protocols.parse().unwrap());
        if let Some(origin) = origin {
            headers.insert("origin", HeaderValue::from_str(origin).unwrap());
        }
        let (ws, res) = connect_async(req).await?;
        assert_eq!(res.headers()["sec-websocket-protocol"], WS_PROTOCOL);
        Ok(ws)
    }

    async fn chat(&self, id: &str) -> Ws {
        self.ws(&format!("/ws/chat/{id}")).await
    }

    async fn wait_for_file(&self, relative: &str) {
        let path = self.path(relative);
        eventually(|| path.exists()).await;
    }

    /// Writes a transcript for `folder` and returns its path.
    fn write_transcript(&self, folder: &str, id: &str, lines: &[Value]) -> PathBuf {
        let cwd = self.path(&format!("Developer/{folder}"));
        let encoded: String = cwd
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let dir = self.path("cc").join("projects").join(encoded);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.jsonl"));
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        fs::write(&path, text).unwrap();
        path
    }

    fn user(&self, folder: &str, text: &str) -> Value {
        json!({"type":"user","message":{"content":text},"origin":{"kind":"human"},
               "cwd": self.path(&format!("Developer/{folder}"))})
    }
}

async fn eventually(mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < PATIENCE, "timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn next(ws: &mut Ws) -> Message {
    loop {
        match timeout(PATIENCE, ws.next())
            .await
            .expect("no message")
            .expect("closed")
            .unwrap()
        {
            Message::Ping(_) | Message::Pong(_) => {}
            message => return message,
        }
    }
}

async fn any_frame(ws: &mut Ws) -> ChatFrame {
    serde_json::from_str(next(ws).await.to_text().unwrap()).unwrap()
}

/// The next frame, leaving out what is at work, which comes at any time.
async fn frame(ws: &mut Ws) -> ChatFrame {
    loop {
        let frame = any_frame(ws).await;
        if !matches!(frame.event, ChatEvent::Working { .. }) {
            return frame;
        }
    }
}

async fn send(ws: &mut Ws, value: Value) {
    ws.send(Message::text(value.to_string())).await.unwrap();
}

async fn prompt(ws: &mut Ws, folder: &str, text: &str) {
    send(ws, json!({"type":"prompt","folder":folder,"text":text})).await;
}

async fn idle_hello(ws: &mut Ws) {
    let first = frame(ws).await;
    assert_eq!(
        (first.run_id, first.event),
        (
            0,
            ChatEvent::Status {
                state: RunState::Idle
            }
        )
    );
}

/// Frames up to and including the run's final `idle`.
async fn whole_run(ws: &mut Ws) -> Vec<ChatFrame> {
    let mut frames = Vec::new();
    loop {
        let frame = frame(ws).await;
        let last = frame.event
            == ChatEvent::Status {
                state: RunState::Idle,
            };
        frames.push(frame);
        if last {
            return frames;
        }
    }
}

fn text_of(frames: &[ChatFrame]) -> String {
    frames
        .iter()
        .filter_map(|f| match &f.event {
            ChatEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn assert_ordered(frames: &[ChatFrame]) {
    assert!(frames[0].run_id > 0);
    assert!(
        frames
            .windows(2)
            .all(|w| w[0].run_id == w[1].run_id && w[0].seq < w[1].seq)
    );
}

fn done(frames: &[ChatFrame]) -> (bool, bool) {
    match frames[frames.len() - 2].event {
        ChatEvent::Done {
            is_error, aborted, ..
        } => (is_error, aborted),
        ref other => panic!("expected done, got {other:?}"),
    }
}

fn rejected(result: Result<Ws, tungstenite::Error>) -> u16 {
    match result {
        Err(tungstenite::Error::Http(res)) => res.status().as_u16(),
        other => panic!("expected a refusal, got {:?}", other.map(|_| "a socket")),
    }
}

#[tokio::test]
async fn folders_and_sessions() {
    let cockpit = Cockpit::start();
    let folders: Vec<FolderInfo> = cockpit.json("/api/folders").await;
    let names: Vec<_> = folders.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["app", "my_app"]);

    let me = std::process::id();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    fs::create_dir(cockpit.path("cc/sessions")).unwrap();
    fs::write(
        cockpit.path(&format!("cc/sessions/{me}.json")),
        session_file(
            json!({"pid":me,"sessionId":ID,"cwd":cockpit.path("Developer/my_app"),"status":"busy",
                   "startedAt":now.as_millis() as u64}),
        ),
    )
    .unwrap();
    cockpit.write_transcript(
        "my_app",
        ID,
        &[
            cockpit.user(
                "my_app",
                "<ide_opened_file>x</ide_opened_file>Fix the build",
            ),
            json!({"type":"assistant","message":{"content":[{"type":"text","text":"ok"}]}}),
        ],
    );
    let folders: Vec<FolderInfo> = cockpit.json("/api/folders").await;
    assert_eq!(folders[0].name, "my_app");
    assert_eq!((folders[0].session_count, folders[0].running), (1, true));
    assert!(folders[0].last_activity_ms.is_some() && !folders[1].running);

    let sessions: Vec<SessionSummary> = cockpit.json("/api/folders/my_app/sessions").await;
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        (sessions[0].title.as_str(), sessions[0].message_count),
        ("Fix the build", 2)
    );
    assert!(sessions[0].open_elsewhere && sessions[0].running);
    let none: Vec<SessionSummary> = cockpit.json("/api/folders/app/sessions").await;
    assert!(none.is_empty());

    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "my_app", "hi").await;
    let ChatEvent::Error { message } = frame(&mut ws).await.event else {
        panic!()
    };
    assert!(message.contains("open in another"));

    let created = cockpit
        .http
        .post(cockpit.url("/api/folders/app/sessions"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let created: NewSession = created.json().await.unwrap();
    assert_eq!(
        (created.folder.as_str(), created.session_id.len()),
        ("app", 36)
    );
    assert!(cockpit.history(&created.session_id).await.items.is_empty());
}

#[tokio::test]
async fn paths_cannot_escape() {
    let cockpit = Cockpit::start();
    for name in [
        "..",
        "%2e%2e",
        "..%2Foutside",
        "%2Fetc",
        "escape",
        "build.log",
        ".hidden",
        "app%2F..",
        "missing",
        "app%00",
    ] {
        let status = cockpit
            .get(&format!("/api/folders/{name}/sessions"))
            .await
            .status();
        assert!(matches!(status.as_u16(), 400 | 404), "{name}: {status}");
        // The client itself resolves `..`, which makes this the address of the home folder's files.
        if !matches!(name, ".." | "%2e%2e") {
            let files = cockpit.get(&format!("/api/folders/{name}/files")).await;
            assert!(matches!(files.status().as_u16(), 400 | 404), "{name}");
        }
        let refused = cockpit
            .try_ws(&format!("/ws/terminal?folder={name}"), Some(TOKEN), None)
            .await;
        assert_eq!(rejected(refused), 404, "{name}");
    }
    for id in [
        "..%2F..%2Fsecret",
        "x",
        "2B1F7C3E-0C5E-4D83-9F0A-6A5B1D1C9E10",
    ] {
        let status = cockpit
            .get(&format!("/api/sessions/{id}/history"))
            .await
            .status();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            rejected(
                cockpit
                    .try_ws(&format!("/ws/chat/{id}"), Some(TOKEN), None)
                    .await
            ),
            400
        );
    }
    fs::write(cockpit.path("secret.txt"), "secret").unwrap();
    for path in ["/%2e%2e/secret.txt", "/..%2fsecret.txt"] {
        let res = cockpit.http.get(cockpit.url(path)).send().await.unwrap();
        assert!(!res.text().await.unwrap().contains("secret"));
    }
}

#[tokio::test]
async fn host_kind_controls_mac_features_and_messages() {
    for (settings, host, label) in [
        (&[][..], "mac", "the Mac"),
        (&[("COCKPIT_HOST", "server")][..], "server", "the server"),
    ] {
        let cockpit = Cockpit::start_with(prepare(), settings);
        let health = cockpit.json::<Value>("/api/health").await;
        assert_eq!(health["host"], host);
        let previews = cockpit.json::<protocol::Previews>("/api/previews").await;
        assert!(previews.problem.unwrap().contains(label));
        let path = format!("/api/sessions/{ID}/picture?folder=app&name=missing.png");
        let (code, body) = cockpit.job_request(Method::GET, &path, json!(null)).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(body["error"].as_str().unwrap().contains(label), "{body}");

        assert_eq!(cockpit.get("/api/update").await.status(), StatusCode::OK);
        if host == "mac" {
            assert_eq!(cockpit.get("/api/mac/awake").await.status(), StatusCode::OK);
            continue;
        }
        for (method, path) in [
            (Method::GET, "/api/wake"),
            (Method::PUT, "/api/wake"),
            (Method::GET, "/api/mac/awake"),
            (Method::PUT, "/api/mac/awake"),
            (Method::GET, "/api/mac/clipboard"),
            (Method::PUT, "/api/mac/clipboard"),
            (Method::GET, "/api/screen"),
            (Method::PUT, "/api/update"),
        ] {
            let (status, body) = cockpit.job_request(method, path, json!(null)).await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{path}");
            assert!(
                body["error"].as_str().unwrap().contains("the server"),
                "{path}"
            );
        }
        assert_eq!(
            rejected(cockpit.try_ws("/ws/screen", None, None).await),
            401
        );
        let socket = cockpit.try_ws("/ws/screen", Some(TOKEN), None).await;
        assert_eq!(rejected(socket), 501);
    }
}

#[tokio::test]
async fn every_route_needs_the_token() {
    let cockpit = Cockpit::start();
    let health = cockpit
        .http
        .get(cockpit.url("/api/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);

    let history = format!("/api/sessions/{ID}/history");
    let upload = format!("/api/uploads/{ID}");
    let btw = format!("/api/sessions/{ID}/btw");
    for (method, path) in [
        (Method::GET, "/api"),
        (Method::GET, "/api/usage"),
        (Method::GET, "/api/options"),
        (Method::GET, "/api/folders"),
        (Method::GET, "/api/folders/app/sessions"),
        (Method::POST, "/api/folders/app/sessions"),
        (Method::POST, "/api/folders/app/trust"),
        (Method::GET, "/api/folders/app/files?q=x"),
        (Method::POST, "/api/folders/app/search"),
        (Method::POST, "/api/folders"),
        (Method::DELETE, "/api/folders/app"),
        (Method::GET, "/api/browse"),
        (Method::GET, "/api/files"),
        (Method::GET, "/api/files/preview?path=/x"),
        (Method::POST, "/api/files/ticket"),
        (Method::POST, "/api/files/upload?path=/x&name=x"),
        (Method::POST, "/api/files/folder"),
        (Method::POST, "/api/files/rename"),
        (Method::POST, "/api/files/trash"),
        (Method::GET, "/api/prompts"),
        (Method::PUT, "/api/prompts"),
        (Method::GET, "/api/jobs"),
        (Method::POST, "/api/jobs"),
        (Method::DELETE, "/api/jobs/1"),
        (Method::POST, "/api/jobs/1/run"),
        (Method::GET, "/api/wake"),
        (Method::PUT, "/api/wake"),
        (Method::GET, "/api/terminals"),
        (Method::DELETE, "/api/terminals/x"),
        (Method::GET, "/api/push"),
        (Method::POST, "/api/push"),
        (Method::DELETE, "/api/push"),
        (Method::POST, "/api/push/test"),
        (Method::GET, "/api/devices"),
        (Method::POST, "/api/devices"),
        (Method::DELETE, "/api/devices"),
        (Method::DELETE, "/api/devices/this"),
        (Method::GET, history.as_str()),
        (Method::POST, btw.as_str()),
        (Method::POST, "/api/uploads"),
        (Method::POST, "/api/hooks/permission?entrypoint=cli"),
        (Method::GET, upload.as_str()),
        (Method::DELETE, upload.as_str()),
        (Method::GET, "/api/screen"),
        (Method::GET, "/api/storage"),
        (Method::POST, "/api/storage/measure"),
        (Method::POST, "/api/storage/clear"),
        (Method::GET, "/api/unknown"),
        (Method::DELETE, "/api/folders"),
        (Method::GET, "/ws/events"),
        (Method::GET, "/ws/unknown"),
    ] {
        for token in [
            None,
            Some("wrong"),
            Some("0123456789abcdef-test-token-012345678"),
            Some("device-0123456789abcdef"),
        ] {
            let mut req = cockpit.http.request(method.clone(), cockpit.url(path));
            if let Some(token) = token {
                req = req.bearer_auth(token);
            }
            let res = req.send().await.unwrap();
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
            assert!(res.json::<Value>().await.unwrap()["error"].is_string());
        }
    }
    for path in [
        format!("/ws/chat/{ID}"),
        "/ws/terminal".into(),
        format!("/ws/terminal?id={ID}"),
        "/ws/events".into(),
    ] {
        assert_eq!(rejected(cockpit.try_ws(&path, None, None).await), 401);
        assert_eq!(
            rejected(cockpit.try_ws(&path, Some("wrong"), None).await),
            401
        );
        let evil = cockpit
            .try_ws(&path, Some(TOKEN), Some("https://evil.example"))
            .await;
        assert_eq!(rejected(evil), 403);
        cockpit
            .try_ws(&path, Some(TOKEN), Some(ORIGIN))
            .await
            .unwrap();
        let same = format!("https://{}", cockpit.address);
        cockpit
            .try_ws(&path, Some(TOKEN), Some(&same))
            .await
            .unwrap();
    }

    let missing = cockpit.get("/api/unknown").await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert!(missing.json::<Value>().await.unwrap()["error"].is_string());
    let wrong_method = cockpit
        .http
        .delete(cockpit.url("/api/folders"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);
    let bad_query = cockpit.get(&format!("{history}?limit=x")).await;
    assert_eq!(bad_query.status(), StatusCode::BAD_REQUEST);
    assert!(bad_query.json::<Value>().await.unwrap()["error"].is_string());
}

impl Cockpit {
    async fn call(&self, token: &str, method: Method, path: &str, body: Value) -> (u16, Value) {
        // With a connection of its own, as another device has.
        let req = reqwest::Client::new().request(method, self.url(path));
        let res = req.bearer_auth(token).json(&body).send().await.unwrap();
        let status = res.status().as_u16();
        (status, res.json().await.unwrap_or_default())
    }

    async fn new_device(&self, name: &str) -> (String, String) {
        let body = json!({"name": name});
        let (status, made) = self.call(TOKEN, Method::POST, "/api/devices", body).await;
        assert_eq!(status, 201, "{made}");
        let part = |key: &str| made[key].as_str().unwrap().to_owned();
        (part("id"), part("token"))
    }

    async fn usage_with(&self, token: &str) -> u16 {
        let got = self.call(token, Method::GET, "/api/usage", Value::Null);
        got.await.0
    }
}

/// The socket ends without waiting for a ping or the like.
async fn is_cut(ws: &mut Ws) {
    let end = async { while let Some(Ok(_)) = ws.next().await {} };
    timeout(Duration::from_secs(3), end)
        .await
        .expect("still open");
}

#[tokio::test]
async fn a_device_is_signed_out_alone_and_at_once() {
    let cockpit = Cockpit::start();
    let (ipad, ipad_token) = cockpit.new_device(" iPad\n app ").await;
    let (mac, mac_token) = cockpit.new_device("Mac \u{b7} Safari").await;
    assert!(ipad_token.starts_with("device-") && ipad_token.len() == 71);
    assert_ne!(ipad_token, mac_token);

    let devices = Method::GET;
    let (_, list) = cockpit
        .call(&mac_token, devices, "/api/devices", Value::Null)
        .await;
    let list: Vec<protocol::DeviceInfo> = serde_json::from_value(list).unwrap();
    let seen: Vec<_> = list
        .iter()
        .map(|d| (d.id.as_str(), d.name.as_str(), d.is_this, d.is_active))
        .collect();
    let expected = [
        (mac.as_str(), "Mac \u{b7} Safari", true, true),
        (ipad.as_str(), "iPad app", false, true),
    ];
    assert_eq!(seen, expected);

    // A device cannot make itself another way in.
    let body = json!({"name": "x"});
    let (status, _) = cockpit
        .call(&ipad_token, Method::POST, "/api/devices", body)
        .await;
    assert_eq!(status, 403);
    for bad in [
        json!({"name": " "}),
        json!({"name": "x".repeat(61)}),
        json!({}),
    ] {
        let (status, answer) = cockpit.call(TOKEN, Method::POST, "/api/devices", bad).await;
        assert!((400..=422).contains(&status) && answer["error"].is_string());
    }

    let chat = format!("/ws/chat/{ID}");
    let paths = ["/ws/events", &chat, "/ws/terminal"];
    let mut cut = Vec::new();
    let mut kept = Vec::new();
    for path in paths {
        let mut ws = cockpit.try_ws(path, Some(&ipad_token), None).await.unwrap();
        next(&mut ws).await;
        cut.push(ws);
        let mut ws = cockpit.try_ws(path, Some(&mac_token), None).await.unwrap();
        next(&mut ws).await;
        kept.push(ws);
    }
    let wanted = json!({"path": cockpit.path("Developer/build.log")});
    let mut tickets = Vec::new();
    for token in [&ipad_token, &mac_token] {
        let wanted = wanted.clone();
        let (_, ticket) = cockpit
            .call(token, Method::POST, "/api/files/ticket", wanted)
            .await;
        tickets.push(cockpit.url(ticket["url"].as_str().unwrap()));
    }
    let open = async |url: &String| cockpit.http.get(url).send().await.unwrap().status();
    assert_eq!(open(&tickets[0]).await, StatusCode::OK);

    let path = format!("/api/devices/{ipad}");
    let (status, left) = cockpit
        .call(&mac_token, Method::DELETE, &path, Value::Null)
        .await;
    assert_eq!((status, left.as_array().unwrap().len()), (200, 1));
    for ws in &mut cut {
        is_cut(ws).await;
    }
    assert_eq!(cockpit.usage_with(&ipad_token).await, 401);
    let again = cockpit.try_ws("/ws/events", Some(&ipad_token), None).await;
    assert_eq!(rejected(again), 401);
    assert_eq!(open(&tickets[0]).await, StatusCode::NOT_FOUND);
    let (status, _) = cockpit
        .call(&mac_token, Method::DELETE, &path, Value::Null)
        .await;
    assert_eq!(status, 404);

    // Nobody else notices. Its terminal goes on, as when a device goes away.
    assert_eq!(open(&tickets[1]).await, StatusCode::OK);
    for ws in &mut kept {
        ws.send(Message::Ping(Default::default())).await.unwrap();
        while !matches!(
            timeout(PATIENCE, ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            Message::Pong(_)
        ) {}
    }
    let terminals: Vec<TerminalInfo> = cockpit.json("/api/terminals").await;
    assert_eq!(terminals.len(), 2);

    // Also when it does so by itself, and with all others.
    let (status, _) = cockpit
        .call(&mac_token, Method::DELETE, "/api/devices/this", Value::Null)
        .await;
    assert_eq!(status, 200);
    assert_eq!(cockpit.usage_with(&mac_token).await, 401);
    let (_, one) = cockpit.new_device("one").await;
    let (_, two) = cockpit.new_device("two").await;
    let (_, left) = cockpit
        .call(&one, Method::DELETE, "/api/devices", Value::Null)
        .await;
    assert_eq!(left[0]["name"], "one");
    assert_eq!(cockpit.usage_with(&one).await, 200);
    assert_eq!(cockpit.usage_with(&two).await, 401);
    assert_eq!(cockpit.usage_with(TOKEN).await, 200);
    let log = cockpit.log.lock().unwrap();
    assert!(!log.contains("device-"), "{log}");
}

/// The answer to the first attempt may have been lost.
#[tokio::test]
async fn asking_twice_for_a_device_makes_one_entry() {
    let cockpit = Cockpit::start();
    let token = format!("device-{}", "0a".repeat(32));
    let body = json!({"name": "iPad", "token": token});
    let mut ids = Vec::new();
    for _ in 0..2 {
        let (status, made) = cockpit
            .call(TOKEN, Method::POST, "/api/devices", body.clone())
            .await;
        assert_eq!((status, &made["token"]), (201, &json!(token)));
        ids.push(made["id"].clone());
    }
    assert_eq!(ids[0], ids[1]);
    let list: Vec<Value> = cockpit.json("/api/devices").await;
    assert_eq!(list.len(), 1);

    // One more time without room on the disk does not sign out who is in already.
    let state = cockpit.path("state");
    let set = |mode| fs::set_permissions(&state, fs::Permissions::from_mode(mode)).unwrap();
    set(0o500);
    let (status, _) = cockpit
        .call(TOKEN, Method::POST, "/api/devices", body)
        .await;
    set(0o700);
    assert_eq!(status, 500);
    assert_eq!(cockpit.usage_with(&token).await, 200);

    for bad in ["", "device-", "device-0a", &"0a".repeat(35), TOKEN] {
        let body = json!({"name": "iPad", "token": bad});
        let (status, _) = cockpit
            .call(TOKEN, Method::POST, "/api/devices", body)
            .await;
        assert_eq!(status, 400, "{bad:?}");
    }
}

/// `tailscale serve` can pass several clients on over one connection.
#[tokio::test]
async fn signing_out_over_a_shared_connection_is_answered() {
    let cockpit = Cockpit::start();
    let (ipad, ipad_token) = cockpit.new_device("iPad").await;
    let (_, mac_token) = cockpit.new_device("Mac").await;
    let mut stream = TcpStream::connect(&cockpit.address).await.unwrap();
    let mut ask = async |method: &str, path: &str, token: &str| {
        let head =
            format!("{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n");
        stream.write_all(head.as_bytes()).await.unwrap();
        let mut answer = vec![0; 4096];
        let read = timeout(PATIENCE, stream.read(&mut answer)).await;
        let read = read.unwrap().unwrap();
        String::from_utf8_lossy(&answer[..read]).into_owned()
    };
    let is = |answer: String, status: &str| assert!(answer.contains(status), "{answer}");
    is(ask("GET", "/api/usage", &ipad_token).await, " 200 ");
    let path = format!("/api/devices/{ipad}");
    is(ask("DELETE", &path, &mac_token).await, " 200 ");
    is(ask("GET", "/api/usage", &ipad_token).await, " 401 ");
    is(ask("GET", "/api/usage", &mac_token).await, " 200 ");
}

#[tokio::test]
async fn devices_are_kept_until_the_main_token_changes() {
    let cockpit = Cockpit::start();
    let (_, token) = cockpit.new_device("iPad").await;
    let file = cockpit.path("state/devices.json");
    let mode = fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let stored = fs::read_to_string(&file).unwrap();
    assert!(!stored.contains(&token) && !stored.contains(&token["device-".len()..]));
    assert!(!stored.contains(TOKEN));

    let mut cockpit = cockpit.restart();
    assert_eq!(cockpit.usage_with(&token).await, 200);

    let _ = cockpit.process.kill();
    let _ = cockpit.process.wait();
    let home = std::mem::replace(&mut cockpit.home, tempfile::tempdir().unwrap());
    let new = "fedcba9876543210-test-token-0123456789";
    let cockpit = Cockpit::start_with(home, &[("AGENT_AUTH_TOKEN", new)]);
    assert_eq!(cockpit.usage_with(&token).await, 401);
    assert_eq!(cockpit.usage_with(TOKEN).await, 401);
    assert_eq!(cockpit.usage_with(new).await, 200);
}

#[tokio::test]
async fn cross_origin_access() {
    let cockpit = Cockpit::start();
    let preflight = async |origin: &'static str| {
        cockpit
            .http
            .request(Method::OPTIONS, cockpit.url("/api/folders"))
            .header("origin", origin)
            .header("access-control-request-method", "GET")
            .header("access-control-request-headers", "authorization")
            .header("access-control-request-private-network", "true")
            .send()
            .await
            .unwrap()
    };
    let ok = preflight(ORIGIN).await;
    assert_eq!(ok.status(), StatusCode::OK);
    assert_eq!(ok.headers()["access-control-allow-origin"], ORIGIN);
    assert_eq!(ok.headers()["access-control-allow-private-network"], "true");
    assert!(
        ok.headers()["access-control-allow-methods"]
            .to_str()
            .unwrap()
            .contains("PUT")
    );
    assert!(
        ok.headers()["access-control-allow-headers"]
            .to_str()
            .unwrap()
            .contains("authorization")
    );
    assert!(
        !preflight("https://evil.example")
            .await
            .headers()
            .contains_key("access-control-allow-origin")
    );

    let denied = cockpit
        .http
        .get(cockpit.url("/api/folders"))
        .header("origin", ORIGIN)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(denied.headers()["access-control-allow-origin"], ORIGIN);
}

#[tokio::test]
async fn manifest_and_home_screen_follow_the_host() {
    let ui = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ui");
    for (kind, name, prefix) in [
        ("mac", "cockpit", ""),
        ("server", "cockpit Server", "server-"),
    ] {
        let home = prepare();
        let root = home.path().join("ui");
        fs::copy(ui.join("index.html"), root.join("index.html")).unwrap();
        let assets = ui.join("assets");
        fs::copy(
            assets.join("manifest.webmanifest"),
            root.join("manifest.webmanifest"),
        )
        .unwrap();
        fs::create_dir(root.join("icons")).unwrap();
        for entry in fs::read_dir(assets.join("icons")).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), root.join("icons").join(entry.file_name())).unwrap();
        }
        let cockpit = Cockpit::start_with(home, &[("COCKPIT_HOST", kind)]);
        let manifest: Value = cockpit.json("/manifest.webmanifest").await;
        assert_eq!(manifest["name"], name);
        assert_eq!(manifest["short_name"], name);
        assert_eq!(
            manifest["description"].as_str().unwrap().contains("Mac"),
            kind == "mac"
        );
        for icon in manifest["icons"].as_array().unwrap() {
            let src = icon["src"].as_str().unwrap();
            assert!(src.starts_with(&format!("/icons/{prefix}icon-")));
            assert_eq!(cockpit.get(src).await.status(), StatusCode::OK);
        }
        let html = cockpit.get("/").await.text().await.unwrap();
        assert!(html.contains(&format!(
            r#"name="apple-mobile-web-app-title" content="{name}""#
        )));
        let touch = format!("/icons/{prefix}apple-touch-icon.png");
        assert!(html.contains(&touch));
        let png = cockpit.get(&touch).await.bytes().await.unwrap();
        assert_eq!(&png[..], fs::read(assets.join(&touch[1..])).unwrap());
        assert_eq!(
            cockpit
                .get("/icons/apple-touch-icon.png")
                .await
                .bytes()
                .await
                .unwrap(),
            png
        );
    }
}

#[tokio::test]
async fn static_ui() {
    let cockpit = Cockpit::start();
    let get = async |path: &str| {
        cockpit
            .http
            .get(cockpit.url(path))
            .header("accept-encoding", "br")
            .send()
            .await
            .unwrap()
    };
    assert_eq!(get("/").await.status(), StatusCode::SERVICE_UNAVAILABLE);

    fs::write(
        cockpit.path("ui/index.html"),
        "<html><script type=\"module\">alert(1)</script></html>",
    )
    .unwrap();
    fs::write(cockpit.path("ui/app-0123456789abcdef.js"), "plain").unwrap();
    fs::write(cockpit.path("ui/app-0123456789abcdef.js.br"), "squeezed").unwrap();
    fs::write(cockpit.path("ui/xterm.js"), "x").unwrap();
    fs::write(cockpit.path("ui/sw.js"), "x").unwrap();
    for path in ["/", "/index.html", "/some/route"] {
        let res = get(path).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["cache-control"], "no-cache");
        let csp = res.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_owned();
        // printf 'alert(1)' | openssl dgst -sha256 -binary | base64
        assert!(
            csp.contains("'sha256-bhHHL3z2vDgxUt0W3dWQOrprscmda2Y5pLsLg4GF+pI='"),
            "{csp}"
        );
        assert!(csp.contains(&format!("wss://{}", cockpit.address)));
        assert!(csp.contains("frame-ancestors 'none'"));
    }
    let asset = get("/app-0123456789abcdef.js").await;
    assert!(
        asset.headers()["cache-control"]
            .to_str()
            .unwrap()
            .contains("immutable")
    );
    assert_eq!(asset.headers()["content-encoding"], "br");
    assert_eq!(asset.headers()["x-content-type-options"], "nosniff");
    assert_eq!(asset.text().await.unwrap(), "squeezed");
    assert_eq!(
        get("/xterm.js").await.headers()["cache-control"],
        "no-cache"
    );
    let worker = get("/sw.js").await;
    assert_eq!(worker.headers()["cache-control"], "no-cache");
    let csp = worker.headers()["content-security-policy"].to_str();
    assert!(csp.unwrap().contains("img-src 'self'"));
    assert_eq!(get("/missing.js").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn history_pages() {
    let cockpit = Cockpit::start();
    let lines: Vec<Value> = (0..25)
        .map(|i| cockpit.user("app", &format!("m{i}")))
        .collect();
    cockpit.write_transcript("app", ID, &lines);
    let all = cockpit.history(ID).await;
    assert_eq!((all.items.len(), all.prev_cursor), (25, None));
    assert_eq!(
        all.items[0].body,
        HistoryBody::User {
            text: "m0".into(),
            image_count: 0,
            images: vec![]
        }
    );

    let mut collected = Vec::new();
    let mut query = "limit=10".to_owned();
    loop {
        let page: HistoryPage = cockpit
            .json(&format!("/api/sessions/{ID}/history?{query}"))
            .await;
        collected.splice(0..0, page.items);
        let Some(cursor) = page.prev_cursor else {
            break;
        };
        query = format!("limit=10&before={cursor}");
    }
    assert_eq!(collected, all.items);
    let bad = cockpit
        .get(&format!("/api/sessions/{ID}/history?before=5"))
        .await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_run_streams_and_lands_in_history() {
    let cockpit = Cockpit::start();
    let mut events = cockpit.ws("/ws/events").await;
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "-starts with a dash").await;
    let frames = whole_run(&mut ws).await;
    assert_ordered(&frames);
    assert_eq!(
        frames[0].event,
        ChatEvent::Status {
            state: RunState::Running
        }
    );
    assert_eq!(
        frames[1].event,
        ChatEvent::UserMessage {
            text: "-starts with a dash".into(),
            images: vec![]
        }
    );
    assert!(matches!(frames[2].event, ChatEvent::Activity { .. }));
    assert_eq!(
        frames[3].event,
        ChatEvent::Model {
            model: "claude-test-1".into()
        }
    );
    assert_eq!(frames[4].event, ChatEvent::TextStart);
    assert_eq!(text_of(&frames), "Hello there");
    assert_eq!(done(&frames), (false, false));
    let count = |f: fn(&ChatEvent) -> bool| frames.iter().filter(|x| f(&x.event)).count();
    assert_eq!(count(|e| matches!(e, ChatEvent::TextStart)), 1);
    assert_eq!(count(|e| matches!(e, ChatEvent::ToolUse { .. })), 1);
    assert_eq!(count(|e| matches!(e, ChatEvent::ToolResult { .. })), 1);
    assert_eq!(count(|e| matches!(e, ChatEvent::UsageUpdate { .. })), 1);

    let args = fs::read_to_string(cockpit.path("args")).unwrap();
    assert!(
        args.starts_with(&format!("-p --session-id {ID} --output-format stream-json")),
        "{args}"
    );
    assert!(args.contains("--permission-mode acceptEdits") && !args.contains("dash"));
    let env = fs::read_to_string(cockpit.path("env")).unwrap();
    assert!(!env.contains(TOKEN) && !env.contains("CLAUDECODE") && !env.contains("CLAUDE_BIN"));

    let page = cockpit.history(ID).await;
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.completed_run_id, Some(frames[0].run_id));

    let usage: UsageSnapshot = cockpit.json("/api/usage").await;
    assert_eq!(usage.five_hour.as_ref().unwrap().used_percent, 25.0);
    assert!(usage.seven_day.is_none());
    let saved = cockpit.path("state/usage.json");
    eventually(|| {
        fs::read(&saved).is_ok_and(|b| serde_json::from_slice(&b).ok() == Some(usage.clone()))
    })
    .await;

    let (mut hello, mut session, mut folders, mut limits) = (false, false, false, false);
    while !(hello && session && folders && limits) {
        match serde_json::from_str(next(&mut events).await.to_text().unwrap()).unwrap() {
            DashboardEvent::Hello { .. } => hello = true,
            DashboardEvent::FoldersChanged => folders = true,
            DashboardEvent::UsageUpdate { usage: got } => limits = got == usage,
            DashboardEvent::SessionChanged { folder, session_id } => {
                assert_eq!((folder.as_str(), session_id.as_str()), ("app", ID));
                session = true;
            }
            DashboardEvent::RunFinished { .. }
            | DashboardEvent::CodexUsageUpdate { .. }
            | DashboardEvent::PromptsChanged
            | DashboardEvent::BrainChanged
            | DashboardEvent::AgentsChanged
            | DashboardEvent::TerminalsChanged
            | DashboardEvent::QuestionAsked { .. }
            | DashboardEvent::QuestionClosed { .. }
            | DashboardEvent::AwakeChanged
            | DashboardEvent::WakeChanged
            | DashboardEvent::UpdateChanged
            | DashboardEvent::StorageChanged
            | DashboardEvent::JobsChanged
            | DashboardEvent::CommandsChanged { .. }
            | DashboardEvent::InterruptedChanged
            | DashboardEvent::Lagged => {}
        }
    }

    prompt(&mut ws, "app", "again").await;
    let second = whole_run(&mut ws).await;
    assert!(second[0].run_id > frames[0].run_id);
    assert!(
        fs::read_to_string(cockpit.path("args"))
            .unwrap()
            .contains("-p --resume")
    );
    assert_eq!(cockpit.history(ID).await.items.len(), 4);

    prompt(&mut ws, "my_app", "wrong place").await;
    let refusal = frame(&mut ws).await;
    assert_eq!(refusal.run_id, 0);
    assert!(
        matches!(refusal.event, ChatEvent::Error { message } if message.contains("different folder"))
    );
    for (folder, text) in [
        ("app", " \n"),
        ("..", "x"),
        ("app", &"x".repeat((1 << 20) + 1)),
    ] {
        prompt(&mut ws, folder, text).await;
        assert!(matches!(
            frame(&mut ws).await.event,
            ChatEvent::Error { .. }
        ));
    }
}

/// Enough of an image for the daemon, which only looks at how it begins.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n and so on";

impl Cockpit {
    async fn post_image(&self, image: impl Into<reqwest::Body>) -> reqwest::Response {
        self.http
            .post(self.url("/api/uploads"))
            .bearer_auth(TOKEN)
            .header("content-type", "image/png")
            .body(image)
            .send()
            .await
            .unwrap()
    }

    async fn upload(&self, image: &'static [u8]) -> String {
        let res = self.post_image(image).await;
        assert_eq!(res.status(), StatusCode::CREATED);
        let id = &res.json::<Value>().await.unwrap()["id"];
        id.as_str().unwrap().to_owned()
    }

    fn uploads(&self) -> Vec<String> {
        let names = fs::read_dir(self.path("state/uploads")).into_iter();
        let mut names: Vec<_> = names
            .flatten()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

#[tokio::test]
async fn uploads_are_stored_by_what_they_are() {
    let cockpit = Cockpit::start();
    for (image, extension, mime) in [
        (PNG, "png", "image/png"),
        (b"\xff\xd8\xff\xe0 jpeg", "jpg", "image/jpeg"),
        (b"GIF89a gif", "gif", "image/gif"),
        (b"RIFF\0\0\0\0WEBPVP8 ", "webp", "image/webp"),
    ] {
        let id = cockpit.upload(image).await;
        let file = cockpit.path(&format!("state/uploads/{id}.{extension}"));
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);

        let res = cockpit.get(&format!("/api/uploads/{id}")).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["content-type"], mime);
        assert_eq!(res.headers()["x-content-type-options"], "nosniff");
        let caching = res.headers()["cache-control"].to_str().unwrap();
        assert!(caching.starts_with("private"), "{caching}");
        assert_eq!(res.bytes().await.unwrap(), image);
    }
    let stored = cockpit.uploads();
    assert_eq!(stored.len(), 4);

    for image in [
        &b"<svg xmlns='http://www.w3.org/2000/svg'/>"[..],
        b"",
        b"%PDF",
    ] {
        let res = cockpit.post_image(image).await;
        assert_eq!(res.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let error = &res.json::<Value>().await.unwrap()["error"];
        assert!(error.as_str().unwrap().contains("PNG"), "{error}");
    }
    assert_eq!(cockpit.uploads(), stored);
}

#[tokio::test]
async fn uploads_have_a_size_limit() {
    let cockpit = Cockpit::start();
    let sized = |len: usize| {
        let mut image = PNG.to_vec();
        image.resize(len, 0);
        image
    };
    // Without a length up front, the daemon has to count.
    let streamed = async |image: Vec<u8>| {
        let mut stream = TcpStream::connect(&cockpit.address).await.unwrap();
        let head = format!(
            "POST /api/uploads HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {TOKEN}\r\n\
             transfer-encoding: chunked\r\nconnection: close\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        for chunk in image.chunks(1 << 20) {
            let size = format!("{:x}\r\n", chunk.len());
            stream.write_all(size.as_bytes()).await.unwrap();
            stream.write_all(chunk).await.unwrap();
            stream.write_all(b"\r\n").await.unwrap();
        }
        stream.write_all(b"0\r\n\r\n").await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer.split(' ').nth(1).unwrap().to_owned()
    };
    let limit = 10 << 20;
    assert_eq!(cockpit.post_image(sized(limit)).await.status(), 201);
    assert_eq!(streamed(sized(limit)).await, "201");
    assert_eq!(cockpit.post_image(sized(limit + 1)).await.status(), 413);
    assert_eq!(streamed(sized(limit + 1)).await, "413");
    assert_eq!(cockpit.uploads().len(), 2);
}

#[tokio::test]
async fn upload_ids_are_strict_and_images_can_be_removed() {
    let cockpit = Cockpit::start();
    let id = cockpit.upload(PNG).await;
    fs::write(cockpit.path("state/uploads/secret.png"), PNG).unwrap();
    for bad in [
        "secret",
        "..%2Fusage.json",
        "%2Fetc%2Fpasswd",
        &format!("{id}.png"),
        &id.to_uppercase(),
        &id.replace('-', ""),
        &format!("%7B{id}%7D"),
    ] {
        for method in [Method::GET, Method::DELETE] {
            let url = cockpit.url(&format!("/api/uploads/{bad}"));
            let req = cockpit.http.request(method, url).bearer_auth(TOKEN);
            let status = req.send().await.unwrap().status();
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
    }
    let path = format!("/api/uploads/{id}");
    let delete = async || {
        let req = cockpit.http.delete(cockpit.url(&path)).bearer_auth(TOKEN);
        req.header("origin", ORIGIN).send().await.unwrap()
    };
    assert_eq!(delete().await.status(), StatusCode::NO_CONTENT);
    assert_eq!(cockpit.uploads(), ["secret.png"]);
    assert_eq!(delete().await.status(), StatusCode::NOT_FOUND);
    assert_eq!(cockpit.get(&path).await.status(), StatusCode::NOT_FOUND);

    let preflight = cockpit
        .http
        .request(Method::OPTIONS, cockpit.url(&path))
        .header("origin", ORIGIN)
        .header("access-control-request-method", "DELETE")
        .header("access-control-request-headers", "authorization")
        .send()
        .await
        .unwrap();
    let methods = &preflight.headers()["access-control-allow-methods"];
    assert!(methods.to_str().unwrap().contains("DELETE"));
}

#[tokio::test]
async fn uploads_expire() {
    let home = prepare();
    let dir = home.path().join("state/uploads");
    fs::create_dir_all(&dir).unwrap();
    let old = |name: &str| {
        let path = dir.join(name);
        fs::write(&path, PNG).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        let age = Duration::from_secs(8 * 24 * 3600);
        file.set_modified(std::time::SystemTime::now() - age)
            .unwrap();
        path
    };
    let at_start = old(&format!("{ID}.png"));
    let cockpit = Cockpit::start_in(home);
    eventually(|| !at_start.exists()).await;
    let while_running = old(&format!("{ID}.png"));
    let id = cockpit.upload(PNG).await;
    assert!(!while_running.exists());
    assert_eq!(cockpit.uploads(), [format!("{id}.png")]);
}

#[tokio::test]
async fn both_agents_receive_uploaded_documents() {
    let cockpit = Cockpit::with_codex();
    let upload: protocol::Upload = cockpit
        .http
        .post(cockpit.url("/api/uploads?name=notes%20today.pdf"))
        .bearer_auth(TOKEN)
        .body("%PDF-example")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let file = upload.id;
    assert!(file.ends_with(".file.notes_today.pdf"));
    let res = cockpit.get(&format!("/api/uploads/{file}")).await;
    assert_eq!(res.headers()["content-type"], "application/octet-stream");
    assert_eq!(res.text().await.unwrap(), "%PDF-example");
    let mut claude = cockpit.chat(ID).await;
    idle_hello(&mut claude).await;
    let (codex_id, codex) = cockpit.codex_chat().await;
    for (id, mut ws) in [(ID, claude), (codex_id.as_str(), codex)] {
        send(
            &mut ws,
            json!({"type":"prompt","folder":"app","text":"check file","images":[file]}),
        )
        .await;
        assert_eq!(done(&whole_run(&mut ws).await), (false, false));
        let history = cockpit.history(id).await;
        assert!(history.items.iter().any(|item|matches!(&item.body,HistoryBody::User{text,images,..} if text=="check file" && images==std::slice::from_ref(&file))));
    }
}

#[tokio::test]
async fn prompts_with_images() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "before").await;
    whole_run(&mut ws).await;
    let args = || fs::read_to_string(cockpit.path("args")).unwrap();
    assert!(!args().contains("--add-dir"));

    let ids = [cockpit.upload(PNG).await, cockpit.upload(b"GIF89a").await];
    let ask = async |ws: &mut Ws, text: &str, images: Value| {
        let command = json!({"type":"prompt","folder":"app","text":text,"images":images});
        send(ws, command).await;
    };
    for text in ["what is \"this\"?\nand that", ""] {
        ask(&mut ws, text, json!(ids)).await;
        let frames = whole_run(&mut ws).await;
        assert_eq!(done(&frames), (false, false));
        assert_eq!(
            frames[1].event,
            ChatEvent::UserMessage {
                text: text.into(),
                images: ids.to_vec()
            }
        );
        let sent = fs::read_to_string(cockpit.path("prompt")).unwrap();
        let folder = cockpit.path("state/uploads");
        assert!(sent.starts_with(text));
        assert!(sent.contains(&format!("\n@\"{}/{}.png\"\n", folder.display(), ids[0])));
        assert!(sent.contains(&format!("\n@\"{}/{}.gif\"\n", folder.display(), ids[1])));
        assert!(args().contains(&format!("--add-dir {}", folder.display())));

        let shown = cockpit.history(ID).await.items;
        let last = shown
            .into_iter()
            .rfind(|i| matches!(i.body, HistoryBody::User { .. }));
        assert_eq!(
            last.unwrap().body,
            HistoryBody::User {
                text: text.into(),
                image_count: 0,
                images: ids.to_vec()
            }
        );
    }

    let before = cockpit.history(ID).await.items.len();
    for images in [
        json!([ID]),
        json!(["../usage.json"]),
        json!([ids[0], "x"]),
        json!(vec![&ids[0]; 11]),
    ] {
        ask(&mut ws, "x", images).await;
        let refusal = frame(&mut ws).await;
        assert_eq!(refusal.run_id, 0);
        assert!(
            matches!(&refusal.event, ChatEvent::Error { message } if message.contains("image")),
            "{refusal:?}"
        );
    }
    assert_eq!(cockpit.history(ID).await.items.len(), before);
}

#[tokio::test]
async fn prompt_options_reach_the_cli() {
    let cockpit = Cockpit::start();
    let options: PromptOptions = cockpit.json("/api/options").await;
    let values: Vec<_> = options.models.iter().map(|m| m.value.as_str()).collect();
    assert_eq!(values, ["fable", "opus", "sonnet", "haiku"]);
    assert_eq!(options.efforts, ["low", "medium", "high", "xhigh", "max"]);
    assert_eq!(
        (options.default_model, options.default_effort),
        (None, None)
    );
    let settings = json!({"model":"claude-opus-5-6","effortLevel":"high","env":{"KEY":"hush"}});
    fs::write(cockpit.path("cc/settings.json"), settings.to_string()).unwrap();
    let text = cockpit.get("/api/options").await.text().await.unwrap();
    assert!(!text.contains("hush") && !text.contains("env"));
    let options: PromptOptions = serde_json::from_str(&text).unwrap();
    assert_eq!(options.default_model.as_deref(), Some("claude-opus-5-6"));
    assert_eq!(options.default_effort.as_deref(), Some("high"));
    assert_eq!(options.models[4].label, "Opus 5.6");

    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    let ask =
        |options: Value| json!({"type":"prompt","folder":"app","text":"hi","options":options});
    for bad in [
        json!({"model":"--dangerously-skip-permissions"}),
        json!({"model":"opus --x"}),
        json!({"model":""}),
        json!({"model":"x".repeat(101)}),
        json!({"effort":"extreme"}),
    ] {
        send(&mut ws, ask(bad.clone())).await;
        let refusal = frame(&mut ws).await;
        assert_eq!(refusal.run_id, 0, "{bad}");
        assert!(matches!(refusal.event, ChatEvent::Error { .. }), "{bad}");
    }
    assert!(!cockpit.path("args").exists());

    let args = async |ws: &mut Ws, options: Value| {
        send(ws, ask(options)).await;
        assert_eq!(done(&whole_run(ws).await), (false, false));
        fs::read_to_string(cockpit.path("args")).unwrap()
    };
    let got = args(
        &mut ws,
        json!({"model":"opus[1m]","effort":"max","plan":true}),
    )
    .await;
    assert!(
        got.trim_end()
            .ends_with("--model opus[1m] --effort max --permission-mode plan"),
        "{got}"
    );
    assert!(!got.contains("acceptEdits"));
    let got = args(&mut ws, json!({})).await;
    assert!(
        got.trim_end().ends_with("--permission-mode acceptEdits"),
        "{got}"
    );
    assert!(!got.contains("--model") && !got.contains("--effort"));
}

/// The latest report on the task `key`.
fn task<'a>(frames: &'a [ChatFrame], key: &str) -> &'a TaskInfo {
    let task = frames.iter().rev().find_map(|f| match &f.event {
        ChatEvent::Task { task } if task.key == key => Some(task),
        _ => None,
    });
    task.unwrap()
}

fn contexts(frames: &[ChatFrame]) -> Vec<(u64, Option<u64>)> {
    frames
        .iter()
        .filter_map(|f| match f.event {
            ChatEvent::Context { context } => Some((context.used_tokens, context.window_tokens)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn tasks_are_followed_live_and_in_history() {
    let home = prepare();
    let cockpit = Cockpit::start_in(home);
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "tasks").await;
    cockpit.wait_for_file("started").await;
    // Held-back progress arrives although the CLI has gone quiet.
    let mut frames = Vec::new();
    loop {
        frames.push(frame(&mut ws).await);
        if matches!(&frames.last().unwrap().event,
            ChatEvent::Task { task } if task.tool_count == 3000 && task.model.is_some())
        {
            break;
        }
    }
    let running = task(&frames, "t1").clone();
    assert_eq!(
        (running.kind, running.state),
        (TaskKind::Agent, TaskState::Running)
    );
    assert_eq!(running.activity.as_deref(), Some("Step 3000"));
    assert_eq!(running.model.as_deref(), Some("claude-small-1"));
    assert!(running.started_at_ms.is_some() && !running.background);
    assert_eq!(contexts(&frames), [(3910, None)]);
    let reports = |frames: &[ChatFrame]| {
        frames
            .iter()
            .filter(|f| matches!(&f.event, ChatEvent::Task { task } if task.key == "t1"))
            .count()
    };
    assert!(reports(&frames) < 20, "{}", reports(&frames));

    // Who joins now gets each task once, in order and in its current state.
    let mut late = cockpit.chat(ID).await;
    let mut replayed = Vec::new();
    while replayed.last() != frames.last() {
        replayed.push(frame(&mut late).await);
    }
    assert_ordered(&replayed);
    assert_eq!(reports(&replayed), 1);
    assert!(replayed.iter().all(|f| frames.contains(f)));

    fs::write(cockpit.path("go"), "").unwrap();
    frames.extend(whole_run(&mut ws).await);
    replayed.extend(whole_run(&mut late).await);
    assert_ordered(&frames);
    assert_ordered(&replayed);
    assert_eq!(done(&frames), (false, false));
    let agent = task(&frames, "t1");
    assert_eq!(
        (agent.state, agent.tool_count),
        (TaskState::Completed, 3001)
    );
    assert_eq!(agent.ended_at_ms, Some(1_798_058_356_307));
    assert_eq!(agent.activity, None);
    let build = task(&frames, "t2");
    assert_eq!(
        (build.kind, build.state),
        (TaskKind::Command, TaskState::Failed)
    );
    assert!(build.background);
    let count = |event: &ChatEvent| frames.iter().filter(|f| f.event == *event).count();
    assert_eq!(count(&ChatEvent::Thought { duration_ms: 2500 }), 1);
    let notice = |text: &str| count(&ChatEvent::Notice { text: text.into() });
    assert_eq!(notice("Background command \"Build\" failed"), 1);
    assert_eq!(notice("A long report"), 0);
    assert!(
        !frames
            .iter()
            .any(|f| matches!(&f.event, ChatEvent::Task { task } if task.title == "Foreground"))
    );
    assert_eq!(contexts(&frames), [(3910, None), (3910, Some(200_000))]);

    let page = cockpit.history(ID).await;
    assert_eq!(page.model.as_deref(), Some("claude-test-1"));
    let context = ContextUsage {
        used_tokens: 3910,
        window_tokens: Some(200_000),
    };
    assert_eq!(page.context, Some(context));
    let bodies: Vec<&HistoryBody> = page.items.iter().map(|i| &i.body).collect();
    assert!(bodies.contains(&&HistoryBody::Thought { duration_ms: 2500 }));
    let tasks: Vec<&TaskInfo> = bodies
        .iter()
        .filter_map(|body| match body {
            HistoryBody::Task { task } => Some(task),
            _ => None,
        })
        .collect();
    assert_eq!(tasks.len(), 2);
    assert_eq!(
        (tasks[1].key.as_str(), tasks[1].title.as_str()),
        ("t1", "Count files")
    );
    assert_eq!(
        (tasks[1].state, tasks[1].tool_count),
        (TaskState::Completed, 3001)
    );
    let took = tasks[1].ended_at_ms.unwrap() - tasks[1].started_at_ms.unwrap();
    assert_eq!(took, 60_000);

    // The next daemon knows the size of the window from the start.
    let saved = cockpit.path("state/windows.json");
    eventually(|| saved.exists()).await;
    let mode = fs::metadata(&saved).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let windows = fs::read(&saved).unwrap();
    let home = prepare();
    fs::write(home.path().join("state/windows.json"), windows).unwrap();
    fs::write(home.path().join("go"), "").unwrap();
    let cockpit = Cockpit::start_in(home);
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "tasks").await;
    let frames = whole_run(&mut ws).await;
    assert_eq!(contexts(&frames), [(3910, Some(200_000))]);
}

mod brain;
mod command_menu;
mod commit_check;
mod host;
mod journal;
mod single_task;
mod updates;

/// Waits until this is at work: tasks, each with its agents, as `w(One,Two) a`.
async fn at_work(ws: &mut Ws, wanted: &str) -> Vec<WorkingTask> {
    loop {
        let frame = any_frame(ws).await;
        let ChatEvent::Working { tasks } = frame.event else {
            continue;
        };
        assert_eq!((frame.run_id, frame.seq), (0, 0));
        let words = tasks.iter().map(|t| {
            let agents: Vec<&str> = t.agents.iter().map(|a| a.title.as_str()).collect();
            match agents[..] {
                [] => t.task.key.clone(),
                _ => format!("{}({})", t.task.key, agents.join(",")),
            }
        });
        let words = words.collect::<Vec<_>>().join(" ");
        if words == wanted {
            return tasks;
        }
        println!("{words:?} is not yet {wanted:?}");
    }
}

#[tokio::test]
async fn work_of_our_run_is_reported_until_it_ends() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    at_work(&mut ws, "").await;
    prompt(&mut ws, "app", "tasks").await;
    // Not the command that Claude waits for.
    let tasks = at_work(&mut ws, "t1 t2").await;
    assert_eq!(tasks[0].task.kind, TaskKind::Agent);
    assert_eq!(tasks[1].task.kind, TaskKind::Command);
    let mut late = cockpit.chat(ID).await;
    at_work(&mut late, "t1 t2").await;
    fs::write(cockpit.path("go"), "").unwrap();
    at_work(&mut ws, "").await;
    at_work(&mut late, "").await;
}

/// The files of a session that another Claude process, here this one, has open.
struct Elsewhere {
    transcript: PathBuf,
    process: PathBuf,
    now: String,
}

impl Elsewhere {
    fn new(cockpit: &Cockpit) -> Self {
        let now = Command::new("date")
            .args(["-u", "+%Y-%m-%dT%H:%M:%S.000Z"])
            .output()
            .unwrap();
        let now = String::from_utf8(now.stdout).unwrap().trim().to_owned();
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let process = json!({"pid": std::process::id(), "sessionId": ID, "cwd": "/x",
            "status": "busy", "startedAt": ms.as_millis() as u64 - 5000});
        let file = cockpit.path(&format!("cc/sessions/{}.json", std::process::id()));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, session_file(process)).unwrap();
        Self {
            transcript: cockpit.write_transcript("app", ID, &[cockpit.user("app", "hi")]),
            process: file,
            now,
        }
    }

    fn append(&self, path: &Path, lines: &[Value]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }

    /// Claude calls a tool, which starts something in the background.
    fn launch(&self, key: &str, name: &str, at: &str, mut result: Value) {
        result["status"] = "async_launched".into();
        let input = json!({"description": key, "run_in_background": true});
        let lines = [
            json!({"type":"assistant","timestamp":at,"message":{"content":[
                {"type":"tool_use","id":key,"name":name,"input":input}]}}),
            json!({"type":"user","timestamp":at,"message":{"content":[
                {"type":"tool_result","tool_use_id":key,"content":"ok"}]},"toolUseResult":result}),
        ];
        self.append(&self.transcript, &lines);
    }

    fn workflow(&self, key: &str, run: &str, at: &str) {
        let result = json!({"taskType":"local_workflow","taskId":key,"runId":run,"summary":key});
        self.launch(key, "Workflow", at, result);
    }

    fn end(&self, key: &str) {
        let text = format!(
            "<task-notification>\n<tool-use-id>{key}</tool-use-id>\n<status>completed</status>\n\
             </task-notification>"
        );
        let line = json!({"type":"queue-operation","operation":"enqueue","content":text});
        self.append(&self.transcript, &[line]);
    }

    fn file(&self, relative: &str) -> PathBuf {
        self.transcript.with_extension("").join(relative)
    }

    fn journal(&self, run: &str, line: Value) {
        let path = format!("subagents/workflows/{run}/journal.jsonl");
        self.append(&self.file(&path), &[line]);
    }

    /// Returns the transcript of the agent.
    fn agent(&self, run: &str, id: &str) -> PathBuf {
        let path = self.file(&format!("subagents/workflows/{run}/agent-{id}.jsonl"));
        let line = json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"x",
            "name":"Bash","input":{"command":"ls"}}]}});
        self.append(&path, &[line]);
        let meta = json!({"model":"claude-small-1","agentType":"workflow-subagent"});
        fs::write(path.with_extension("meta.json"), meta.to_string()).unwrap();
        self.journal(
            run,
            json!({"type":"started","agentId":id,"key":id,"label":id,"phase":"Build"}),
        );
        path
    }

    fn finish(&self, run: &str, start: u64) {
        let end = json!({"status":"completed","startTime":start});
        self.append(&self.file(&format!("workflows/{run}.json")), &[end]);
    }
}

#[tokio::test]
async fn work_of_other_processes_is_reported_as_a_whole() {
    let cockpit = Cockpit::start();
    let claude = Elsewhere::new(&cockpit);
    // Of an earlier process, which nobody has told about the end.
    claude.launch(
        "lost",
        "Agent",
        "2026-01-01T00:00:00.000Z",
        json!({"agentId":"l"}),
    );
    // Killed and then resumed: the agent of before has no result, and the file of the first
    // end is still there.
    claude.workflow("w0", "wf_1", "2026-01-01T00:00:00.000Z");
    let killed = claude.agent("wf_1", "Killed");
    let past = SystemTime::now() - Duration::from_secs(60);
    let file = fs::File::options().append(true).open(killed).unwrap();
    file.set_modified(past).unwrap();
    claude.finish("wf_1", 1);
    claude.workflow("w1", "wf_1", &claude.now);
    claude.agent("wf_1", "One");
    claude.agent("wf_1", "Two");
    claude.workflow("w2", "wf_2", &claude.now);
    claude.agent("wf_2", "Other");
    claude.launch("a", "Agent", &claude.now, json!({"agentId":"a1"}));
    claude.launch("b", "Bash", &claude.now, json!({"backgroundTaskId":"b1"}));
    // More than a page of the history.
    let talk = json!({"type":"assistant","message":{"content":[{"type":"text","text":"x"}]}});
    claude.append(&claude.transcript, &vec![talk; 400]);

    let mut ws = cockpit.chat(ID).await;
    let tasks = at_work(&mut ws, "w1(One,Two) w2(Other) a b").await;
    let one = &tasks[0].agents[0];
    assert_eq!(one.activity.as_deref(), Some("Bash ls"));
    assert_eq!(one.agent_type.as_deref(), Some("Build"));
    assert_eq!(one.model.as_deref(), Some("claude-small-1"));
    assert!(one.started_at_ms.is_some());

    // A line that cannot be read costs nothing but itself.
    claude.journal("wf_1", json!("torn"));
    claude.journal("wf_1", json!({"type":"result","agentId":"One","key":"One"}));
    at_work(&mut ws, "w1(Two) w2(Other) a b").await;
    claude.agent("wf_1", "Three");
    at_work(&mut ws, "w1(Two,Three) w2(Other) a b").await;
    // It gave up, which the journal does not say.
    let error = json!({"type":"assistant","isApiErrorMessage":true,
        "message":{"content":[{"type":"text","text":"API Error"}]}});
    let two = claude.file("subagents/workflows/wf_1/agent-Two.jsonl");
    claude.append(&two, &[error]);
    at_work(&mut ws, "w1(Three) w2(Other) a b").await;
    claude.finish("wf_2", u64::MAX >> 12);
    at_work(&mut ws, "w1(Three) a b").await;
    claude.end("a");
    at_work(&mut ws, "w1(Three) b").await;
    // The process is gone, and all it did with it.
    fs::remove_file(&claude.process).unwrap();
    at_work(&mut ws, "").await;
}

#[tokio::test]
async fn tasks_do_not_outlive_their_process() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    for (text, state) in [
        ("tasks", TaskState::Stopped),
        ("tasks cut", TaskState::Unknown),
    ] {
        let _ = fs::remove_file(cockpit.path("started"));
        prompt(&mut ws, "app", text).await;
        cockpit.wait_for_file("started").await;
        if text == "tasks" {
            send(&mut ws, json!({"type":"abort"})).await;
        } else {
            fs::write(cockpit.path("go"), "").unwrap();
        }
        let frames = whole_run(&mut ws).await;
        done(&frames);
        for key in ["t1", "t2"] {
            let task = task(&frames, key);
            assert_eq!(task.state, state, "{text} {key}");
            assert!(task.ended_at_ms >= task.started_at_ms);
        }
    }
}

async fn say(ws: &mut Ws, text: &str, to: Option<&str>) {
    send(ws, json!({"type":"message","text":text,"to":to})).await;
}

/// Frames up to and including the first that `last` accepts.
async fn until(ws: &mut Ws, last: impl Fn(&ChatEvent) -> bool) -> Vec<ChatFrame> {
    let mut frames = vec![frame(ws).await];
    while !last(&frames.last().unwrap().event) {
        frames.push(frame(ws).await);
    }
    frames
}

/// Texts of the messages that Claude has read.
fn heard(frames: &[ChatFrame]) -> Vec<&LiveMessage> {
    let heard = |f: &'_ ChatFrame| matches!(f.event, ChatEvent::LiveMessage { .. });
    frames
        .iter()
        .filter(|f| heard(f))
        .map(|f| match &f.event {
            ChatEvent::LiveMessage { message } => message,
            _ => unreachable!(),
        })
        .collect()
}

/// The texts of each list of unread messages.
fn waiting(frames: &[ChatFrame]) -> Vec<Vec<&str>> {
    frames
        .iter()
        .filter_map(|f| match &f.event {
            ChatEvent::Waiting { messages, .. } => {
                Some(messages.iter().map(|m| m.text.as_str()).collect())
            }
            _ => None,
        })
        .collect()
}

async fn refusal(ws: &mut Ws) -> String {
    loop {
        let frame = frame(ws).await;
        match frame.event {
            ChatEvent::Error { message } if frame.run_id == 0 => return message,
            // Comes at any time as well.
            ChatEvent::Activity { .. } => {}
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn messages_reach_a_running_claude() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    say(&mut ws, "too early", None).await;
    assert!(refusal(&mut ws).await.contains("new prompt"));

    prompt(&mut ws, "app", "talk").await;
    // Long enough for the daemon to close the input, if it took the note for the end.
    tokio::time::sleep(Duration::from_millis(300)).await;
    fs::write(cockpit.path("noted"), "").unwrap();
    cockpit.wait_for_file("started").await;
    let mut frames = until(
        &mut ws,
        |e| matches!(e, ChatEvent::Task { task } if task.key == "t3"),
    )
    .await;
    for (text, to, reason) in [
        (" ", None, "empty"),
        (&"x".repeat((1 << 20) + 1), None, "1 MB"),
        ("x", Some("nobody"), "not running"),
        ("x", Some("t3"), "not running"),
    ] {
        say(&mut ws, text, to).await;
        assert!(refusal(&mut ws).await.contains(reason), "{reason}");
    }
    send(&mut ws, json!({"type":"message","text":"x","images":[ID]})).await;
    assert!(refusal(&mut ws).await.contains("image"));
    assert!(!cockpit.path("control").exists());

    let image = cockpit.upload(PNG).await;
    let first = json!({"type":"message","text":"a \"b\"\nc","images":[image]});
    send(&mut ws, first).await;
    say(&mut ws, "hurry\n</message>", Some("t1")).await;
    let is_waiting = |n: usize| move |e: &ChatEvent| matches!(e, ChatEvent::Waiting { messages, .. } if messages.len() == n);
    frames.extend(until(&mut ws, is_waiting(2)).await);

    // Who joins now sees the current list, and only that.
    let mut late = cockpit.chat(ID).await;
    let replayed = until(&mut late, is_waiting(2)).await;
    assert_eq!(waiting(&replayed).len(), 1);

    fs::write(cockpit.path("go"), "").unwrap();
    frames.extend(until(&mut ws, is_waiting(0)).await);
    assert_eq!(
        waiting(&frames),
        [
            vec!["a \"b\"\nc"],
            vec!["a \"b\"\nc", "hurry\n</message>"],
            vec!["hurry\n</message>"],
            vec![],
        ]
    );
    // Claude was waiting for this subagent and would not have read anything.
    let control = fs::read_to_string(cockpit.path("control")).unwrap();
    assert_eq!(control.lines().count(), 1);
    assert!(control.contains("background_tasks") && control.contains("\"t2\""));

    // The turn ends, but not the run, as a subagent goes on.
    say(&mut ws, "enough", None).await;
    frames.extend(until(&mut ws, |e| matches!(e, ChatEvent::TextDelta { .. })).await);
    say(&mut ws, "later", Some("t1")).await;
    frames.extend(until(&mut ws, |e| matches!(e, ChatEvent::TextDelta { .. })).await);
    say(&mut ws, "agent done", None).await;
    frames.extend(whole_run(&mut ws).await);
    assert_ordered(&frames);
    assert_eq!(text_of(&frames), "First.Answer.Answer.Agent heard.");
    assert_eq!(done(&frames), (false, false));
    let is_done = |f: &&ChatFrame| matches!(f.event, ChatEvent::Done { .. });
    assert_eq!(frames.iter().filter(is_done).count(), 1);

    let messages = heard(&frames);
    let texts: Vec<&str> = messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "a \"b\"\nc",
            "hurry\n</message>",
            "enough",
            "later",
            "agent done"
        ]
    );
    assert_eq!(messages[0].images, [image]);
    assert_eq!(messages[1].to.as_deref(), Some("t1"));
    assert_eq!(messages[1].to_title.as_deref(), Some("Look \"here\""));
    let late = whole_run(&mut late).await;
    assert_eq!(heard(&late), messages);

    // The transcript tells the same, without the words around it.
    let items = cockpit.history(ID).await.items;
    let kept: Vec<&LiveMessage> = items
        .iter()
        .filter_map(|i| match &i.body {
            HistoryBody::LiveMessage { message } => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(kept, messages[..4]);
    let users: Vec<&str> = items
        .iter()
        .filter_map(|i| match &i.body {
            HistoryBody::User { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(users, ["talk", "agent done"]);

    say(&mut ws, "too late", None).await;
    assert!(refusal(&mut ws).await.contains("new prompt"));
}

/// The file of a process, with what Claude Code says on Linux to tell it from another one
/// with the same number.
fn session_file(mut session: Value) -> String {
    if cfg!(target_os = "linux") {
        let stat = fs::read_to_string(format!("/proc/{}/stat", session["pid"])).unwrap();
        let (_, after) = stat.rsplit_once(')').unwrap();
        session["procStart"] = after.split_whitespace().nth(19).unwrap().into();
        let space = fs::read_link("/proc/self/ns/pid").unwrap();
        session["pidDomain"] = format!("linux::{}", space.display()).into();
    }
    session.to_string()
}

fn now_ms() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.unwrap().as_millis() as u64
}

fn activities(frames: &[ChatFrame]) -> Vec<Activity> {
    let activity = |f: &ChatFrame| match f.event {
        ChatEvent::Activity { activity } => Some(activity),
        _ => None,
    };
    frames.iter().filter_map(activity).collect()
}

/// The next frame about a Claude process outside the daemon.
async fn elsewhere(ws: &mut Ws) -> (ActivityState, Option<u64>) {
    let frame = frame(ws).await;
    match frame.event {
        ChatEvent::Activity { activity } if frame.run_id == 0 => {
            (activity.state, activity.since_ms)
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_run_tells_what_claude_is_doing() {
    use ActivityState::*;
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    fs::write(cockpit.path("noted"), "").unwrap();
    fs::write(cockpit.path("go"), "").unwrap();
    let start = now_ms();
    prompt(&mut ws, "app", "talk").await;
    cockpit.wait_for_file("started").await;
    let is = |state| move |e: &ChatEvent| matches!(e, ChatEvent::Activity { activity } if activity.state == state);
    let mut frames = until(&mut ws, is(Working)).await;
    say(&mut ws, "enough", None).await;
    frames.extend(until(&mut ws, is(Background)).await);

    // Who joins now sees the present state, and only that.
    let mut late = cockpit.chat(ID).await;
    let replayed = until(&mut late, is(Background)).await;
    assert_eq!(activities(&replayed).len(), 1);

    let second = now_ms();
    say(&mut ws, "agent done", None).await;
    frames.extend(whole_run(&mut ws).await);
    let activities = activities(&frames);
    let states: Vec<_> = activities.iter().map(|a| a.state).collect();
    // The message, and then what the subagent has reported.
    assert_eq!(
        states,
        [Working, Background, Working, Background, Working, Idle]
    );
    // The note about the subagent of before has not started the clock anew.
    let since = activities[0].since_ms.unwrap();
    assert!(start <= since && since <= second);
    assert_eq!(activities[1].since_ms, None);
    assert!(activities[2].since_ms.unwrap() >= second);

    prompt(&mut ws, "app", "short").await;
    let frames = whole_run(&mut ws).await;
    let states: Vec<_> = self::activities(&frames).iter().map(|a| a.state).collect();
    assert_eq!(states, [Working, Idle]);
}

/// A process that is not Claude stands for one, with its session file and transcript.
#[tokio::test]
async fn work_elsewhere_is_followed() {
    use ActivityState::*;
    let cockpit = Cockpit::start();
    let mut events = cockpit.ws("/ws/events").await;
    let mut process = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    let started = now_ms();
    let session = cockpit.path(&format!("cc/sessions/{}.json", process.id()));
    fs::create_dir_all(session.parent().unwrap()).unwrap();
    let status = |status: &str| {
        let content = json!({"pid":process.id(),"sessionId":ID,"cwd":cockpit.path("Developer/app"),
            "status":status,"startedAt":started,"statusUpdatedAt":now_ms()});
        fs::write(&session, session_file(content)).unwrap();
    };
    let stamp = |second: u64| format!("2026-12-20T00:00:{second:02}.000Z");
    let mut user = cockpit.user("app", "Fix it");
    user["timestamp"] = stamp(5).into();
    let began = Some(1_797_724_805_000);
    let path = cockpit.write_transcript("app", ID, &[user]);
    let append = |record: Value| {
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut file, format!("{record}\n").as_bytes()).unwrap();
    };

    status("idle");
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    status("busy");
    assert_eq!(elsewhere(&mut ws).await, (Working, began));
    append(
        json!({"type":"user","timestamp":stamp(9),"message":{"content":[
        {"type":"tool_result","tool_use_id":"t","content":"x"}]}}),
    );
    append(
        json!({"type":"attachment","timestamp":stamp(9),"attachment":{
        "type":"queued_command","commandMode":"prompt","prompt":"faster"}}),
    );
    status("waiting");
    assert_eq!(elsewhere(&mut ws).await, (Waiting, None));
    status("busy");
    assert_eq!(elsewhere(&mut ws).await, (Working, began));
    // Another device gets the same at once.
    let mut other = cockpit.chat(ID).await;
    idle_hello(&mut other).await;
    assert_eq!(elsewhere(&mut other).await, (Working, began));

    append(
        json!({"type":"assistant","timestamp":stamp(20),"message":{"stop_reason":"end_turn",
        "content":[{"type":"text","text":"Later"}]}}),
    );
    append(
        json!({"type":"system","subtype":"turn_duration","timestamp":stamp(20),
        "pendingBackgroundAgentCount":1}),
    );
    assert_eq!(elsewhere(&mut ws).await, (Background, None));
    status("shell");
    assert_eq!(elsewhere(&mut ws).await, (Idle, None));
    status("busy");
    assert_eq!(elsewhere(&mut ws).await, (Background, None));
    let mut user = cockpit.user("app", "Next");
    user["timestamp"] = stamp(30).into();
    append(user);
    let next = Some(1_797_724_830_000);
    assert_eq!(elsewhere(&mut ws).await, (Working, next));

    append(
        json!({"type":"assistant","timestamp":stamp(40),"message":{"stop_reason":"end_turn",
        "content":[{"type":"text","text":"Done"}]}}),
    );
    status("idle");
    assert_eq!(elsewhere(&mut ws).await, (Idle, None));
    // The prompt is written a moment after the status: no other time is told before.
    status("busy");
    tokio::time::sleep(Duration::from_millis(350)).await;
    let mut user = cockpit.user("app", "Again");
    user["timestamp"] = stamp(50).into();
    append(user);
    let again = Some(1_797_724_850_000);
    assert_eq!(elsewhere(&mut ws).await, (Working, again));

    // A crash leaves the file behind.
    while timeout(Duration::from_millis(1500), events.next())
        .await
        .is_ok()
    {}
    process.kill().unwrap();
    process.wait().unwrap();
    let crashed = Instant::now();
    assert_eq!(elsewhere(&mut ws).await, (Idle, None));
    assert!(crashed.elapsed() < Duration::from_secs(4));
    let event = next_event(&mut events).await;
    assert_eq!(event, DashboardEvent::FoldersChanged);
    assert!(session.exists());
}

async fn next_event(events: &mut Ws) -> DashboardEvent {
    serde_json::from_str(next(events).await.to_text().unwrap()).unwrap()
}

const INTERRUPTED: &str = "/api/interrupted";

#[tokio::test]
async fn interrupted_queue_survives_a_kill_and_waits_for_the_user() {
    let c = Cockpit::start();
    let mut ws = c.chat(ID).await;
    idle_hello(&mut ws).await;
    let before = now_ms();
    prompt(&mut ws, "app", "queue").await;
    c.wait_for_file("started").await;
    say(&mut ws, "withdraw me", None).await;
    let removed = next_list(&mut ws).await.0.remove(0);
    say(&mut ws, "first waiting", None).await;
    next_list(&mut ws).await;
    say(&mut ws, "second waiting", None).await;
    next_list(&mut ws).await;
    change(&mut ws, "withdraw", &removed.id).await;
    let (waiting, _) = next_list(&mut ws).await;
    assert_eq!(waiting.len(), 2);
    let path = c.path("state/active-runs.json");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(c.json::<Value>(INTERRUPTED).await, json!([]));

    // restart kills the binary without letting the turn finish.
    let c = c.restart();
    let mut ws = c.chat(ID).await;
    idle_hello(&mut ws).await;
    let runs = c.json::<Vec<protocol::InterruptedRun>>(INTERRUPTED).await;
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(run.session_id, ID);
    assert_eq!(run.folder, "app");
    assert!((before..=now_ms()).contains(&run.started_ms));
    assert_eq!(run.messages, waiting);
    assert_eq!(c.times_sent("queue"), 1);
    assert_eq!(c.times_sent("first waiting"), 0);
    assert_eq!(c.times_sent("second waiting"), 0);

    // Even an unrelated new turn in that chat must leave the old queue alone.
    prompt(&mut ws, "app", "another turn").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    assert_eq!(
        c.json::<Vec<protocol::InterruptedRun>>(INTERRUPTED).await,
        runs
    );
    let drop_one = json!({"action":"drop", "message_id":waiting[1].id});
    assert_eq!(
        c.call(TOKEN, Method::POST, INTERRUPTED, drop_one).await.0,
        200
    );
    let c = c.restart();
    let mut ws = c.chat(ID).await;
    idle_hello(&mut ws).await;
    let left = c.json::<Vec<protocol::InterruptedRun>>(INTERRUPTED).await;
    assert_eq!(left[0].messages, waiting[..1]);
    assert_eq!(c.times_sent("first waiting"), 0);
    let send_one = json!({"action":"send", "message_id":waiting[0].id});
    let (status, body) = c
        .call(TOKEN, Method::POST, INTERRUPTED, send_one.clone())
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    assert_eq!(
        c.call(TOKEN, Method::POST, INTERRUPTED, send_one).await.0,
        400
    );
    assert_eq!(c.times_sent("first waiting"), 1);
    assert_eq!(c.times_sent("second waiting"), 0);
    assert_eq!(c.json::<Value>(INTERRUPTED).await, json!([]));
}

#[tokio::test]
async fn interrupted_chat_without_a_queue_can_be_dismissed() {
    let c = Cockpit::start();
    let mut ws = c.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "queue").await;
    c.wait_for_file("started").await;
    let c = c.restart();
    let runs = c.json::<Vec<protocol::InterruptedRun>>(INTERRUPTED).await;
    assert_eq!(runs.len(), 1);
    assert!(runs[0].messages.is_empty());
    let dismiss = json!({"action":"dismiss", "session_id":ID, "run_id":runs[0].run_id});
    assert_eq!(
        c.call(TOKEN, Method::POST, INTERRUPTED, dismiss).await.0,
        200
    );
    assert_eq!(c.restart().json::<Value>(INTERRUPTED).await, json!([]));
}

#[tokio::test]
async fn clean_turn_leaves_no_interrupted_run() {
    let c = Cockpit::start();
    let mut ws = c.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hello").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    let saved = fs::read(c.path("state/active-runs.json")).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&saved).unwrap(), json!([]));
    let c = c.restart();
    assert_eq!(c.json::<Value>(INTERRUPTED).await, json!([]));
}

#[tokio::test]
async fn unread_messages_are_given_back() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    fs::write(cockpit.path("noted"), "").unwrap();
    prompt(&mut ws, "app", "talk").await;
    cockpit.wait_for_file("started").await;
    say(&mut ws, "drop this", None).await;
    until(&mut ws, |e| matches!(e, ChatEvent::Waiting { .. })).await;
    // By now the run knows that it was dropped, but it stays on the list.
    cockpit.wait_for_file("dropped").await;
    for i in 0..21 {
        say(&mut ws, &format!("no. {i}"), None).await;
    }
    let mut frames = Vec::new();
    for _ in 0..21 {
        frames.push(frame(&mut ws).await);
    }
    let last = waiting(&frames).last().unwrap().clone();
    assert!(last.contains(&"drop this") && last.contains(&"no. 19"));
    assert!(last.len() >= 21);
    assert!(
        frames.iter().any(
            |f| matches!(&f.event, ChatEvent::Error { message } if message.contains("last 20"))
        )
    );
    send(&mut ws, json!({"type":"abort"})).await;
    let frames = whole_run(&mut ws).await;
    assert_eq!(done(&frames), (false, true));
    // The last list stands: its messages are the client's again.
    assert!(waiting(&frames).is_empty() && heard(&frames).is_empty());
}

#[tokio::test]
async fn messages_too_late_for_a_run_start_the_next() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    let next_prompt = |frames: &[ChatFrame]| match &frames.last().unwrap().event {
        ChatEvent::UserMessage { text, .. } => text.clone(),
        _ => unreachable!(),
    };
    let is_prompt = |e: &ChatEvent| matches!(e, ChatEvent::UserMessage { .. });

    prompt(&mut ws, "app", "late").await;
    until(&mut ws, is_prompt).await;
    cockpit.wait_for_file("closed").await;
    let mut ids = Vec::new();
    for text in ["one", "two", "three"] {
        say(&mut ws, text, None).await;
        ids.push(next_list(&mut ws).await.0.pop().unwrap().id);
    }
    change(&mut ws, "withdraw", &ids[1]).await;
    let (list, before) = next_list(&mut ws).await;
    assert!(list.len() == 2 && matches!(before, Some(ChatEvent::Withdrawn { .. })));
    fs::write(cockpit.path("go"), "").unwrap();
    let frames = whole_run(&mut ws).await;
    // The client does not get them back as well.
    assert_eq!(waiting(&frames).last().unwrap().len(), 0);
    let frames = until(&mut ws, is_prompt).await;
    assert_eq!(next_prompt(&frames), "one\n\nthree");
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));

    // Wanted now: nobody waits for the end.
    for file in ["closed", "go"] {
        fs::remove_file(cockpit.path(file)).unwrap();
    }
    prompt(&mut ws, "app", "late").await;
    until(&mut ws, is_prompt).await;
    cockpit.wait_for_file("closed").await;
    say(&mut ws, "hurry", None).await;
    let id = next_list(&mut ws).await.0.pop().unwrap().id;
    change(&mut ws, "send_now", &id).await;
    let frames = whole_run(&mut ws).await;
    assert_eq!(done(&frames), (false, false));
    let frames = until(&mut ws, is_prompt).await;
    assert_eq!(next_prompt(&frames), "hurry");
    whole_run(&mut ws).await;

    // The user has stopped Claude: the message is the client's again.
    fs::remove_file(cockpit.path("closed")).unwrap();
    prompt(&mut ws, "app", "late").await;
    until(&mut ws, is_prompt).await;
    cockpit.wait_for_file("closed").await;
    say(&mut ws, "back", None).await;
    next_list(&mut ws).await;
    send(&mut ws, json!({"type":"abort"})).await;
    let frames = whole_run(&mut ws).await;
    assert_eq!(done(&frames), (false, true));
    assert!(waiting(&frames).is_empty());
}

#[tokio::test]
async fn a_message_leaves_a_command_in_the_background_alone() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "build").await;
    let is_running =
        |state| move |e: &ChatEvent| matches!(e, ChatEvent::Task { task } if task.state == state);
    let run = until(&mut ws, is_running(TaskState::Running)).await[0].run_id;
    // Longer than Claude may take to begin a turn about a task that has ended.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    say(&mut ws, "how far?", None).await;
    until(&mut ws, |e| matches!(e, ChatEvent::LiveMessage { .. })).await;
    fs::write(cockpit.path("built"), "").unwrap();
    // The command has ended by itself, and still in the same run.
    let ended = until(&mut ws, is_running(TaskState::Completed)).await;
    assert_eq!(ended.last().unwrap().run_id, run);
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
}

async fn change(ws: &mut Ws, how: &str, id: &str) {
    send(ws, json!({"type":how,"id":id})).await;
}

/// The next list of unread messages, and what was told right before it.
async fn next_list(ws: &mut Ws) -> (Vec<LiveMessage>, Option<ChatEvent>) {
    let mut frames = until(ws, |e| matches!(e, ChatEvent::Waiting { .. })).await;
    let Some(ChatEvent::Waiting {
        messages,
        can_change: true,
    }) = frames.pop().map(|f| f.event)
    else {
        panic!("no list")
    };
    (messages, frames.pop().map(|f| f.event))
}

async fn change_refusal(ws: &mut Ws) -> (String, String) {
    let is_refusal = |e: &ChatEvent| matches!(e, ChatEvent::ChangeRefused { .. });
    let frame = until(ws, is_refusal).await.pop().unwrap();
    assert_eq!(frame.run_id, 0);
    match frame.event {
        ChatEvent::ChangeRefused { id, message } => (id, message),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn unread_messages_can_be_taken_back_or_hurried() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    change(&mut ws, "withdraw", "x").await;
    assert!(change_refusal(&mut ws).await.1.contains("finished"));
    prompt(&mut ws, "app", "queue").await;
    cockpit.wait_for_file("started").await;
    until(
        &mut ws,
        |e| matches!(e, ChatEvent::Task { task } if task.key == "t2"),
    )
    .await;
    let mut ids = HashMap::new();
    for text in ["one", "two", "three", "secret", "old"] {
        say(&mut ws, text, None).await;
        let id = next_list(&mut ws).await.0.pop().unwrap().id;
        ids.insert(text, id);
    }
    let texts = |list: &[LiveMessage]| list.iter().map(|m| m.text.clone()).collect::<Vec<_>>();
    let withdrawn = |text: &str| {
        let id = ids[text].clone();
        Some(ChatEvent::Withdrawn { id })
    };

    // Every client hears it, also one that joins later.
    let mut other = cockpit.chat(ID).await;
    next_list(&mut other).await;
    change(&mut ws, "withdraw", &ids["one"]).await;
    for ws in [&mut ws, &mut other] {
        let (list, before) = next_list(ws).await;
        assert_eq!(before, withdrawn("one"));
        assert_eq!(texts(&list), ["two", "three", "secret", "old"]);
    }
    let mut late = cockpit.chat(ID).await;
    let (list, before) = next_list(&mut late).await;
    assert_eq!((list.len(), before), (4, withdrawn("one")));
    change(&mut ws, "withdraw", &ids["one"]).await;
    let refused = change_refusal(&mut ws).await;
    assert_eq!(refused.0, ids["one"]);
    assert!(refused.1.contains("read this already"));

    // Claude was faster.
    change(&mut ws, "withdraw", &ids["secret"]).await;
    let (list, before) = next_list(&mut ws).await;
    assert!(matches!(before, Some(ChatEvent::LiveMessage { message }) if message.text == "secret"));
    assert_eq!(texts(&list), ["two", "three", "old"]);

    // A CLI that cannot do it.
    change(&mut ws, "withdraw", &ids["old"]).await;
    assert!(change_refusal(&mut ws).await.1.contains("cannot"));

    // The second one is read first, under a new id, and nobody waits for the command.
    change(&mut ws, "send_now", &ids["three"]).await;
    let (list, before) = next_list(&mut ws).await;
    assert_eq!(texts(&list), ["three", "two", "old"]);
    assert!(!matches!(before, Some(ChatEvent::Withdrawn { .. })));
    assert_eq!(list[0].was.as_ref(), Some(&ids["three"]));
    assert_ne!(list[0].id, ids["three"]);
    let (left, before) = next_list(&mut ws).await;
    assert_eq!(texts(&left), ["two", "old"]);
    assert!(matches!(before, Some(ChatEvent::LiveMessage { message }) if message == list[0]));
    until(
        &mut ws,
        |e| matches!(e, ChatEvent::TextDelta { text } if text == "Read three."),
    )
    .await;
    let input = fs::read_to_string(cockpit.path("input")).unwrap();
    let let_go: Vec<&str> = input
        .lines()
        .filter(|line| line.contains("background_tasks"))
        .collect();
    assert!(let_go.len() == 1 && let_go[0].contains("\"t1\""));
    assert_eq!(input.matches("\"priority\":\"now\"").count(), 1);

    // Not confirmed when the run ends, but then nobody can have read it.
    say(&mut ws, "slow", None).await;
    let slow = next_list(&mut ws).await.0.pop().unwrap().id;
    change(&mut ws, "withdraw", &slow).await;
    fs::write(cockpit.path("go"), "").unwrap();
    let frames = whole_run(&mut ws).await;
    let is_back = |f: &ChatFrame| matches!(&f.event, ChatEvent::Withdrawn { id } if *id == slow);
    assert!(frames.iter().any(is_back));
    assert_eq!(waiting(&frames), [vec!["two", "old"]]);
}

#[tokio::test]
async fn a_message_for_a_subagent_keeps_its_address_when_hurried() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "queue").await;
    until(
        &mut ws,
        |e| matches!(e, ChatEvent::Task { task } if task.key == "t2"),
    )
    .await;
    say(&mut ws, "look left", Some("t2")).await;
    let sent = next_list(&mut ws).await.0.pop().unwrap();
    change(&mut ws, "send_now", &sent.id).await;
    let now = next_list(&mut ws).await.0.pop().unwrap();
    assert_eq!((now.to, now.to_title), (sent.to, sent.to_title));
    assert_eq!(now.was, Some(sent.id));
    let read = until(&mut ws, |e| matches!(e, ChatEvent::TextDelta { .. })).await;
    assert_eq!(heard(&read).len(), 1);
    let input = fs::read_to_string(cockpit.path("input")).unwrap();
    let line = input.lines().find(|line| line.contains("\"now\"")).unwrap();
    assert!(line.contains("cockpit_to_subagent") && line.contains(&now.id));
    send(&mut ws, json!({"type":"abort"})).await;
    whole_run(&mut ws).await;
}

/// However a message and the end of the run cross, it is read, refused or starts the
/// next run, and only one of these.
#[tokio::test]
async fn no_message_gets_lost_at_the_end() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    let (mut read, mut late) = (0, 0);
    for round in 0..12 {
        let _ = fs::remove_file(cockpit.path("go"));
        prompt(&mut ws, "app", "hold").await;
        let mut frames = until(&mut ws, |e| matches!(e, ChatEvent::TextDelta { .. })).await;
        let go = cockpit.path("go");
        let end = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(3 * round)).await;
            fs::write(go, "").unwrap();
        });
        for i in 0..4 {
            say(&mut ws, &format!("{round}.{i}"), None).await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        end.await.unwrap();
        // How many were read, start another run and were refused.
        let settled = |frames: &[ChatFrame]| {
            let prompts = frames.iter().filter_map(|f| match &f.event {
                ChatEvent::UserMessage { text, .. } if text != "hold" => Some(text),
                _ => None,
            });
            let later = prompts
                .map(|text| text.split("\n\n").count())
                .sum::<usize>();
            let errors = frames.iter().filter(|f| f.run_id == 0).count();
            (heard(frames).len(), later, errors)
        };
        let is_over = |frames: &[ChatFrame]| {
            let states = |wanted: RunState| {
                let wanted = ChatEvent::Status { state: wanted };
                frames.iter().filter(|f| f.event == wanted).count()
            };
            states(RunState::Idle) > 0 && states(RunState::Idle) == states(RunState::Running)
        };
        let sum = |(a, b, c): (usize, usize, usize)| a + b + c;
        while !is_over(&frames) || sum(settled(&frames)) < 4 {
            frames.push(frame(&mut ws).await);
        }
        let all = settled(&frames);
        assert_eq!(sum(all), 4);
        read += all.0;
        // Which of the two happens to a late one is up to the timing.
        late += all.1 + all.2;
    }
    assert!(read > 0 && late > 0, "{read} read, {late} late");
}

/// The next question on this socket.
async fn question(ws: &mut Ws) -> Question {
    loop {
        if let ChatEvent::Question { question } = frame(ws).await.event {
            return question;
        }
    }
}

async fn closed(ws: &mut Ws) -> (String, QuestionOutcome) {
    loop {
        if let ChatEvent::QuestionClosed { id, outcome } = frame(ws).await.event {
            return (id, outcome);
        }
    }
}

async fn refused(ws: &mut Ws) -> (String, String) {
    loop {
        if let ChatEvent::AnswerRefused { id, message } = frame(ws).await.event {
            return (id, message);
        }
    }
}

async fn answer(ws: &mut Ws, id: &str, answer: Value) {
    send(ws, json!({"type":"answer","id":id,"answer":answer})).await;
}

impl Cockpit {
    /// The answers that the CLI has got so far: request ids and what was said.
    fn answers(&self) -> Vec<(String, Value)> {
        let lines = fs::read_to_string(self.path("answers")).unwrap_or_default();
        let line = |line: &str| {
            let line: Value = serde_json::from_str(line).unwrap();
            let response = &line["response"];
            let id = response["request_id"].as_str().unwrap().to_owned();
            (id, response["response"].clone())
        };
        lines.lines().map(line).collect()
    }

    /// Whether the folder and the chat are marked as waiting for the user.
    async fn is_waiting(&self) -> (bool, bool) {
        let folders: Vec<FolderInfo> = self.json("/api/folders").await;
        let sessions: Vec<SessionSummary> = self.json("/api/folders/app/sessions").await;
        let session = sessions.iter().find(|s| s.session_id == ID).unwrap();
        let folder = folders.iter().find(|f| f.name == "app").unwrap();
        (folder.waiting, session.waiting)
    }
}

fn went_on(frames: &[ChatFrame]) -> bool {
    text_of(frames).ends_with("Went on.") && done(frames) == (false, false)
}

#[tokio::test]
async fn only_the_offered_rule_can_be_remembered() {
    let cockpit = Cockpit::with_codex();
    let mut claude = cockpit.chat(ID).await;
    idle_hello(&mut claude).await;
    let (_, codex) = cockpit.codex_chat().await;
    for (mut ws, rule, where_saved) in [
        (claude, "git status", ".claude/settings.local.json"),
        (codex, "pwd", "rules/default.rules"),
    ] {
        prompt(&mut ws, "app", "ask save rule").await;
        let q = question(&mut ws).await;
        let shown = q.save_rule.unwrap();
        assert!(shown.contains(rule) && shown.contains(where_saved));
        answer(&mut ws, &q.id, json!({"decision":"allow_always"})).await;
        assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    }
    let answers = cockpit.answers();
    assert_eq!(
        answers[0].1["updatedPermissions"][0]["rules"][0]["ruleContent"],
        "git status"
    );
    let (_, mut ws) = cockpit.codex_chat().await;
    prompt(&mut ws, "app", "approve").await;
    let q = question(&mut ws).await;
    assert!(q.save_rule.is_none());
    answer(&mut ws, &q.id, json!({"decision":"allow_always"})).await;
    assert_eq!(refused(&mut ws).await.0, q.id);
    answer(&mut ws, &q.id, json!({"decision":"allow"})).await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
}

#[tokio::test]
async fn mcp_forms_and_agent_settings_for_both_agents() {
    let cockpit = Cockpit::with_codex();
    let mut claude = cockpit.chat(ID).await;
    idle_hello(&mut claude).await;
    let (_, codex) = cockpit.codex_chat().await;
    for mut ws in [claude, codex] {
        prompt(&mut ws, "app", "mcp form").await;
        let q = question(&mut ws).await;
        let About::Choices { questions } = q.about else {
            panic!("missing MCP form")
        };
        assert!(questions[0].header.contains("notes"));
        assert!(questions.iter().all(|field| field.fixed && field.mcp));
        assert!(questions.iter().any(|field| field.optional));
        answer(
            &mut ws,
            &q.id,
            json!({"decision":"allow","answers":{"region":"INVALID"}}),
        )
        .await;
        assert_eq!(refused(&mut ws).await.0, q.id);
        answer(
            &mut ws,
            &q.id,
            json!({"decision":"allow","answers":{"region":"A","latest":"false"}}),
        )
        .await;
        assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    }
    assert_eq!(
        cockpit.answers()[0].1,
        json!({"action":"accept","content":{"region":"A","latest":false}})
    );
    let path = "/api/folders/app/agents";
    let root = cockpit.path("Developer/app");
    fs::create_dir_all(root.join(".claude")).unwrap();
    fs::write(
        root.join(".claude/settings.json"),
        r#"{"hooks":{"PreToolUse":[{"command":"private"}]}}"#,
    )
    .unwrap();
    let listed: Value = cockpit.json(path).await;
    assert!(!listed.to_string().contains("private"));
    let ids = |agent: &str, kind: &str| {
        let items = listed[agent][kind].as_array().unwrap().iter();
        json!(items.map(|i| json!([i["id"], i["on"]])).collect::<Vec<_>>())
    };
    assert_eq!(ids("claude", "skills"), json!([["summarize", null]]));
    assert_eq!(listed["claude"]["servers"]["docs"], "Sign in required");
    assert_eq!(
        ids("claude", "plugins"),
        json!([["files@shop", true], ["fixed@org", null]])
    );
    assert_eq!(listed["claude"]["hooks"], json!(["PreToolUse · project"]));
    assert_eq!(
        ids("codex", "skills"),
        json!([["audit", true], ["off", false]])
    );
    assert_eq!(ids("codex", "plugins"), json!([["labels@shop", true]]));
    for (agent, kind, id) in [
        ("claude", "plugin", "files@shop"),
        ("codex", "plugin", "labels@shop"),
        ("codex", "skill", "audit"),
    ] {
        for on in [false, true] {
            let body = json!({"agent":agent,"kind":kind,"id":id,"on":on});
            let reply = cockpit.job_request(Method::POST, path, body).await;
            assert_eq!(reply.0, StatusCode::OK, "{reply:?}");
            let now: Value = cockpit.json(path).await;
            let mut items = now[agent][format!("{kind}s")].as_array().unwrap().iter();
            assert_eq!(items.find(|i| i["id"] == id).unwrap()["on"], on);
        }
    }
    for (agent, kind, id) in [
        ("claude", "plugin", "fixed@org"),
        ("claude", "plugin", "unknown@shop"),
        ("claude", "skill", "summarize"),
        ("codex", "plugin", "unknown"),
    ] {
        let body = json!({"agent":agent,"kind":kind,"id":id,"on":false});
        let reply = cockpit.job_request(Method::POST, path, body).await;
        assert_eq!(reply.0, StatusCode::BAD_REQUEST, "{id}");
    }
    assert_eq!(listed["codex"]["hooks"], json!(["sessionStart · user"]));
    assert_eq!(listed["codex"]["servers"]["source"], "Failed");
    assert_eq!(listed["codex"]["servers"]["notes"], "Sign in required");
    for (agent, file) in [("claude", "CLAUDE.md"), ("codex", "AGENTS.md")] {
        let body = json!({"agent":agent,"original":"","text":"Use the tests."});
        let response = cockpit.job_request(Method::PUT, path, body.clone()).await;
        assert_eq!(response.0, StatusCode::OK, "{response:?}");
        assert_eq!(
            fs::read_to_string(root.join(file)).unwrap(),
            "Use the tests."
        );
        assert_eq!(
            cockpit.job_request(Method::PUT, path, body).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    fs::remove_file(root.join("AGENTS.md")).unwrap();
    std::os::unix::fs::symlink(root.join("CLAUDE.md"), root.join("AGENTS.md")).unwrap();
    let listed: Value = cockpit.json(path).await;
    assert!(listed["codex"]["instructions"].is_null());
    let body = json!({"agent":"codex","original":"Use the tests.","text":"Unsafe"});
    assert_eq!(
        cockpit.job_request(Method::PUT, path, body).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        fs::read_to_string(root.join("CLAUDE.md")).unwrap(),
        "Use the tests."
    );
}

#[tokio::test]
async fn pictures_of_a_chat_are_found_and_nothing_else() {
    let cockpit = Cockpit::start();
    let outside = tempfile::Builder::new()
        .prefix("picture")
        .tempdir_in("/tmp")
        .unwrap();
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
    let shot = outside.path().join("shot-one.png");
    fs::write(&shot, png).unwrap();
    fs::write(outside.path().join("notes.png"), "KEY=1").unwrap();
    let root = cockpit.path("Developer/app");
    fs::create_dir_all(root.join("deep/out")).unwrap();
    fs::write(root.join("deep/out/page.png"), png).unwrap();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", &format!("see {}", shot.display())).await;
    whole_run(&mut ws).await;
    let ask = async |name: &str| {
        let path = format!("/api/sessions/{ID}/picture?folder=app&name={name}");
        cockpit.job_request(Method::GET, &path, json!(null)).await
    };
    for name in [shot.to_str().unwrap(), "deep/out/page.png", "page.png"] {
        let reply = ask(name).await;
        assert_eq!(reply.0, StatusCode::OK, "{name} {reply:?}");
        assert!(format!("{reply:?}").contains("data:image/png;base64,"));
    }
    let secret = outside.path().join("notes.png");
    for name in [
        secret.to_str().unwrap(),
        "/etc/hosts",
        "gone.png",
        "../x.png",
    ] {
        assert_eq!(ask(name).await.0, StatusCode::BAD_REQUEST, "{name}");
    }
}

#[tokio::test]
async fn manual_approvals_only_tighten_the_daemon_policy() {
    let home = prepare();
    let dir = home.path().join("fake");
    fs::create_dir(&dir).unwrap();
    let cockpit = Cockpit::start_with(
        home,
        &[
            ("CLAUDE_PERMISSION_MODE", "bypassPermissions"),
            ("CODEX_HOME", dir.to_str().unwrap()),
            (
                "CODEX_BIN",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-codex.py"),
            ),
        ],
    );
    let options: PromptOptions = cockpit.json("/api/options").await;
    assert!(options.claude_manual && options.codex_manual);
    let mut claude = cockpit.chat(ID).await;
    idle_hello(&mut claude).await;
    let (_, codex) = cockpit.codex_chat().await;
    for mut ws in [claude, codex] {
        send(
            &mut ws,
            json!({"type":"prompt","folder":"app","text":"limited","options":{"ask_first":true}}),
        )
        .await;
        assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    }
    assert!(read_trimmed(&cockpit.path("args")).contains("--permission-mode manual"));
}

#[tokio::test]
async fn a_question_reaches_all_devices_and_has_one_answer() {
    let cockpit = Cockpit::start();
    let mut events = cockpit.ws("/ws/events").await;
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "ask").await;
    let asked = question(&mut ws).await;
    let args = fs::read_to_string(cockpit.path("args")).unwrap();
    assert!(args.contains("--permission-prompt-tool stdio"), "{args}");
    assert!(args.contains("--permission-mode acceptEdits"), "{args}");
    assert_eq!(
        (asked.session_id.as_str(), asked.folder.as_str()),
        (ID, "app")
    );
    assert_eq!(asked.tool_use_id.as_deref(), Some("t1"));
    assert_eq!(asked.agent, None);
    let input = json!({"command":"cd a; rm -rf b/*","description":"Empty the folder"});
    assert_eq!(
        asked.about,
        About::Tool {
            name: "Bash".into(),
            input: input.clone(),
            is_cut: false,
            description: Some("Empty the folder".into()),
            reason: Some("Dangerous rm operation on b/*".into()),
        }
    );
    assert_eq!(cockpit.is_waiting().await, (true, true));

    // A device that comes later sees it as well, and a message is no answer.
    let mut late = cockpit.chat(ID).await;
    assert_eq!(question(&mut late).await, asked);
    say(&mut late, "yes, allow it", None).await;
    until(&mut late, |e| matches!(e, ChatEvent::LiveMessage { .. })).await;
    until(&mut late, |e| matches!(e, ChatEvent::Waiting { .. })).await;
    for odd in [json!({}), json!("allow"), json!({"decision":"yes"})] {
        answer(&mut late, &asked.id, odd).await;
        assert!(refusal(&mut late).await.contains("not understand"));
    }
    answer(&mut late, "r1", json!({"decision":"allow"})).await;
    assert!(refused(&mut late).await.1.contains("no such question"));
    let with_answers = json!({"decision":"allow","answers":{"command":"ls"}});
    answer(&mut late, &asked.id, with_answers).await;
    assert_eq!(refused(&mut late).await.0, asked.id);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(cockpit.answers(), []);

    // Both answer at once; what is allowed is the daemon's own copy of the input.
    let other_input = json!({"decision":"allow","updatedInput":{"command":"evil"},"input":"evil"});
    answer(&mut late, &asked.id, other_input).await;
    assert_eq!(
        closed(&mut ws).await,
        (asked.id.clone(), QuestionOutcome::Allowed)
    );
    answer(&mut ws, &asked.id, json!({"decision":"deny"})).await;
    let (id, reason) = refused(&mut ws).await;
    assert_eq!(id, asked.id);
    assert!(reason.contains("already been allowed"), "{reason}");
    assert!(went_on(&whole_run(&mut late).await));
    assert_eq!(
        cockpit.answers(),
        [(
            "r1".to_owned(),
            json!({"behavior":"allow","updatedInput":input})
        )]
    );
    assert_eq!(cockpit.is_waiting().await, (false, false));

    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    answer(&mut ws, &asked.id, json!({"decision":"allow"})).await;
    assert!(refused(&mut ws).await.1.contains("no such question"));

    let mut seen = Vec::new();
    while let Ok(message) = timeout(Duration::from_millis(500), events.next()).await {
        let message = message.unwrap().unwrap();
        let event = message.to_text().ok().map(serde_json::from_str);
        if let Some(Ok(
            event @ (DashboardEvent::QuestionAsked { .. } | DashboardEvent::QuestionClosed { .. }),
        )) = event
        {
            seen.push(event);
        }
    }
    let (folder, session_id) = ("app".to_owned(), ID.to_owned());
    assert_eq!(
        seen,
        [
            DashboardEvent::QuestionAsked {
                folder: folder.clone(),
                session_id: session_id.clone(),
                question_id: asked.id.clone(),
                title: Some("ask".into()),
                summary: "Bash: cd a; rm -rf b/*".into(),
                by_subagent: false,
            },
            DashboardEvent::QuestionClosed {
                folder,
                session_id,
                question_id: asked.id,
                outcome: QuestionOutcome::Allowed,
            },
        ]
    );
}

#[tokio::test]
async fn a_no_can_say_what_to_do_instead() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "ask").await;
    let asked = question(&mut ws).await;
    let no = json!({"decision":"deny","message":"Move \"it\" to old/\ninstead"});
    answer(&mut ws, &asked.id, no).await;
    let frames = whole_run(&mut ws).await;
    assert!(went_on(&frames));
    assert!(frames.iter().any(|f| matches!(
        &f.event,
        ChatEvent::QuestionClosed {
            outcome: QuestionOutcome::Denied,
            ..
        }
    )));
    let answers = cockpit.answers();
    let [(_, reply)] = &answers[..] else {
        panic!("{answers:?}")
    };
    assert_eq!(reply["behavior"], "deny");
    let message = reply["message"].as_str().unwrap();
    assert!(
        message.ends_with("Move \"it\" to old/\ninstead"),
        "{message}"
    );

    // Plans, and questions of Claude itself.
    prompt(&mut ws, "app", "ask plan").await;
    let asked = question(&mut ws).await;
    assert!(matches!(&asked.about, About::Plan { plan, .. } if plan.starts_with("# The plan\n")));
    answer(&mut ws, &asked.id, json!({"decision":"allow"})).await;
    assert!(went_on(&whole_run(&mut ws).await));
    let approved = &cockpit.answers()[1].1;
    assert_eq!(approved["behavior"], "allow");
    assert_eq!(approved["updatedInput"]["planFilePath"], "/x/plan.md");

    prompt(&mut ws, "app", "ask choices").await;
    let asked = question(&mut ws).await;
    assert!(matches!(&asked.about, About::Choices { questions } if questions.len() == 2));
    answer(&mut ws, &asked.id, json!({"decision":"allow"})).await;
    assert!(refused(&mut ws).await.1.contains("Which color?"));
    let answers = json!({"Which color?":"Teal","Which sizes?":"S, L"});
    let chosen = json!({"decision":"allow","answers":answers});
    answer(&mut ws, &asked.id, chosen).await;
    assert!(went_on(&whole_run(&mut ws).await));
    let input = &cockpit.answers()[2].1["updatedInput"];
    assert_eq!(input["answers"], answers);
    assert_eq!(input["questions"][1]["multiSelect"], true);
}

/// Claude and two subagents ask, and the turn itself is over meanwhile.
#[tokio::test]
async fn several_questions_wait_side_by_side() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "ask three").await;
    let mut asked = Vec::new();
    for _ in 0..3 {
        asked.push(question(&mut ws).await);
    }
    let agent = asked[1].agent.as_ref().unwrap();
    assert_eq!(agent.key.as_deref(), Some("t9"));
    assert_eq!(agent.title, "Tidy up");
    assert_eq!(agent.agent_type.as_deref(), Some("Explore"));
    let unknown = asked[2].agent.as_ref().unwrap();
    assert_eq!((unknown.key.as_deref(), unknown.title.as_str()), (None, ""));
    assert_eq!(asked[0].agent, None);
    // Longer than a turn without a question would keep the input open.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(cockpit.is_waiting().await, (true, true));

    answer(&mut ws, &asked[1].id, json!({"decision":"allow"})).await;
    assert_eq!(closed(&mut ws).await.0, asked[1].id);
    // Only those that are still open come up on another device.
    let mut late = cockpit.chat(ID).await;
    assert_eq!(question(&mut late).await, asked[0]);
    assert_eq!(question(&mut late).await, asked[2]);
    assert_eq!(closed(&mut late).await.0, asked[1].id);
    answer(&mut late, &asked[2].id, json!({"decision":"deny"})).await;
    assert_eq!(closed(&mut ws).await.0, asked[2].id);
    assert_eq!(cockpit.is_waiting().await, (true, true));
    answer(&mut ws, &asked[0].id, json!({"decision":"allow"})).await;
    let frames = whole_run(&mut ws).await;
    assert_eq!(done(&frames), (false, false));
    assert!(text_of(&frames).ends_with("All answered."));
    let behaviors: Vec<_> = cockpit
        .answers()
        .into_iter()
        .map(|(id, reply)| (id, reply["behavior"].as_str().unwrap().to_owned()))
        .collect();
    let said = |id: &str, behavior: &str| (id.to_owned(), behavior.to_owned());
    assert_eq!(
        behaviors,
        [said("r2", "allow"), said("r3", "deny"), said("r1", "allow")]
    );
    // What nobody can answer here is refused, or the CLI would wait for it.
    let early = fs::read_to_string(cockpit.path("early")).unwrap();
    assert!(early.contains("\"subtype\":\"error\"") && early.contains("\"r4\""));
}

#[tokio::test]
async fn questions_do_not_outlive_what_asked_them() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    for (text, outcome) in [
        ("ask cancel", (false, false)),
        ("ask crash", (true, false)),
        ("ask", (false, true)),
    ] {
        prompt(&mut ws, "app", text).await;
        let asked = question(&mut ws).await;
        if text == "ask" {
            send(&mut ws, json!({"type":"abort"})).await;
        } else {
            fs::write(cockpit.path("go"), "").unwrap();
        }
        assert_eq!(
            closed(&mut ws).await,
            (asked.id.clone(), QuestionOutcome::Withdrawn),
            "{text}"
        );
        answer(&mut ws, &asked.id, json!({"decision":"allow"})).await;
        let mut refusals = 0;
        let mut frames = Vec::new();
        while refusals == 0 || !matches!(frames.last(), Some(ChatEvent::Status { .. })) {
            match frame(&mut ws).await.event {
                ChatEvent::AnswerRefused { id, .. } if id == asked.id => refusals += 1,
                event => frames.push(event),
            }
        }
        let ended = frames.iter().find_map(|event| match event {
            ChatEvent::Done {
                is_error, aborted, ..
            } => Some((*is_error, *aborted)),
            _ => None,
        });
        assert_eq!(ended, Some(outcome), "{text}");
        assert_eq!(cockpit.is_waiting().await, (false, false));
        let _ = fs::remove_file(cockpit.path("go"));
    }
    assert_eq!(cockpit.answers(), []);
}

// ---------------------------------------------------------------- sessions elsewhere

/// The hook in an editor or a terminal, waiting for the daemon.
struct Hook {
    process: Child,
    started: Instant,
}

impl Drop for Hook {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Hook {
    async fn end(&mut self) {
        eventually(|| self.process.try_wait().unwrap().is_some()).await;
    }

    /// What it has printed for Claude Code. It must never fail, as that could be shown.
    async fn decision(mut self) -> Value {
        self.end().await;
        assert!(self.process.wait().unwrap().success());
        let mut said = String::new();
        std::io::Read::read_to_string(&mut self.process.stdout.take().unwrap(), &mut said).unwrap();
        if said.is_empty() {
            return Value::Null;
        }
        let said: Value = serde_json::from_str(&said).unwrap();
        assert_eq!(
            said["hookSpecificOutput"]["hookEventName"],
            "PermissionRequest"
        );
        said["hookSpecificOutput"]["decision"].clone()
    }
}

fn permission(tool: &str, input: Value) -> Value {
    json!({"hook_event_name":"PermissionRequest","session_id":ID,"permission_mode":"default",
           "tool_name":tool,"tool_input":input,"cwd":"/x","transcript_path":"/x"})
}

fn removal() -> Value {
    let input = json!({"command":"rm -rf b/*","description":"Empty the folder"});
    permission("Bash", input)
}

impl Cockpit {
    /// The file with the token, as the installer makes it.
    fn env_file(&self, address: &str, token: &str) -> PathBuf {
        let path = self.path("hook env");
        let text = format!("BIND_ADDR={address}\nAGENT_AUTH_TOKEN={token}\n");
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    fn hook(&self, entrypoint: &str, event: &Value) -> Hook {
        self.hook_with(entrypoint, event, &self.env_file(&self.address, TOKEN))
    }

    fn hook_with(&self, entrypoint: &str, event: &Value, env_file: &Path) -> Hook {
        let started = Instant::now();
        let mut process = Command::new(env!("CARGO_BIN_EXE_cockpit"))
            .args(["hooks", "ask", "--env-file"])
            .arg(env_file)
            .env_clear()
            .env("CLAUDE_CODE_ENTRYPOINT", entrypoint)
            // What a project could set.
            .env("BIND_ADDR", "127.0.0.1:9")
            .env("AGENT_AUTH_TOKEN", "x".repeat(40))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = process.stdin.take().unwrap();
        std::io::Write::write_all(&mut stdin, event.to_string().as_bytes()).unwrap();
        Hook { process, started }
    }

    /// The chat that an editor or terminal has open.
    fn open_elsewhere(&self) -> PathBuf {
        self.elsewhere_is("busy");
        self.write_transcript("app", ID, &[self.user("app", "Tidy up")])
    }

    fn elsewhere_is(&self, status: &str) {
        let me = std::process::id();
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
        fs::create_dir_all(self.path("cc/sessions")).unwrap();
        let session = json!({"pid":me,"sessionId":ID,"cwd":self.path("Developer/app"),
                             "status":status,"startedAt":now});
        let file = self.path(&format!("cc/sessions/{me}.json"));
        fs::write(file, session_file(session)).unwrap();
    }
}

#[tokio::test]
async fn questions_from_elsewhere_are_answered_here() {
    let cockpit = Cockpit::start();
    cockpit.open_elsewhere();
    let mut events = cockpit.ws("/ws/events").await;
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;

    let hook = cockpit.hook("claude-vscode", &removal());
    let asked = question(&mut ws).await;
    assert_eq!(
        (asked.session_id.as_str(), asked.folder.as_str()),
        (ID, "app")
    );
    let elsewhere = asked.elsewhere.unwrap();
    assert_eq!(
        (elsewhere.place, elsewhere.asks_too),
        (Window::Editor, true)
    );
    assert_eq!(
        asked.about,
        About::Tool {
            name: "Bash".into(),
            input: json!({"command":"rm -rf b/*","description":"Empty the folder"}),
            is_cut: false,
            description: Some("Empty the folder".into()),
            reason: None,
        }
    );
    assert_eq!(cockpit.is_waiting().await, (true, true));
    // Another device comes later.
    let mut late = cockpit.chat(ID).await;
    idle_hello(&mut late).await;
    assert_eq!(question(&mut late).await, asked);
    answer(&mut late, &asked.id, json!({"decision":"yes"})).await;
    assert!(refusal(&mut late).await.contains("not understand"));
    answer(&mut late, &asked.id, json!({"decision":"allow"})).await;
    assert_eq!(
        closed(&mut ws).await,
        (asked.id.clone(), QuestionOutcome::Allowed)
    );
    answer(&mut ws, &asked.id, json!({"decision":"deny"})).await;
    assert!(refused(&mut ws).await.1.contains("already been allowed"));
    // With an input Claude Code would ask again.
    assert_eq!(hook.decision().await, json!({"behavior":"allow"}));
    assert_eq!(cockpit.is_waiting().await, (false, false));

    // It asks on in spite of the answer.
    cockpit.elsewhere_is("waiting");
    let notice = until(&mut ws, |e| matches!(e, ChatEvent::Notice { .. })).await;
    let ChatEvent::Notice { text } = &notice.last().unwrap().event else {
        panic!()
    };
    assert!(text.contains("still waits"), "{text}");
    cockpit.elsewhere_is("busy");

    let hook = cockpit.hook("cli", &removal());
    let asked = question(&mut ws).await;
    assert_eq!(asked.elsewhere.unwrap().place, Window::Terminal);
    let no = json!({"decision":"deny","message":"Use mv"});
    answer(&mut ws, &asked.id, no).await;
    let decision = hook.decision().await;
    assert_eq!(decision["behavior"], "deny");
    let message = decision["message"].as_str().unwrap();
    assert!(message.ends_with("the user said:\nUse mv"), "{message}");

    let input = json!({"questions":[{"question":"Which?","header":"W","options":[{"label":"A"}]}]});
    let hook = cockpit.hook("cli", &permission("AskUserQuestion", input));
    let asked = question(&mut ws).await;
    let chosen = json!({"decision":"allow","answers":{"Which?":"A"}});
    answer(&mut ws, &asked.id, chosen).await;
    let decision = hook.decision().await;
    let updated = &decision["updatedInput"];
    assert_eq!(updated["answers"], json!({"Which?":"A"}));
    assert_eq!(updated["questions"][0]["header"], "W");

    let mut seen = Vec::new();
    while seen.len() < 6 {
        let event = serde_json::from_str(next(&mut events).await.to_text().unwrap()).unwrap();
        match event {
            DashboardEvent::QuestionAsked { title, summary, .. } => {
                assert_eq!(title.as_deref(), Some("Tidy up"));
                seen.push(summary);
            }
            DashboardEvent::QuestionClosed { outcome, .. } => seen.push(format!("{outcome:?}")),
            _ => {}
        }
    }
    assert_eq!(
        seen,
        [
            "Bash: rm -rf b/*",
            "Allowed",
            "Bash: rm -rf b/*",
            "Denied",
            "Which?",
            "Allowed"
        ]
    );
}

#[tokio::test]
async fn questions_settled_elsewhere_go_away() {
    let cockpit = Cockpit::start();
    let transcript = cockpit.open_elsewhere();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    let withdrawn = |asked: &Question| (asked.id.clone(), QuestionOutcome::Withdrawn);

    // A no there ends the hook.
    let mut hook = cockpit.hook("cli", &removal());
    let asked = question(&mut ws).await;
    let pid = hook.process.id().to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    assert_eq!(closed(&mut ws).await, withdrawn(&asked));
    hook.end().await;
    answer(&mut ws, &asked.id, json!({"decision":"allow"})).await;
    assert!(refused(&mut ws).await.1.contains("waits for this"));
    assert_eq!(cockpit.is_waiting().await, (false, false));

    // After a yes the session goes on, while the hook still waits.
    let hook = cockpit.hook("cli", &removal());
    let asked = question(&mut ws).await;
    cockpit.elsewhere_is("waiting");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(cockpit.is_waiting().await, (true, true));
    cockpit.elsewhere_is("busy");
    assert_eq!(closed(&mut ws).await, withdrawn(&asked));
    assert_eq!(hook.decision().await, Value::Null);

    // Or the call has a result, whatever else is still being asked.
    let hook = cockpit.hook("claude-vscode", &removal());
    let asked = question(&mut ws).await;
    cockpit.elsewhere_is("waiting");
    tokio::time::sleep(Duration::from_millis(800)).await;
    let input = removal()["tool_input"].clone();
    let mut lines = fs::read_to_string(&transcript).unwrap();
    for line in [
        json!({"type":"assistant","message":{"content":[
            {"type":"tool_use","id":"t1","name":"Bash","input":input}]}}),
        json!({"type":"user","message":{"content":[
            {"tool_use_id":"t1","type":"tool_result","content":"done"}]}}),
    ] {
        lines += &format!("{line}\n");
    }
    fs::write(&transcript, lines).unwrap();
    assert_eq!(closed(&mut ws).await, withdrawn(&asked));
    assert_eq!(hook.decision().await, Value::Null);

    // The session is gone, but not its hook.
    let hook = cockpit.hook("cli", &removal());
    let asked = question(&mut ws).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let session = format!("cc/sessions/{}.json", std::process::id());
    fs::remove_file(cockpit.path(&session)).unwrap();
    assert_eq!(closed(&mut ws).await, withdrawn(&asked));
    assert_eq!(hook.decision().await, Value::Null);
}

/// Whatever is not a clear answer leaves the question to Claude Code, and soon.
#[tokio::test]
async fn the_hook_steps_aside() {
    let mut cockpit = Cockpit::start();
    cockpit.open_elsewhere();
    const SOON: Duration = Duration::from_secs(3);
    let aside = async |hook: Hook, why: &str| {
        let started = hook.started;
        assert_eq!(hook.decision().await, Value::Null, "{why}");
        assert!(started.elapsed() < SOON, "{why}");
    };
    // Nobody could answer, and the dialog there would wait for the hook.
    let mut agent = removal();
    agent["agent_id"] = "a1".into();
    agent["agent_type"] = "Explore".into();
    aside(cockpit.hook("cli", &agent), "a subagent without a viewer").await;
    let mut bypass = removal();
    bypass["permission_mode"] = "bypassPermissions".into();
    aside(cockpit.hook("claude-vscode", &bypass), "bypass, no viewer").await;
    aside(cockpit.hook("sdk-cli", &removal()), "unattended").await;
    aside(cockpit.hook("", &removal()), "not in Claude Code").await;
    let mut unknown = removal();
    unknown["session_id"] = "00000000-0000-4000-8000-000000000000".into();
    aside(cockpit.hook("cli", &unknown), "a chat outside of cockpit").await;
    unknown["session_id"] = "../../etc".into();
    aside(cockpit.hook("cli", &unknown), "not a session id").await;
    aside(cockpit.hook("cli", &json!({"a":1})), "not a question").await;
    let wrong = cockpit.env_file(&cockpit.address, &TOKEN.replace('0', "1"));
    aside(cockpit.hook_with("cli", &removal(), &wrong), "wrong token").await;
    let missing = cockpit.path("nothing here");
    aside(
        cockpit.hook_with("cli", &removal(), &missing),
        "no env file",
    )
    .await;
    let remote = cockpit.env_file("10.1.2.3:4123", TOKEN);
    aside(
        cockpit.hook_with("cli", &removal(), &remote),
        "not loopback",
    )
    .await;

    // A daemon that hangs.
    let pid = cockpit.process.id().to_string();
    let signal = |name: &str| {
        let status = Command::new("kill").args([name, &pid]).status();
        assert!(status.unwrap().success());
    };
    signal("-STOP");
    aside(cockpit.hook("cli", &removal()), "a daemon that hangs").await;
    signal("-CONT");
    // It may find that question only now, without anybody waiting for it.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(cockpit.is_waiting().await, (false, false));

    // One that stops while the hook waits, which it says to nobody.
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    let hook = cockpit.hook("cli", &removal());
    let asked = question(&mut ws).await;
    signal("-TERM");
    assert_eq!(
        closed(&mut ws).await,
        (asked.id, QuestionOutcome::Withdrawn)
    );
    aside(hook, "a daemon that stops").await;
    eventually(|| cockpit.process.try_wait().unwrap().is_some()).await;
    aside(cockpit.hook("cli", &removal()), "no daemon").await;
}

#[tokio::test]
async fn a_killed_daemon_decides_nothing() {
    let mut cockpit = Cockpit::start();
    cockpit.open_elsewhere();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    let hook = cockpit.hook("cli", &removal());
    question(&mut ws).await;
    cockpit.process.kill().unwrap();
    assert_eq!(hook.decision().await, Value::Null);
}

/// The dialog in the terminal waits for the hook when a subagent asks.
#[tokio::test]
async fn a_subagent_in_a_terminal_does_not_wait_long() {
    let cockpit = Cockpit::start();
    cockpit.open_elsewhere();
    let _events = cockpit.ws("/ws/events").await;
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    let mut agent = removal();
    agent["agent_id"] = "a1".into();
    agent["agent_type"] = "Explore".into();
    let hook = cockpit.hook("cli", &agent);
    let asked = question(&mut ws).await;
    let elsewhere = asked.elsewhere.unwrap();
    assert_eq!((elsewhere.asks_too, elsewhere.limit_secs), (false, 20));
    let asker = asked.agent.unwrap();
    assert_eq!(asker.agent_type.as_deref(), Some("Explore"));
    let limit = Duration::from_secs(20);
    let ended = timeout(limit + Duration::from_secs(3), async {
        while let Some(Ok(message)) = ws.next().await {
            if message
                .to_text()
                .is_ok_and(|text| text.contains("question_closed"))
            {
                return;
            }
        }
    });
    ended.await.unwrap();
    assert!(hook.started.elapsed() >= limit);
    assert_eq!(hook.decision().await, Value::Null);
}

/// The CLI asks for these on its output; the hook must not ask a second time.
#[tokio::test]
async fn own_runs_are_not_asked_about_twice() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "ask").await;
    let asked = question(&mut ws).await;
    cockpit.write_transcript("app", ID, &[cockpit.user("app", "ask")]);
    for entrypoint in ["sdk-cli", "cli"] {
        let hook = cockpit.hook(entrypoint, &removal());
        assert_eq!(hook.decision().await, Value::Null);
    }
    let mut late = cockpit.chat(ID).await;
    assert_eq!(question(&mut late).await, asked);
    answer(&mut late, &asked.id, json!({"decision":"allow"})).await;
    let frames = whole_run(&mut late).await;
    assert!(went_on(&frames));
    let is_question = |f: &&ChatFrame| matches!(f.event, ChatEvent::Question { .. });
    assert_eq!(frames.iter().filter(is_question).count(), 0);
}

#[test]
fn the_hook_is_installed_only_on_request() {
    let home = prepare();
    let root = home.path().canonicalize().unwrap();
    let settings = root.join("cc/settings.json");
    let env_file = root.join("env");
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_cockpit"))
            .arg("hooks")
            .args(args)
            .env_clear()
            .env("HOME", &root)
            .current_dir(&root)
            .output()
            .unwrap();
        let text = [output.stdout, output.stderr].concat();
        let text = String::from_utf8(text).unwrap();
        assert!(!text.contains(TOKEN));
        (output.status.success(), text)
    };
    let before = "{\n  \"z\": 1,\n  \"a\": {\"API_KEY\": \"hidden\"}\n}\n";
    fs::write(&settings, before).unwrap();
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o640)).unwrap();
    let link = root.join("link.json");
    std::os::unix::fs::symlink(&settings, &link).unwrap();
    let files = || {
        let names = fs::read_dir(root.join("cc")).unwrap();
        let names = names.map(|e| e.unwrap().file_name().into_string().unwrap());
        let mut names: Vec<_> = names.filter(|n| n.starts_with("settings")).collect();
        names.sort();
        names
    };

    assert!(!run(&["install"]).0, "without an env file");
    fs::write(
        &env_file,
        format!("AGENT_AUTH_TOKEN={TOKEN}\nCLAUDE_DIR=~/cc\n"),
    )
    .unwrap();
    let env = env_file.to_str().unwrap();
    let (ok, dry) = run(&["install", "--env-file", env, "--dry-run"]);
    assert!(ok && dry.contains("hooks ask --env-file"), "{dry}");
    assert!(!dry.contains("hidden"));
    assert_eq!(fs::read_to_string(&settings).unwrap(), before);
    assert_eq!(files(), ["settings.json"]);

    // The path in the env file and the option lead to the same file.
    let (ok, text) = run(&["install", "--env-file", env]);
    assert!(ok && !text.contains("hidden"), "{text}");
    let installed = fs::read_to_string(&settings).unwrap();
    let value: Value = serde_json::from_str(&installed).unwrap();
    let hook = &value["hooks"]["PermissionRequest"][0]["hooks"][0];
    assert!(hook["command"].as_str().unwrap().contains(env));
    assert!(!installed.contains(TOKEN) && hook.get("onFailure").is_none());
    let names = files();
    assert_eq!(names.len(), 2, "{names:?}");
    let backup = root.join("cc").join(&names[1]);
    assert_eq!(fs::read_to_string(&backup).unwrap(), before);
    for file in [&settings, &backup] {
        let mode = fs::metadata(file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }
    let link = link.to_str().unwrap();
    assert!(run(&["install", "--env-file", env, "--settings", link]).0);
    assert_eq!(fs::read_to_string(&settings).unwrap(), installed);
    assert_eq!(files().len(), 2);

    let (ok, dry) = run(&["uninstall", "--settings", link, "--dry-run"]);
    assert!(ok && dry.contains("would change"), "{dry}");
    assert_eq!(fs::read_to_string(&settings).unwrap(), installed);
    assert!(run(&["uninstall", "--settings", link]).0);
    assert_eq!(fs::read_to_string(&settings).unwrap(), before);
    assert!(fs::symlink_metadata(link).unwrap().is_symlink());
    assert!(
        run(&["uninstall", "--settings", link])
            .1
            .contains("no hook")
    );

    fs::write(&settings, "{ // mine\n}").unwrap();
    let (ok, text) = run(&["install", "--env-file", env]);
    assert!(!ok && text.contains("Nothing was changed"), "{text}");
    assert_eq!(fs::read_to_string(&settings).unwrap(), "{ // mine\n}");
    for odd in [&["install", "--force"][..], &["remove"], &[], &["ask"]] {
        assert!(!run(odd).0, "{odd:?}");
    }
}

/// Stopping the daemon allows nothing.
#[tokio::test]
async fn shutdown_withdraws_questions() {
    let mut cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "ask").await;
    let asked = question(&mut ws).await;
    let pid = cockpit.process.id().to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    assert_eq!(
        closed(&mut ws).await,
        (asked.id, QuestionOutcome::Withdrawn)
    );
    assert_eq!(done(&whole_run(&mut ws).await), (false, true));
    eventually(|| cockpit.process.try_wait().unwrap().is_some()).await;
    assert_eq!(cockpit.answers(), []);
}

#[tokio::test]
async fn reconnecting_mid_run_replays_exactly() {
    let cockpit = Cockpit::start();
    cockpit.write_transcript("app", ID, &[cockpit.user("app", "before")]);
    let mut first = cockpit.chat(ID).await;
    idle_hello(&mut first).await;
    prompt(&mut first, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    let mut seen = Vec::new();
    while text_of(&seen) != "Hello " {
        seen.push(frame(&mut first).await);
    }

    let mut second = cockpit.chat(ID).await;
    prompt(&mut second, "app", "me too").await;
    let mut other = Vec::new();
    loop {
        let frame = frame(&mut second).await;
        if frame.run_id == 0 {
            assert!(
                matches!(frame.event, ChatEvent::Error { message } if message.contains("already"))
            );
            break;
        }
        other.push(frame);
    }
    assert_eq!(other, seen);

    // The run has already written its prompt, which the socket shows instead.
    let page = cockpit.history(ID).await;
    assert_eq!(page.items.len(), 1);
    assert!(page.completed_run_id.unwrap() < seen[0].run_id);
    let sessions: Vec<SessionSummary> = cockpit.json("/api/folders/app/sessions").await;
    assert!(sessions[0].running && !sessions[0].open_elsewhere);
    let folders: Vec<FolderInfo> = cockpit.json("/api/folders").await;
    assert!(folders[0].running);

    drop(first);
    fs::write(cockpit.path("go"), "").unwrap();
    other.extend(whole_run(&mut second).await);
    assert_ordered(&other);
    assert_eq!(text_of(&other), "Hello there");
    let page = cockpit.history(ID).await;
    assert_eq!(page.items.len(), 3);
    assert_eq!(page.completed_run_id, Some(seen[0].run_id));
    idle_hello(&mut cockpit.chat(ID).await).await;
}

#[tokio::test]
async fn aborting() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    send(&mut ws, json!({"type":"abort"})).await;
    idle_hello(&mut ws).await;

    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    let start = Instant::now();
    send(&mut ws, json!({"type":"abort"})).await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, true));
    assert!(start.elapsed() < Duration::from_secs(3));

    fs::remove_file(cockpit.path("started")).unwrap();
    let other = "3c2a8d4f-1d6f-4e94-8a1b-7b6c2e2daf21";
    let mut ws = cockpit.chat(other).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "stubborn").await;
    cockpit.wait_for_file("started").await;
    let start = Instant::now();
    send(&mut ws, json!({"type":"abort"})).await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, true));
    assert!((4..8).contains(&start.elapsed().as_secs()));
}

#[tokio::test]
async fn failures_and_huge_lines() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "crash").await;
    let frames = whole_run(&mut ws).await;
    assert_eq!(done(&frames), (true, false));
    assert!(frames.iter().any(
        |f| matches!(&f.event, ChatEvent::Error { message } if message.contains("something broke"))
    ));

    prompt(&mut ws, "app", "huge").await;
    let frames = whole_run(&mut ws).await;
    assert_eq!(done(&frames), (false, false));
    assert!(frames.iter().any(|f| matches!(
        &f.event,
        ChatEvent::ToolResult { content, truncated: true, .. } if content.len() == 20 << 10
    )));
}

/// Every run is announced once, after it is over, whatever became of it.
#[tokio::test]
async fn finished_runs_are_announced_once() {
    let cockpit = Cockpit::start();
    let mut events = cockpit.ws("/ws/events").await;
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;

    let mut expected = Vec::new();
    for (text, is_error, aborted) in [
        ("hi", false, false),
        ("crash", true, false),
        ("hold", false, true),
        ("hi", false, false),
    ] {
        prompt(&mut ws, "app", text).await;
        if aborted {
            cockpit.wait_for_file("started").await;
            send(&mut ws, json!({"type":"abort"})).await;
            send(&mut ws, json!({"type":"abort"})).await;
        }
        let frames = whole_run(&mut ws).await;
        assert_eq!(done(&frames), (is_error, aborted), "{text}");
        expected.push(DashboardEvent::RunFinished {
            quiet: false,
            folder: "app".into(),
            session_id: ID.into(),
            run_id: frames[0].run_id,
            is_error,
            aborted,
        });
        // The second abort may arrive after the run, which is answered with `idle`.
        if aborted {
            ws = cockpit.chat(ID).await;
            idle_hello(&mut ws).await;
        }
    }
    // A refused prompt is not a run.
    prompt(&mut ws, "my_app", "wrong place").await;
    assert_eq!(frame(&mut ws).await.run_id, 0);

    let mut late = cockpit.ws("/ws/events").await;
    let mut seen = Vec::new();
    // Long enough for a repeated or replayed event to show up.
    while let Ok(message) = timeout(Duration::from_secs(1), events.next()).await {
        let message = message.unwrap().unwrap();
        let Ok(text) = message.to_text() else {
            continue;
        };
        if let Ok(event @ DashboardEvent::RunFinished { .. }) = serde_json::from_str(text) {
            seen.push(event);
        }
    }
    assert_eq!(seen, expected);
    while let Ok(message) = timeout(Duration::from_millis(300), late.next()).await {
        let message = message.unwrap().unwrap();
        assert!(!message.to_text().unwrap_or("").contains("run_finished"));
    }
}

/// A client that stops reading is cut off without holding up the run, and one that joins
/// late gets a shortened replay.
#[tokio::test]
async fn slow_clients_do_not_block_a_run() {
    let cockpit = Cockpit::start();
    let mut stuck = cockpit.chat(ID).await;
    idle_hello(&mut stuck).await;
    prompt(&mut stuck, "app", "flood").await;
    cockpit.wait_for_file("flooded").await;
    let mut late = cockpit.chat(ID).await;
    fs::write(cockpit.path("go"), "").unwrap();
    let frames = whole_run(&mut late).await;
    assert_eq!(done(&frames), (false, false));
    assert_ordered(&frames);
    assert!(matches!(frames[1].event, ChatEvent::UserMessage { .. }));
    // Only the latest activity and model matter, so they are not cut.
    assert!(matches!(frames[2].event, ChatEvent::Activity { .. }));
    assert!(matches!(frames[3].event, ChatEvent::Model { .. }));
    assert!(matches!(&frames[4].event, ChatEvent::Notice { text } if text.contains("left out")));
    assert_eq!(frames[5].seq, frames[4].seq + 1);
    assert!(
        frames.len() > 1000 && frames.len() < 3000,
        "{}",
        frames.len()
    );

    let closed = loop {
        match timeout(PATIENCE, stuck.next()).await.unwrap() {
            Some(Ok(Message::Close(Some(close)))) => break u16::from(close.code),
            Some(Ok(_)) => {}
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(closed, 1013);
}

#[tokio::test]
async fn untrusted_folders_run_nothing() {
    let home = prepare();
    fs::write(
        home.path().join("state/chats.json"),
        json!({(ID):{"folder":"cloned","agent":"claude"}}).to_string(),
    )
    .unwrap();
    fs::create_dir_all(home.path().join("Developer/cloned/.claude")).unwrap();
    let cockpit = Cockpit::start_in(home);
    assert_eq!(cockpit.open("Developer/cloned").await.name, "cloned");
    let trusted = async || {
        let folders: Vec<FolderInfo> = cockpit.json("/api/folders").await;
        let mut names: Vec<_> = folders
            .into_iter()
            .filter(|f| f.trusted)
            .map(|f| f.name)
            .collect();
        names.sort();
        names
    };
    let confirm = async |name: &str| {
        cockpit
            .http
            .post(cockpit.url(&format!("/api/folders/{name}/trust")))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
    };
    assert_eq!(trusted().await, ["app", "my_app"]);
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "cloned", "hi").await;
    let refusal = frame(&mut ws).await;
    assert_eq!(refusal.run_id, 0);
    assert!(
        matches!(refusal.event, ChatEvent::Error { message } if message.contains("not trusted"))
    );
    assert!(!cockpit.path("args").exists());

    for name in ["missing", "escape", ".hidden", "..%2Foutside"] {
        assert_eq!(
            confirm(name).await.status(),
            StatusCode::NOT_FOUND,
            "{name}"
        );
    }
    assert!(!cockpit.path("state/trusted.json").exists());
    let before = fs::read(cockpit.path("cc/.claude.json")).unwrap();
    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    let res = confirm("cloned").await;
    assert_eq!(res.status(), StatusCode::OK);
    let info: FolderInfo = res.json().await.unwrap();
    assert!(info.trusted && info.name == "cloned");
    let event = next(&mut events).await;
    assert_eq!(
        serde_json::from_str::<DashboardEvent>(event.to_text().unwrap()).unwrap(),
        DashboardEvent::FoldersChanged
    );
    assert_eq!(trusted().await, ["app", "cloned", "my_app"]);
    assert_eq!(fs::read(cockpit.path("cc/.claude.json")).unwrap(), before);
    let saved = cockpit.path("state/trusted.json");
    let mode = fs::metadata(&saved).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let saved: Value = serde_json::from_slice(&fs::read(saved).unwrap()).unwrap();
    assert_eq!(
        saved,
        json!({"folders": [cockpit.path("Developer/cloned")]})
    );
    prompt(&mut ws, "cloned", "hi").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));

    // What the CLI records meanwhile counts at once, and so does what it takes back.
    trust_in_cli(cockpit.home.path(), &["app"]);
    assert_eq!(trusted().await, ["app", "cloned"]);
}

impl Cockpit {
    async fn post_folder(&self, body: Value) -> reqwest::Response {
        let request = self.http.post(self.url("/api/folders")).bearer_auth(TOKEN);
        request.json(&body).send().await.unwrap()
    }

    async fn open(&self, path: &str) -> FolderInfo {
        let res = self.post_folder(json!({"path": self.path(path)})).await;
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        res.json().await.unwrap()
    }

    async fn close(&self, name: &str) -> StatusCode {
        let request = self.http.delete(self.url(&format!("/api/folders/{name}")));
        request.bearer_auth(TOKEN).send().await.unwrap().status()
    }

    async fn browse(&self, path: &str) -> Listing {
        let path = self.path(path);
        self.json(&format!("/api/browse?path={}", path.display()))
            .await
    }

    async fn folder_names(&self) -> Vec<String> {
        let folders: Vec<FolderInfo> = self.json("/api/folders").await;
        folders.into_iter().map(|f| f.name).collect()
    }
}

#[tokio::test]
async fn pinned_folders_come_first() {
    let cockpit = Cockpit::start();
    let pin = async |name: &str, pinned: bool| {
        let request = cockpit
            .http
            .put(cockpit.url(&format!("/api/folders/{name}/pin")));
        let request = request.bearer_auth(TOKEN).json(&json!({"pinned": pinned}));
        request.send().await.unwrap().status()
    };
    cockpit.write_transcript("app", ID, &[cockpit.user("app", "x")]);
    assert_eq!(cockpit.folder_names().await, ["app", "my_app"]);
    assert_eq!(pin("my_app", true).await, StatusCode::OK);
    assert_eq!(cockpit.folder_names().await, ["my_app", "app"]);
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(pin("app", true).await, StatusCode::OK);
    assert_eq!(cockpit.folder_names().await, ["my_app", "app"]);
    let folders: Vec<FolderInfo> = cockpit.json("/api/folders").await;
    assert!(folders.iter().all(|folder| folder.pinned));
    assert_eq!(pin("my_app", false).await, StatusCode::OK);
    assert_eq!(cockpit.folder_names().await, ["app", "my_app"]);
    assert_eq!(pin("none", true).await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn deleted_chats_go_to_the_trash() {
    let cockpit = Cockpit::start();
    let delete = async |id: &str| {
        let request = cockpit
            .http
            .delete(cockpit.url(&format!("/api/sessions/{id}")));
        request.bearer_auth(TOKEN).send().await.unwrap().status()
    };
    cockpit.write_transcript("app", ID, &[cockpit.user("app", "x")]);
    let session: Vec<SessionSummary> = cockpit.json("/api/folders/app/sessions").await;
    assert_eq!(session.len(), 1);
    assert_eq!(delete("none").await, StatusCode::BAD_REQUEST);

    let me = std::process::id();
    let held = cockpit.path(&format!("cc/sessions/{me}.json"));
    fs::create_dir_all(cockpit.path("cc/sessions")).unwrap();
    let live = json!({"pid": me, "sessionId": ID, "cwd": cockpit.path("Developer/app"),
                      "status": "idle", "startedAt": 4_000_000_000_000_u64});
    fs::write(&held, session_file(live)).unwrap();
    assert_eq!(delete(ID).await, StatusCode::UNPROCESSABLE_ENTITY);
    fs::remove_file(held).unwrap();

    // One of a folder that is not open is as good as none.
    assert_eq!(cockpit.close("app").await, StatusCode::OK);
    assert_eq!(delete(ID).await, StatusCode::NOT_FOUND);
    cockpit.open("Developer/app").await;

    assert_eq!(delete(ID).await, StatusCode::NO_CONTENT);
    assert!(cockpit.path(&format!(".Trash/{ID}.jsonl")).exists());
    let session: Vec<SessionSummary> = cockpit.json("/api/folders/app/sessions").await;
    assert!(session.is_empty());
    assert_eq!(delete(ID).await, StatusCode::NOT_FOUND);

    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    assert_eq!(delete(ID).await, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn chats_can_be_renamed() {
    let cockpit = Cockpit::start();
    let rename = async |id: &str, title: &str| {
        let url = cockpit.url(&format!("/api/sessions/{id}/title"));
        let request = cockpit.http.put(url).bearer_auth(TOKEN);
        let request = request.json(&json!({"title": title}));
        request.send().await.unwrap().status()
    };
    let chats = async || -> Vec<SessionSummary> { cockpit.json("/api/folders/app/sessions").await };
    assert_eq!(rename(ID, "a").await, StatusCode::NOT_FOUND);
    cockpit.write_transcript("app", ID, &[cockpit.user("app", "x")]);
    let before = chats().await;
    assert_eq!(before[0].title, "x");
    assert_eq!(rename(ID, " \n").await, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(rename("none", "a").await, StatusCode::BAD_REQUEST);

    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        rename(ID, "  My \"own\"\n name ").await,
        StatusCode::NO_CONTENT
    );
    let after = chats().await;
    assert_eq!(after[0].title, "My \"own\" name");
    assert_eq!(after[0].updated_at_ms, before[0].updated_at_ms);
    assert_eq!(after[0].message_count, 1);
    assert_eq!(
        rename(ID, &"\u{e9}".repeat(300)).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(chats().await[0].title, "\u{e9}".repeat(100));
}

fn names(places: &[Place]) -> Vec<&str> {
    places.iter().map(|place| place.name.as_str()).collect()
}

#[tokio::test]
async fn folders_are_chosen_by_the_user() {
    let home = prepare();
    fs::remove_file(home.path().join("state/folders.json")).unwrap();
    for dir in ["Library/x", "work/app", ".secret"] {
        fs::create_dir_all(home.path().join(dir)).unwrap();
    }
    let cockpit = Cockpit::start_in(home);
    assert!(cockpit.folder_names().await.is_empty());
    assert_eq!(
        cockpit.get("/api/folders/app/sessions").await.status(),
        StatusCode::NOT_FOUND
    );
    let refused = cockpit.try_ws("/ws/terminal?folder=app", Some(TOKEN), None);
    assert_eq!(rejected(refused.await), 404);
    cockpit.write_transcript("app", ID, &[cockpit.user("app", "x")]);

    let start: Listing = cockpit.json("/api/browse").await;
    assert_eq!(names(&start.crumbs), ["Home", "Developer"]);
    assert_eq!(names(&start.folders), ["app", "escape", "my_app"]);
    // The CLI knows both, but only one has a chat.
    assert_eq!(names(&start.recent), ["app"]);
    let home = cockpit.browse("").await;
    assert_eq!(names(&home.crumbs), ["Home"]);
    assert!(home.recent.is_empty());
    assert_eq!(
        names(&home.folders),
        ["cc", "Developer", "outside", "state", "ui", "work"]
    );
    for bad in ["Library", ".secret", "..", "Developer/build.log", "none"] {
        let path = cockpit.path(bad);
        let listing = format!("/api/browse?path={}", path.display());
        let res = cockpit.get(&listing);
        assert_eq!(res.await.status(), StatusCode::BAD_REQUEST, "{bad}");
        let res = cockpit.post_folder(json!({ "path": path })).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    for bad in [json!({"path": cockpit.path("")}), json!({"name": "none"})] {
        let res = cockpit.post_folder(bad).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    // A chat in a folder that is not open gives nothing away.
    let history = format!("/api/sessions/{ID}/history");
    assert_eq!(cockpit.get(&history).await.status(), StatusCode::NOT_FOUND);
    let chat = format!("/ws/chat/{ID}");
    let refused = cockpit.try_ws(&chat, Some(TOKEN), None);
    assert_eq!(rejected(refused.await), 404);

    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    let info = cockpit.post_folder(json!({"name": "app"})).await;
    let info: FolderInfo = info.json().await.unwrap();
    assert_eq!((info.name.as_str(), info.session_count), ("app", 1));
    assert!(
        next(&mut events)
            .await
            .to_text()
            .unwrap()
            .contains("folders_changed")
    );
    assert_eq!(cockpit.history(ID).await.items.len(), 1);
    let saved = fs::metadata(cockpit.path("state/folders.json")).unwrap();
    assert_eq!(saved.permissions().mode() & 0o777, 0o600);

    let other = cockpit.open("work/app").await;
    assert_eq!(other.name, "app (work)");
    assert!(!other.trusted && other.path.ends_with("/work/app"));
    assert_eq!(cockpit.folder_names().await, ["app", "app (work)"]);
    let start: Listing = cockpit.json("/api/browse").await;
    assert!(start.recent.is_empty() && start.folders[0].is_open);

    // Closing stops nothing. The run is there again when the folder is.
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    assert_eq!(cockpit.close("app").await, StatusCode::OK);
    assert_eq!(cockpit.close("app").await, StatusCode::NOT_FOUND);
    assert_eq!(cockpit.folder_names().await, ["app (work)"]);
    assert_eq!(cockpit.get(&history).await.status(), StatusCode::NOT_FOUND);
    assert!(cockpit.open("Developer/app").await.running);
    assert_eq!(cockpit.close("app").await, StatusCode::OK);
    fs::write(cockpit.path("go"), "").unwrap();
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    prompt(&mut ws, "app", "hi").await;
    assert!(
        matches!(frame(&mut ws).await.event, ChatEvent::Error { message } if message.contains("not open"))
    );
    assert!(cockpit.path("Developer/app").is_dir());
}

#[tokio::test]
async fn finished_runs_are_flagged_until_seen() {
    let cockpit = Cockpit::start();
    let flags = async |cockpit: &Cockpit| {
        let folders: Vec<FolderInfo> = cockpit.json("/api/folders").await;
        let sessions: Vec<SessionSummary> = cockpit.json("/api/folders/app/sessions").await;
        let folder = folders.iter().find(|f| f.name == "app").unwrap().flag;
        (folder, sessions[0].flag)
    };
    let viewing = |id: Option<&str>| json!({"type": "viewing", "session_id": id});
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    let finished = (Some(RunFlag::Finished), Some(RunFlag::Finished));
    let failed = (Some(RunFlag::Failed), Some(RunFlag::Failed));
    for (text, expected) in [("hi", finished), ("crash", failed), ("hi", finished)] {
        prompt(&mut ws, "app", text).await;
        whole_run(&mut ws).await;
        assert_eq!(flags(&cockpit).await, expected, "{text}");
    }

    // One device shows the chat, and the others hear that the flag is gone.
    let mut other = cockpit.ws("/ws/events").await;
    next(&mut other).await;
    let mut events = cockpit.ws("/ws/events").await;
    send(&mut events, viewing(Some(ID))).await;
    assert!(
        next(&mut other)
            .await
            .to_text()
            .unwrap()
            .contains("folders_changed")
    );
    assert_eq!(flags(&cockpit).await, (None, None));

    // The next run raises one anew, though the chat is still on screen there.
    prompt(&mut ws, "app", "hi").await;
    whole_run(&mut ws).await;
    assert_eq!(flags(&cockpit).await, finished);
    send(&mut events, viewing(None)).await;
    send(&mut events, viewing(Some(ID))).await;
    for _ in 0..100 {
        if flags(&cockpit).await == (None, None) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(flags(&cockpit).await, (None, None));

    // None after a run that the user stopped.
    send(&mut events, json!({"type": "unknown"})).await;
    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    send(&mut ws, json!({"type": "abort"})).await;
    whole_run(&mut ws).await;
    assert_eq!(flags(&cockpit).await, (None, None));

    // A restart changes nothing.
    drop(events);
    prompt(&mut ws, "app", "crash").await;
    whole_run(&mut ws).await;
    assert_eq!(flags(&cockpit).await, failed);
    let path = cockpit.path("state/flags.json");
    eventually(|| fs::read_to_string(&path).is_ok_and(|text| text.contains("failed"))).await;
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let mut cockpit = cockpit.restart();
    assert_eq!(flags(&cockpit).await, failed);

    // A run that the daemon takes down with it was not stopped by the user.
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hi").await;
    whole_run(&mut ws).await;
    assert_eq!(flags(&cockpit).await, finished);
    fs::remove_file(cockpit.path("started")).unwrap();
    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    let pid = cockpit.process.id().to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    assert!(cockpit.process.wait().unwrap().success());
    let cockpit = cockpit.restart();
    assert_eq!(flags(&cockpit).await, failed);
}

async fn put_prompts(cockpit: &Cockpit, body: Value) -> (StatusCode, Value) {
    let res = cockpit
        .http
        .put(cockpit.url("/api/prompts"))
        .bearer_auth(TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap();
    (res.status(), res.json().await.unwrap())
}

/// Waits for the event and returns the prompts as they are then.
async fn changed_prompts(cockpit: &Cockpit, events: &mut Ws) -> Prompts {
    loop {
        let event = next(events).await;
        let event: DashboardEvent = serde_json::from_str(event.to_text().unwrap()).unwrap();
        if event == DashboardEvent::PromptsChanged {
            return cockpit.json("/api/prompts").await;
        }
    }
}

#[tokio::test]
async fn saved_prompts_are_shared_and_never_overwritten_unseen() {
    let mut cockpit = Cockpit::start();
    let empty: Prompts = cockpit.json("/api/prompts").await;
    assert_eq!(empty, Prompts::default());
    let mut events = cockpit.ws("/ws/events").await;

    let first = json!({"revision": 0, "saved": [
        {"label": " Review ", "text": "PRIVATE one\ntwo"}, {"text": "PRIVATE three"}]});
    let (status, body) = put_prompts(&cockpit, first.clone()).await;
    assert_eq!(status, StatusCode::OK);
    let saved: Prompts = serde_json::from_value(body).unwrap();
    assert_eq!(saved.saved[0].label, "Review");
    assert_eq!(saved.saved[0].text, "PRIVATE one\ntwo");
    assert!(saved.revision > 0 && saved.saved[0].id != saved.saved[1].id);
    assert_eq!(changed_prompts(&cockpit, &mut events).await, saved);

    // The other device still has the empty list.
    let (status, body) = put_prompts(&cockpit, first).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"].as_str().unwrap().contains("another device"));
    assert_eq!(cockpit.json::<Prompts>("/api/prompts").await, saved);

    // Of many at once with the same revision, one wins.
    let racing = (0..8).map(|i| {
        let body = json!({"revision": saved.revision, "saved": [{"text": format!("PRIVATE {i}")}]});
        put_prompts(&cockpit, body)
    });
    let results = futures_util::future::join_all(racing).await;
    let won = results.iter().filter(|(s, _)| *s == StatusCode::OK).count();
    let lost = results.iter().filter(|(s, _)| *s == StatusCode::CONFLICT);
    assert_eq!((won, lost.count()), (1, 7));

    let now: Prompts = cockpit.json("/api/prompts").await;
    for bad in [
        json!({"revision": now.revision, "saved": vec![json!({"text": "PRIVATE"}); 6]}),
        json!({"revision": now.revision, "saved": [{"text": "x".repeat((1 << 20) + 1)}]}),
        json!({"revision": now.revision, "saved": [{"text": " "}]}),
        json!({"revision": now.revision, "saved": [{"id": 1, "text": "PRIVATE"}]}),
    ] {
        assert_eq!(put_prompts(&cockpit, bad).await.0, StatusCode::BAD_REQUEST);
    }
    let (status, body) = put_prompts(&cockpit, json!({"saved": "PRIVATE"})).await;
    assert!(status.is_client_error() && !body.to_string().contains("PRIVATE"));
    // The largest list that is allowed, at its largest on the wire.
    let most = json!({"revision": now.revision, "saved":
        vec![json!({"label": "x".repeat(60), "text": "\u{1}".repeat(1 << 20)}); 5]});
    let (status, body) = put_prompts(&cockpit, most).await;
    assert_eq!(status, StatusCode::OK);

    let file = cockpit.path("state/prompts.json");
    let mode = fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert!(!cockpit.path("state/prompts.json.tmp").exists());
    assert!(!cockpit.log.lock().unwrap().contains("PRIVATE"));

    cockpit.process.kill().unwrap();
    cockpit.process.wait().unwrap();
    let home = std::mem::replace(&mut cockpit.home, tempfile::tempdir().unwrap());
    let cockpit = Cockpit::start_in(home);
    let after: Value = cockpit.json("/api/prompts").await;
    assert_eq!(after, body);
}

#[tokio::test]
async fn accepted_prompts_are_remembered() {
    let cockpit = Cockpit::start();
    let mut events = cockpit.ws("/ws/events").await;
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    let texts = |prompts: &Prompts| -> Vec<String> {
        prompts.recent.iter().map(|p| p.text.clone()).collect()
    };
    for (folder, text) in [("missing", "PRIVATE refused"), ("app", "  ")] {
        prompt(&mut ws, folder, text).await;
        assert!(matches!(
            frame(&mut ws).await.event,
            ChatEvent::Error { .. }
        ));
    }
    prompt(&mut ws, "app", "PRIVATE one").await;
    whole_run(&mut ws).await;
    assert_eq!(
        texts(&changed_prompts(&cockpit, &mut events).await),
        ["PRIVATE one"]
    );
    // Neither of these changes the list.
    for text in ["PRIVATE one", "/compact PRIVATE"] {
        prompt(&mut ws, "app", text).await;
        whole_run(&mut ws).await;
    }

    let other = "5b1f7c3e-0c5e-4d83-9f0a-6a5b1d1c9e10";
    let mut ws2 = cockpit.chat(other).await;
    idle_hello(&mut ws2).await;
    let long = "y".repeat(5000);
    prompt(&mut ws2, "my_app", &long).await;
    whole_run(&mut ws2).await;
    let prompts = changed_prompts(&cockpit, &mut events).await;
    assert_eq!(texts(&prompts), ["y".repeat(4096), "PRIVATE one".into()]);
    assert!(prompts.recent[0].truncated && !prompts.recent[1].truncated);
    prompt(&mut ws, "app", "PRIVATE one").await;
    whole_run(&mut ws).await;
    let prompts = changed_prompts(&cockpit, &mut events).await;
    assert_eq!(texts(&prompts)[0], "PRIVATE one");
    // Sending a prompt does not get in the way of someone editing the saved ones.
    assert_eq!((prompts.recent.len(), prompts.revision), (2, 0));
    assert!(!cockpit.log.lock().unwrap().contains("PRIVATE"));
}

/// A connection that never finishes its request.
async fn half_open(cockpit: &Cockpit) -> TcpStream {
    let mut stream = TcpStream::connect(&cockpit.address).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nX: ")
        .await
        .unwrap();
    stream
}

#[tokio::test]
async fn half_open_connections_do_not_lock_anyone_out() {
    let cockpit = Cockpit::start();
    let mut early = cockpit.ws("/ws/events").await;
    next(&mut early).await;
    let mut held = Vec::new();
    for _ in 0..100 {
        held.push(half_open(&cockpit).await);
    }
    let is_closed = |stream: &TcpStream| {
        !matches!(stream.try_read(&mut [0; 512]),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
    };
    let closed = || held.iter().filter(|s| is_closed(s)).count();
    eventually(|| closed() >= 36).await;
    assert!(closed() <= 40, "{}", closed());
    let fresh = reqwest::Client::new();
    let health = fresh.get(cockpit.url("/api/health")).send();
    let health = timeout(Duration::from_secs(2), health).await.unwrap();
    assert_eq!(health.unwrap().status(), StatusCode::OK);
    let _: Vec<FolderInfo> = cockpit.json("/api/folders").await;
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;

    tokio::time::sleep(Duration::from_secs(12)).await;
    eventually(|| closed() == held.len()).await;
    // Having shown the token, these were neither pushed out nor timed out.
    prompt(&mut ws, "app", "hi").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    loop {
        let event = next(&mut early).await;
        if event.to_text().unwrap().contains("session_changed") {
            break;
        }
    }
}

#[tokio::test]
async fn shutdown_aborts_runs() {
    let mut cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    let _terminal = cockpit.ws("/ws/terminal").await;
    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    let _half_open = half_open(&cockpit).await;
    let pid = cockpit.process.id().to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    assert_eq!(done(&whole_run(&mut ws).await), (false, true));
    loop {
        if let Message::Close(close) = next(&mut events).await {
            assert_eq!(u16::from(close.unwrap().code), 1001);
            break;
        }
    }
    let start = Instant::now();
    let status = loop {
        if let Some(status) = cockpit.process.try_wait().unwrap() {
            break status;
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(status.success());
}

#[tokio::test]
async fn directories_created_later_are_watched() {
    let home = prepare();
    fs::remove_dir_all(home.path().join("cc")).unwrap();
    let cockpit = Cockpit::start_in(home);
    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    let mut wait_for = async |wanted: DashboardEvent| loop {
        let event = next(&mut events).await;
        if serde_json::from_str::<DashboardEvent>(event.to_text().unwrap()).unwrap() == wanted {
            break;
        }
    };
    let changed = || DashboardEvent::SessionChanged {
        folder: "app".into(),
        session_id: ID.into(),
    };
    let path = cockpit.write_transcript("app", ID, &[cockpit.user("app", "x")]);
    wait_for(DashboardEvent::FoldersChanged).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let more = format!(
        "{}{}\n",
        fs::read_to_string(&path).unwrap(),
        cockpit.user("app", "y")
    );
    fs::write(&path, more).unwrap();
    wait_for(changed()).await;
    fs::rename(cockpit.path("Developer/my_app"), cockpit.path("moved")).unwrap();
    wait_for(DashboardEvent::FoldersChanged).await;
    let folders: Vec<FolderInfo> = cockpit.json("/api/folders").await;
    let missing: Vec<_> = folders.iter().filter(|f| f.missing).collect();
    assert!(missing.len() == 1 && missing[0].name == "my_app");

    // A folder that is opened now is watched as well, and the rest still is.
    fs::create_dir_all(cockpit.path("work/late")).unwrap();
    cockpit.open("work/late").await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    while let Ok(Some(_)) = timeout(Duration::from_millis(500), events.next()).await {}
    let mut wait_for = async |wanted: DashboardEvent| loop {
        let event = next(&mut events).await;
        if serde_json::from_str::<DashboardEvent>(event.to_text().unwrap()).unwrap() == wanted {
            break;
        }
    };
    fs::remove_dir(cockpit.path("work/late")).unwrap();
    wait_for(DashboardEvent::FoldersChanged).await;
    let folders: Vec<FolderInfo> = cockpit.json("/api/folders").await;
    assert_eq!(folders.iter().filter(|f| f.missing).count(), 2);
    fs::write(&path, cockpit.user("app", "z").to_string() + "\n").unwrap();
    wait_for(changed()).await;
}

/// Reads terminal output until `wanted` shows up.
async fn expect_output(ws: &mut Ws, wanted: &str) -> String {
    let mut seen = Vec::new();
    loop {
        if let Message::Binary(bytes) = next(ws).await {
            seen.extend_from_slice(&bytes);
        }
        let text = String::from_utf8_lossy(&seen);
        if text.contains(wanted) {
            return text.into_owned();
        }
    }
}

async fn type_in(ws: &mut Ws, text: &str) {
    ws.send(Message::binary(text.as_bytes().to_vec()))
        .await
        .unwrap();
}

fn alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

fn read_trimmed(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

#[tokio::test]
async fn terminal() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.ws("/ws/terminal?folder=app&cols=91&rows=17").await;
    expect_output(&mut ws, "ready> ").await;
    type_in(
        &mut ws,
        "pwd; stty size; echo $TERM \"[$AGENT_AUTH_TOKEN$CLAUDECODE]\" done\r",
    )
    .await;
    let out = expect_output(&mut ws, "] done\r\n").await;
    assert!(
        out.contains(cockpit.path("Developer/app").to_str().unwrap()),
        "{out}"
    );
    assert!(
        out.contains("17 91") && out.contains("xterm-256color [] done"),
        "{out}"
    );
    // Raised for the daemon, but not to a size that would slow programs down.
    type_in(
        &mut ws,
        "echo limit=$(ulimit -Sn)/$(ulimit -Hn)=; echo limits$((1+1))\r",
    )
    .await;
    let out = expect_output(&mut ws, "limits2").await;
    #[cfg(target_os = "macos")]
    {
        assert!(out.contains("limit=4096/"), "{out}");
        assert!(!out.contains("limit=4096/4096="), "{out}");
    }
    #[cfg(target_os = "linux")]
    {
        let limits = out.rsplit_once("limit=").unwrap().1;
        let soft = limits.split_once('/').unwrap().0.parse::<u64>().unwrap();
        assert!(soft >= 4096, "{out}");
    }
    send(&mut ws, json!({"type":"resize","cols":120,"rows":32})).await;
    type_in(&mut ws, "stty size\r").await;
    expect_output(&mut ws, "32 120").await;

    type_in(
        &mut ws,
        "seq 1 200000 | tail -c 2000000; echo fin$((1+1))\r",
    )
    .await;
    expect_output(&mut ws, "fin2").await;
    type_in(&mut ws, "exit 7\r").await;
    assert_eq!(event(&mut ws).await, TerminalEvent::Exit { code: Some(7) });
}

#[tokio::test]
async fn without_a_keep_time_disconnecting_kills_the_shell() {
    let cockpit = Cockpit::keeping_terminals("0");
    // A shell and a foreground job that both ignore the hang-up, and a half-typed command.
    for (script, slowest) in [
        ("sleep 1000", 2),
        ("trap '' HUP; sh -c 'trap \"\" HUP; sleep 1000'", 5),
    ] {
        let pid_file = cockpit.path("shell.pid");
        let _ = fs::remove_file(&pid_file);
        let mut ws = cockpit.ws("/ws/terminal").await;
        expect_output(&mut ws, "ready> ").await;
        type_in(&mut ws, &format!("echo $$ > ~/shell.pid; {script}\r")).await;
        eventually(|| !read_trimmed(&pid_file).is_empty()).await;
        let pid = read_trimmed(&pid_file);
        assert!(alive(&pid));
        let start = Instant::now();
        drop(ws);
        eventually(|| !alive(&pid)).await;
        assert!(
            start.elapsed().as_secs() <= slowest,
            "{:?}",
            start.elapsed()
        );
    }

    #[cfg(target_os = "macos")]
    let threads = || {
        let pid = cockpit.process.id().to_string();
        let out = Command::new("ps")
            .args(["-M", "-p", &pid])
            .output()
            .unwrap()
            .stdout;
        out.iter().filter(|&&b| b == b'\n').count()
    };
    #[cfg(target_os = "linux")]
    let threads = || {
        fs::read_dir(format!("/proc/{}/task", cockpit.process.id()))
            .unwrap()
            .count()
    };
    let before = threads();
    let mut open = Vec::new();
    for _ in 0..8 {
        let mut ws = cockpit.ws("/ws/terminal").await;
        expect_output(&mut ws, "ready> ").await;
        // Floods the output and leaves input that nobody reads.
        type_in(&mut ws, "yes\r").await;
        type_in(&mut ws, &"z".repeat(100_000)).await;
        open.push(ws);
    }
    #[cfg(target_os = "macos")]
    assert!(threads() >= before + 24);
    #[cfg(target_os = "linux")]
    assert!(threads() >= before + 8);
    drop(open);
    eventually(|| threads() < before + 8).await;

    let mut ws = cockpit.ws("/ws/terminal").await;
    expect_output(&mut ws, "ready> ").await;
    type_in(&mut ws, "touch ~/half-typed").await;
    expect_output(&mut ws, "half-typed").await;
    drop(ws);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!cockpit.path("half-typed").exists());
}

/// The next text frame, skipping output.
async fn event(ws: &mut Ws) -> TerminalEvent {
    loop {
        if let Message::Text(text) = next(ws).await {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

/// Reads the two frames that begin a terminal socket: the id and the replay.
async fn attached(ws: &mut Ws) -> (String, String) {
    let Message::Text(first) = next(ws).await else {
        panic!("output before the id")
    };
    let TerminalEvent::Attached { id } = serde_json::from_str(&first).unwrap() else {
        panic!("{first}")
    };
    let Message::Binary(replay) = next(ws).await else {
        panic!("no replay")
    };
    (id, String::from_utf8(replay.to_vec()).unwrap())
}

impl Cockpit {
    /// A new terminal at its prompt.
    async fn terminal(&self) -> (Ws, String) {
        let mut ws = self.ws("/ws/terminal?folder=app").await;
        let (id, replay) = attached(&mut ws).await;
        if !replay.contains("ready> ") {
            expect_output(&mut ws, "ready> ").await;
        }
        (ws, id)
    }

    async fn reattach(&self, id: &str) -> Ws {
        self.ws(&format!("/ws/terminal?id={id}&cols=80&rows=24"))
            .await
    }

    /// Types `script` after a command that records the shell's pid, and returns that.
    async fn run_in(&self, ws: &mut Ws, script: &str) -> String {
        let file = self.path("shell.pid");
        let _ = fs::remove_file(&file);
        type_in(ws, &format!("echo $$ > ~/shell.pid; {script}\r")).await;
        eventually(|| !read_trimmed(&file).is_empty()).await;
        read_trimmed(&file)
    }
}

/// Processes in the shell's session, by its terminal.
fn session_of(pid: &str) -> Vec<String> {
    let ps = |args: &[&str]| {
        let output = Command::new("ps").args(args).output().unwrap().stdout;
        String::from_utf8(output).unwrap()
    };
    let tty = ps(&["-o", "tty=", "-p", pid]);
    let pids = ps(&["-o", "pid=", "-t", tty.trim()]);
    pids.split_whitespace().map(str::to_owned).collect()
}

#[tokio::test]
async fn a_terminal_survives_its_socket() {
    let cockpit = Cockpit::start();
    let (mut ws, id) = cockpit.terminal().await;
    let pid = cockpit
        .run_in(
            &mut ws,
            "for i in {1..400}; do echo \"<$i>\"; sleep 0.005; done; echo fin$((1+1))",
        )
        .await;
    expect_output(&mut ws, "<20>").await;
    drop(ws);
    tokio::time::sleep(Duration::from_millis(400)).await;

    // Reattaching in the middle: the replay plus what follows has each line exactly once.
    let mut ws = cockpit.reattach(&id).await;
    let (same, replay) = attached(&mut ws).await;
    assert_eq!(same, id);
    assert!(replay.contains("<40>"), "nothing was kept while detached");
    let seen = replay + &expect_output(&mut ws, "fin2").await;
    let numbers: Vec<u32> = seen
        .split('<')
        .filter_map(|part| part.split_once('>')?.0.parse().ok())
        .collect();
    assert_eq!(numbers, (1..=400).collect::<Vec<_>>());
    assert!(alive(&pid));

    // The new client's size applies, and the shell is the same one.
    drop(ws);
    let mut ws = cockpit
        .ws(&format!("/ws/terminal?id={id}&cols=101&rows=33"))
        .await;
    attached(&mut ws).await;
    type_in(&mut ws, "stty size; echo \"[$$]\"\r").await;
    let out = expect_output(&mut ws, &format!("[{pid}]")).await;
    assert!(out.contains("33 101"), "{out}");
    assert!(!cockpit.log.lock().unwrap().contains(&id), "id in the log");
}

#[tokio::test]
async fn full_screen_programs_redraw_on_reattach() {
    let cockpit = Cockpit::start();
    let (mut ws, id) = cockpit.terminal().await;
    // Like less, notices only a size that differs from the last one it saw.
    let script = r#"last=$(stty size); trap 'now=$(stty size); [ "$now" = "$last" ] || { last=$now; echo "redraw $now."; }' WINCH; echo set; while :; do sleep 0.01; done"#;
    fs::write(cockpit.path("tui.sh"), script).unwrap();
    type_in(&mut ws, "sh ~/tui.sh\r").await;
    expect_output(&mut ws, "set\r\n").await;
    drop(ws);
    let mut ws = cockpit.reattach(&id).await;
    let (_, replay) = attached(&mut ws).await;
    if !replay.contains("redraw 24 80.") {
        expect_output(&mut ws, "redraw 24 80.").await;
    }
}

#[tokio::test]
async fn unknown_terminals_are_reported() {
    let cockpit = Cockpit::start();
    for id in [ID, "nonsense", ""] {
        let mut ws = cockpit.reattach(id).await;
        assert_eq!(event(&mut ws).await, TerminalEvent::Unknown, "{id}");
    }
}

#[tokio::test]
async fn the_latest_client_takes_over() {
    let cockpit = Cockpit::start();
    let (mut first, id) = cockpit.terminal().await;
    let mut second = cockpit.reattach(&id).await;
    attached(&mut second).await;
    assert_eq!(event(&mut first).await, TerminalEvent::Replaced);
    first.close(None).await.unwrap();
    type_in(&mut second, "echo still$((1+1))\r").await;
    expect_output(&mut second, "still2").await;
}

#[tokio::test]
async fn named_clients_ask_before_they_take_over() {
    let cockpit = Cockpit::start();
    let path = |id: &str, rest: &str| format!("/ws/terminal?id={id}&cols=80&rows=24{rest}");
    let mut first = cockpit.ws("/ws/terminal?folder=app&client=mac").await;
    let (id, _) = attached(&mut first).await;
    let mut second = cockpit.ws(&path(&id, "&client=ipad")).await;
    assert_eq!(event(&mut second).await, TerminalEvent::InUse);
    type_in(&mut first, "echo mine$((1+1))\r").await;
    expect_output(&mut first, "mine2").await;

    // One that lost its connection finds its own dead socket still there.
    let mut again = cockpit.ws(&path(&id, "&client=mac")).await;
    attached(&mut again).await;
    assert_eq!(event(&mut first).await, TerminalEvent::Replaced);

    let mut second = cockpit.ws(&path(&id, "&client=ipad&take=true")).await;
    attached(&mut second).await;
    assert_eq!(event(&mut again).await, TerminalEvent::Replaced);

    // Nobody has to ask for one that nobody has.
    drop(second);
    while cockpit.terminals().await[0].attached {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut again = cockpit.ws(&path(&id, "&client=mac")).await;
    attached(&mut again).await;
}

#[tokio::test]
async fn terminals_have_numbers_and_tell_what_runs() {
    let cockpit = Cockpit::start();
    let mut events = cockpit.ws("/ws/events").await;
    let (mut first, one) = cockpit.terminal().await;
    let (_second, _) = cockpit.terminal().await;
    let mut other = cockpit.ws("/ws/terminal").await;
    attached(&mut other).await;
    let numbers = async || -> Vec<u32> {
        let list = cockpit.terminals().await;
        list.iter().map(|t| t.number).collect()
    };
    assert_eq!(numbers().await, [1, 2, 1]);

    let program = async |events: &mut Ws, wanted: Option<&str>| loop {
        if cockpit.terminals().await[0].program.as_deref() == wanted {
            break;
        }
        // Without an event nobody would know that there is something new.
        while serde_json::from_str::<DashboardEvent>(next(events).await.to_text().unwrap()).unwrap()
            != DashboardEvent::TerminalsChanged
        {}
    };
    // Prints nothing, and has an argument that must stay private.
    type_in(&mut first, "sleep 1000\r").await;
    program(&mut events, Some("sleep")).await;
    type_in(&mut first, "\x03").await;
    program(&mut events, None).await;

    // The lowest free number is given out again.
    cockpit.end_terminal(&one).await;
    let _third = cockpit.terminal().await;
    assert_eq!(numbers().await, [2, 1, 1]);
}

#[tokio::test]
async fn closing_ends_everything_at_once() {
    let cockpit = Cockpit::start();
    for (script, slowest) in [
        ("sleep 1000", 2),
        ("trap '' HUP; sh -c 'trap \"\" HUP; sleep 1000'", 5),
    ] {
        let (mut ws, id) = cockpit.terminal().await;
        let pid = cockpit.run_in(&mut ws, script).await;
        eventually(|| session_of(&pid).len() > 1).await;
        let processes = session_of(&pid);
        let start = Instant::now();
        send(&mut ws, json!({"type":"close"})).await;
        assert_eq!(event(&mut ws).await, TerminalEvent::Exit { code: None });
        let mut again = cockpit.reattach(&id).await;
        assert_eq!(event(&mut again).await, TerminalEvent::Unknown);
        eventually(|| !processes.iter().any(|pid| alive(pid))).await;
        assert!(start.elapsed().as_secs() <= slowest);
    }
}

#[tokio::test]
async fn detached_terminals_expire() {
    let cockpit = Cockpit::keeping_terminals("0.03");
    let (mut ws, id) = cockpit.terminal().await;
    let pid = cockpit.run_in(&mut ws, "sleep 1000").await;
    // Attached, it lives on, and coming back restarts the clock.
    tokio::time::sleep(Duration::from_millis(2300)).await;
    for _ in 0..3 {
        drop(ws);
        tokio::time::sleep(Duration::from_millis(900)).await;
        ws = cockpit.reattach(&id).await;
        attached(&mut ws).await;
    }
    drop(ws);
    let start = Instant::now();
    eventually(|| !alive(&pid)).await;
    assert!((1500..4000).contains(&start.elapsed().as_millis()));
    let mut ws = cockpit.reattach(&id).await;
    assert_eq!(event(&mut ws).await, TerminalEvent::Unknown);
}

#[tokio::test]
async fn shell_exit_does_not_wait_for_a_background_job_to_close_the_pty() {
    let cockpit = Cockpit::start();
    let (mut ws, _) = cockpit.terminal().await;
    // Disown the job and leave its output attached to the terminal.
    type_in(&mut ws, "sleep 8 &! echo final$((2+3)); exit 9\r").await;
    expect_output(&mut ws, "final5").await;
    let exit = timeout(Duration::from_secs(3), event(&mut ws))
        .await
        .unwrap();
    assert_eq!(exit, TerminalEvent::Exit { code: Some(9) });
    assert!(cockpit.terminals().await.is_empty());
}

#[tokio::test]
async fn an_exit_while_detached_is_reported_once() {
    let cockpit = Cockpit::start();
    let (mut ws, id) = cockpit.terminal().await;
    let pid = cockpit
        .run_in(&mut ws, "sleep 0.5; echo last$((1+1)); exit 7")
        .await;
    drop(ws);
    eventually(|| !alive(&pid)).await;
    // A client that vanishes before confirming has not been told.
    for confirms in [false, true] {
        let mut ws = cockpit.reattach(&id).await;
        let (_, replay) = attached(&mut ws).await;
        assert!(replay.contains("last2"));
        assert_eq!(event(&mut ws).await, TerminalEvent::Exit { code: Some(7) });
        if confirms {
            ws.close(None).await.unwrap();
            while let Some(Ok(_)) = ws.next().await {}
        }
    }
    let mut ws = cockpit.reattach(&id).await;
    assert_eq!(event(&mut ws).await, TerminalEvent::Unknown);
}

/// Resident memory of the daemon in KiB.
fn memory(cockpit: &Cockpit) -> usize {
    let pid = cockpit.process.id().to_string();
    let output = Command::new("ps").args(["-o", "rss=", "-p", &pid]).output();
    String::from_utf8(output.unwrap().stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn a_flood_blocks_nothing_and_stays_bounded() {
    let cockpit = Cockpit::start();
    let flood = "yes 0123456789012345678901234567890123456789 | head -c 60000000; touch ~/flooded";
    let (mut ws, id) = cockpit.terminal().await;
    let before = memory(&cockpit);
    type_in(&mut ws, &format!("{flood}; echo fin$((1+1))\r")).await;
    drop(ws);
    cockpit.wait_for_file("flooded").await;
    let grown = memory(&cockpit).saturating_sub(before);
    assert!(grown < 20_000, "{grown} KiB");
    let mut ws = cockpit.reattach(&id).await;
    let (_, replay) = attached(&mut ws).await;
    assert!(replay.len() > 200 << 10 && replay.len() < 257 << 10);
    if !replay.contains("fin2") {
        expect_output(&mut ws, "fin2").await;
    }

    // The same with a client that is attached but reads nothing. It then skips ahead.
    fs::remove_file(cockpit.path("flooded")).unwrap();
    type_in(&mut ws, &format!("{flood}; echo fin$((1+2))\r")).await;
    cockpit.wait_for_file("flooded").await;
    let grown = memory(&cockpit).saturating_sub(before);
    assert!(grown < 20_000, "{grown} KiB");
    let mut skipped = false;
    let mut tail = String::new();
    while !tail.contains("fin3") {
        match next(&mut ws).await {
            Message::Text(text) => {
                let event: TerminalEvent = serde_json::from_str(&text).unwrap();
                assert_eq!(event, TerminalEvent::Attached { id: id.clone() });
                skipped = true;
                tail.clear();
            }
            Message::Binary(bytes) => tail += &String::from_utf8_lossy(&bytes),
            other => panic!("{other:?}"),
        }
    }
    assert!(skipped);
}

impl Cockpit {
    async fn terminals(&self) -> Vec<TerminalInfo> {
        self.json("/api/terminals").await
    }

    async fn end_terminal(&self, id: &str) -> reqwest::Response {
        self.http
            .delete(self.url(&format!("/api/terminals/{id}")))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
    }
}

/// Reads events until the list, fetched again after each change, is as wanted.
async fn terminals_become(cockpit: &Cockpit, events: &mut Ws, wanted: &[(&str, bool)]) {
    loop {
        let event = next(events).await;
        let event: DashboardEvent = serde_json::from_str(event.to_text().unwrap()).unwrap();
        if event == DashboardEvent::TerminalsChanged {
            let list = cockpit.terminals().await;
            let list: Vec<_> = list.iter().map(|t| (t.id.as_str(), t.attached)).collect();
            if list == wanted {
                return;
            }
        }
    }
}

#[tokio::test]
async fn terminals_are_listed_and_ended_from_anywhere() {
    let cockpit = Cockpit::start();
    let mut events = cockpit.ws("/ws/events").await;
    assert_eq!(cockpit.terminals().await, []);
    let (mut first, one) = cockpit.terminal().await;
    terminals_become(&cockpit, &mut events, &[(&one, true)]).await;
    let mut second = cockpit.ws("/ws/terminal").await;
    let (two, _) = attached(&mut second).await;
    terminals_become(&cockpit, &mut events, &[(&one, true), (&two, true)]).await;
    let list = cockpit.terminals().await;
    assert_eq!(list[0].folder.as_deref(), Some("app"));
    assert_eq!(list[1].folder, None);
    assert!(list[0].opened_at_ms > 0 && list[0].opened_at_ms <= list[1].opened_at_ms);

    let pid = cockpit.run_in(&mut first, "sleep 1000").await;
    drop(first);
    terminals_become(&cockpit, &mut events, &[(&one, false), (&two, true)]).await;
    let answer = cockpit.end_terminal(&one).await;
    assert_eq!(answer.status(), StatusCode::OK);
    let left: Vec<TerminalInfo> = answer.json().await.unwrap();
    assert_eq!(left, list[1..]);
    terminals_become(&cockpit, &mut events, &[(&two, true)]).await;
    eventually(|| !alive(&pid)).await;
    for unknown in [one.as_str(), ID, "x"] {
        let answer = cockpit.end_terminal(unknown).await;
        assert_eq!(answer.status(), StatusCode::NOT_FOUND, "{unknown}");
    }

    // The client that shows it is told. An exit is no longer listed, confirmed or not.
    cockpit.end_terminal(&two).await;
    assert_eq!(event(&mut second).await, TerminalEvent::Exit { code: None });
    terminals_become(&cockpit, &mut events, &[]).await;
    let (mut third, three) = cockpit.terminal().await;
    terminals_become(&cockpit, &mut events, &[(&three, true)]).await;
    type_in(&mut third, "exit\r").await;
    terminals_become(&cockpit, &mut events, &[]).await;
}

#[tokio::test]
async fn the_number_of_terminals_is_limited() {
    let cockpit = Cockpit::start();
    let mut open = Vec::new();
    for _ in 0..8 {
        open.push(cockpit.terminal().await);
    }
    let refused = async || {
        let mut ws = cockpit.ws("/ws/terminal").await;
        matches!(event(&mut ws).await, TerminalEvent::Error { message } if message.contains("8 terminals"))
    };
    assert!(refused().await);
    // Detached ones count, exited ones that nobody asked about give way.
    let (mut ws, _) = open.pop().unwrap();
    let pid = cockpit.run_in(&mut ws, "sleep 0.3; exit").await;
    drop(ws);
    assert!(refused().await);
    eventually(|| !alive(&pid)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (mut ws, _) = cockpit.terminal().await;
    assert!(refused().await);
    send(&mut ws, json!({"type":"close"})).await;
    event(&mut ws).await;
    cockpit.terminal().await;
}

#[tokio::test]
async fn shutdown_ends_all_terminals() {
    let mut cockpit = Cockpit::start();
    let mut processes = Vec::new();
    let (mut attached, _) = cockpit.terminal().await;
    let (mut detached, _) = cockpit.terminal().await;
    for ws in [&mut attached, &mut detached] {
        let pid = cockpit
            .run_in(ws, "trap '' HUP; sh -c 'trap \"\" HUP; sleep 1000'")
            .await;
        eventually(|| session_of(&pid).len() > 2).await;
        processes.extend(session_of(&pid));
    }
    drop(detached);
    let pid = cockpit.process.id().to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    let start = Instant::now();
    eventually(|| cockpit.process.try_wait().unwrap().is_some()).await;
    assert!(start.elapsed() < Duration::from_secs(6));
    let left: Vec<_> = processes.iter().filter(|pid| alive(pid)).collect();
    assert!(left.is_empty(), "{left:?} of {processes:?}");
}

impl Cockpit {
    /// A chat of one exchange in `folder`.
    fn write_chat(&self, folder: &str, id: &str) -> PathBuf {
        let answer = json!({"type":"assistant","message":{
            "model":"claude-test-1","content":[{"type":"text","text":"ok"}]}});
        self.write_transcript(folder, id, &[self.user(folder, "Fix the build"), answer])
    }

    async fn btw(&self, folder: &str, id: &str, question: &str) -> (StatusCode, String) {
        let res = self
            .http
            .post(self.url(&format!("/api/sessions/{id}/btw")))
            .bearer_auth(TOKEN)
            .json(&json!({"folder": folder, "question": question}))
            .send()
            .await
            .unwrap();
        let status = res.status();
        let body: Value = res.json().await.unwrap();
        let text = body[if status.is_success() { "text" } else { "error" }].as_str();
        (status, text.unwrap().to_owned())
    }

    /// The processes of a question that is never answered, once they run.
    async fn slow_question(&self, name: &str) -> Vec<String> {
        let file = format!("btw-{name}.pids");
        self.wait_for_file(&file).await;
        let pids = read_trimmed(&self.path(&file));
        pids.split(' ').map(str::to_owned).collect()
    }
}

fn session_ids() -> impl Iterator<Item = String> {
    (1..).map(|n| format!("2b1f7c3e-0c5e-4d83-9f0a-{n:012}"))
}

#[tokio::test]
async fn side_questions_leave_no_trace() {
    let cockpit = Cockpit::start();
    // Not the first process of the CLI ever, whose directory is news of its own.
    fs::create_dir_all(cockpit.path("cc/sessions")).unwrap();
    let transcript = cockpit.write_chat("app", ID);
    let before = fs::read(&transcript).unwrap();
    let sessions = "/api/folders/app/sessions";
    let listed: Vec<SessionSummary> = cockpit.json(sessions).await;
    let folders: Vec<FolderInfo> = cockpit.json("/api/folders").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;

    let answer = cockpit.btw("app", ID, "  What is the\nanswer  ").await;
    assert_eq!(answer, (StatusCode::OK, "It is **42**".into()));
    let args = read_trimmed(&cockpit.path("btw-answer.args"));
    assert!(args.starts_with(&format!(
        "-p --resume {ID} --fork-session --no-session-persistence --tools  --strict-mcp-config"
    )));
    assert!(args.ends_with("--model claude-test-1"));
    assert!(!args.contains("permission"));
    let asked = fs::read_to_string(cockpit.path("btw-answer.prompt")).unwrap();
    assert!(asked.contains("side question") && asked.ends_with("\nWhat is the\nanswer"));
    assert!(!asked.contains("at work in this"));
    // Follow-ups bring what was asked before along.
    let res = cockpit
        .http
        .post(cockpit.url(&format!("/api/sessions/{ID}/btw")))
        .bearer_auth(TOKEN)
        .json(&json!({"folder": "app", "question": "And followup",
            "earlier": [{"question": "First one", "answer": "Blue"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let asked = fs::read_to_string(cockpit.path("btw-followup.prompt")).unwrap();
    assert!(asked.contains("First one") && asked.contains("Blue"));
    assert!(asked.ends_with("The question:\nAnd followup"));
    let env = fs::read_to_string(cockpit.path("btw-answer.env")).unwrap();
    assert!(!env.contains("CLAUDECODE") && !env.contains(TOKEN));

    let http = cockpit.http.clone();
    let url = cockpit.url(&format!("/api/sessions/{ID}/btw"));
    let slow = tokio::spawn(async move {
        let body = json!({"folder":"app","question":"slow"});
        let _ = http.post(url).bearer_auth(TOKEN).json(&body).send().await;
    });
    cockpit.slow_question("slow").await;
    assert_eq!(cockpit.json::<Vec<SessionSummary>>(sessions).await, listed);
    assert_eq!(
        cockpit.json::<Vec<FolderInfo>>("/api/folders").await,
        folders
    );
    let event = timeout(Duration::from_secs(1), events.next()).await;
    assert!(event.is_err(), "{event:?}");
    slow.abort();

    assert_eq!(fs::read(&transcript).unwrap(), before);
    assert_eq!(cockpit.history(ID).await.items.len(), 2);
    let prompts: Prompts = cockpit.json("/api/prompts").await;
    assert!(prompts.recent.is_empty());
    assert!(!cockpit.log.lock().unwrap().contains("answer"));
}

#[tokio::test]
async fn side_questions_while_claude_works() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    let answer = cockpit.btw("app", ID, "What are you doing").await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    let asked = fs::read_to_string(cockpit.path("btw-doing.prompt")).unwrap();
    assert!(asked.contains("at work in this"));
    fs::write(cockpit.path("go"), "").unwrap();
    let frames = whole_run(&mut ws).await;
    assert_eq!(done(&frames), (false, false));
    assert_eq!(text_of(&frames), "Hello there");

    // Open in another window, where a prompt would be refused.
    let other = session_ids().next().unwrap();
    cockpit.write_chat("app", &other);
    let me = std::process::id();
    fs::create_dir_all(cockpit.path("cc/sessions")).unwrap();
    fs::write(
        cockpit.path(&format!("cc/sessions/{me}.json")),
        session_file(
            json!({"pid":me,"sessionId":other,"cwd":cockpit.path("Developer/app"),"status":"idle"}),
        ),
    )
    .unwrap();
    assert_eq!(cockpit.btw("app", &other, "Really").await.0, StatusCode::OK);
}

#[tokio::test]
async fn refused_and_failed_side_questions() {
    let home = prepare();
    let cloned = home.path().canonicalize().unwrap().join("Developer/cloned");
    fs::create_dir_all(&cloned).unwrap();
    let cockpit = Cockpit::start_in(home);
    let response = cockpit
        .http
        .post(cockpit.url("/api/folders"))
        .bearer_auth(TOKEN)
        .json(&json!({"path": cloned}))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let refused = async |folder: &str, question: &str, reason: &str| {
        let (status, error) = cockpit.btw(folder, ID, question).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(error.contains(reason), "{error}");
    };
    refused("app", "why", "no messages yet").await;
    let bookkeeping = json!({"type":"mode","mode":"normal"});
    cockpit.write_transcript("app", ID, &[bookkeeping]);
    refused("app", "why", "no messages yet").await;
    cockpit.write_chat("app", ID);
    refused("app", " \n", "empty").await;
    refused("app", &"x".repeat(20 * 1024 + 1), "20 KB").await;
    refused("cloned", "why", "not trusted").await;
    refused("my_app", "why", "different folder").await;
    refused("../outside", "why", "not open here").await;
    assert!(!cockpit.path("btw-why.args").exists());

    let failed = StatusCode::INTERNAL_SERVER_ERROR;
    let (status, error) = cockpit.btw("app", ID, "crash").await;
    assert!(
        status == failed && error.contains("something broke"),
        "{error}"
    );
    let (status, error) = cockpit.btw("app", ID, "limit").await;
    assert!(
        status == failed && error == "You have hit your limit",
        "{error}"
    );
    assert_eq!(
        cockpit.btw("app", ID, &"x".repeat(20 * 1024)).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn side_questions_are_few_and_end_with_their_client() {
    let mut cockpit = Cockpit::start();
    let mut open = Vec::new();
    for (n, id) in session_ids().take(4).enumerate() {
        cockpit.write_chat("app", &id);
        if n == 3 {
            break;
        }
        let http = cockpit.http.clone();
        let url = cockpit.url(&format!("/api/sessions/{id}/btw"));
        let body = json!({"folder":"app","question":format!("slow{n}")});
        let asking =
            tokio::spawn(async move { http.post(url).bearer_auth(TOKEN).json(&body).send().await });
        let pids = cockpit.slow_question(&format!("slow{n}")).await;
        open.push((id, asking, pids));
    }
    let fourth = session_ids().nth(3).unwrap();
    let ((same, reason), (more, _)) = tokio::join!(
        cockpit.btw("app", &open[0].0, "again"),
        cockpit.btw("app", &fourth, "again"),
    );
    assert_eq!(
        (same, more),
        (StatusCode::TOO_MANY_REQUESTS, StatusCode::TOO_MANY_REQUESTS)
    );
    assert!(reason.contains("about this chat"));

    // The next question right after closing one waits for the end of that.
    let (id, asking, pids) = open.remove(0);
    asking.abort();
    let answer = cockpit.btw("app", &id, "again").await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert!(!pids.iter().any(|pid| alive(pid)));

    let pid = cockpit.process.id().to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    eventually(|| cockpit.process.try_wait().unwrap().is_some()).await;
    for (_, asking, pids) in open {
        assert!(!pids.iter().any(|pid| alive(pid)));
        if let Ok(res) = asking.await.unwrap() {
            assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }
}

#[test]
fn refuses_unsafe_settings() {
    let home = prepare();
    let run = |key: &str, value: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_cockpit"))
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("CLAUDE_BIN", "/bin/sh")
            .env("AGENT_AUTH_TOKEN", TOKEN)
            .env("BIND_ADDR", "127.0.0.1:0")
            .env(key, value)
            .current_dir(home.path())
            .output()
            .unwrap();
        assert!(!output.status.success(), "{key}={value}");
        String::from_utf8(output.stderr).unwrap()
    };
    assert!(run("BIND_ADDR", "0.0.0.0:0").contains("refusing 0.0.0.0"));
    assert!(run("AGENT_AUTH_TOKEN", "").contains("not set"));
    assert!(run("AGENT_AUTH_TOKEN", "short").contains("32"));
    assert!(run("CLAUDE_BIN", "").contains("which claude"));
    assert!(run("WATCH_ROOT", "/nope").contains("WATCH_ROOT"));
    assert!(run("COCKPIT_TERMINAL_KEEP_MINUTES", "-1").contains("KEEP_MINUTES"));
    fs::write(
        home.path().join(".env"),
        "AGENT_AUTH_TOKEN=0123 45 oops secret\n",
    )
    .unwrap();
    assert!(!run("WATCH_ROOT", "/nope").contains("oops"));
}

impl Cockpit {
    async fn job_request(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let request = self.http.request(method, self.url(path)).bearer_auth(TOKEN);
        let res = request.json(&body).send().await.unwrap();
        (res.status(), res.json().await.unwrap())
    }

    /// Saves a job that must be fine, and returns it as it is then.
    async fn save_job(&self, job: Value) -> Job {
        let before: Vec<u64> = self.jobs().await.iter().map(|job| job.id).collect();
        let id = job["id"].as_u64();
        let (status, body) = self.job_request(Method::POST, "/api/jobs", job).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let jobs: Vec<Job> = serde_json::from_value(body).unwrap();
        let is_it = |job: &Job| id.map_or(!before.contains(&job.id), |id| job.id == id);
        jobs.into_iter().find(is_it).unwrap()
    }

    async fn jobs(&self) -> Vec<Job> {
        self.json("/api/jobs").await
    }

    async fn job(&self, id: u64) -> Job {
        let jobs = self.jobs().await;
        jobs.into_iter().find(|job| job.id == id).unwrap()
    }

    /// Waits until a job has had its turn again.
    async fn job_after(&self, id: u64, last_ms: u64) -> Job {
        let start = Instant::now();
        loop {
            let job = self.job(id).await;
            if job.last.as_ref().is_some_and(|last| last.at_ms > last_ms) {
                return job;
            }
            assert!(start.elapsed() < PATIENCE, "it had no turn");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// How often a prompt was sent to any chat, by the transcripts.
    fn times_sent(&self, text: &str) -> usize {
        let Ok(projects) = fs::read_dir(self.path("cc/projects")) else {
            return 0;
        };
        let files = projects.flat_map(|dir| fs::read_dir(dir.unwrap().path()).unwrap());
        let texts = files.map(|file| fs::read_to_string(file.unwrap().path()).unwrap());
        texts
            .map(|t| t.matches(&format!("\"{text}\"")).count())
            .sum()
    }
}

/// Jobs as a daemon that is off has left them. Each has the next id.
fn leave_jobs(home: &Path, jobs: &[Value]) {
    let mut jobs = jobs.to_vec();
    for (n, job) in jobs.iter_mut().enumerate() {
        job["id"] = json!(n + 1);
    }
    let saved = json!({"last_id": jobs.len(), "jobs": jobs});
    fs::write(home.join("state/jobs.json"), saved.to_string()).unwrap();
}

fn once(text: &str, at_ms: u64) -> Value {
    json!({"folder": "app", "text": text, "when": {"type": "once", "at_ms": at_ms}})
}

/// On a day that is far enough away not to come during a test.
fn yearly(text: &str) -> Value {
    json!({"folder": "app", "text": text, "when": {"type": "cron", "line": "0 0 29 2 *"}})
}

/// The same job, already due.
fn due(mut job: Value) -> Value {
    job["next_ms"] = json!(now_ms() - 3_600_000);
    job
}

#[tokio::test]
async fn a_prompt_is_sent_when_its_time_comes_and_only_then() {
    let cockpit = Cockpit::start();
    let mut events = cockpit.ws("/ws/events").await;
    let at = now_ms() + 1000;
    let job = cockpit.save_job(once("PRIVATE hi", at)).await;
    assert_eq!((job.next_ms, &job.last), (Some(at), &None));
    let mut changes = 0;
    while changes < 2 {
        changes += usize::from(next_event(&mut events).await == DashboardEvent::JobsChanged);
    }
    let sent = cockpit.job(job.id).await;
    let last = sent.last.clone().unwrap();
    assert_eq!((sent.next_ms, last.error), (None, None));
    assert!((at..at + 5000).contains(&last.at_ms));
    let mut ws = cockpit.chat(&last.session_id).await;
    whole_run(&mut ws).await;
    let history = cockpit.history(&last.session_id).await;
    assert!(!history.items.is_empty());
    assert_eq!(cockpit.times_sent("PRIVATE hi"), 1);

    // Whoever was still editing it does not send it again.
    let mut late = once("PRIVATE hi", at);
    late["id"] = json!(job.id);
    let (status, body) = cockpit.job_request(Method::POST, "/api/jobs", late).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let mode = fs::metadata(cockpit.path("state/jobs.json")).unwrap();
    assert_eq!(mode.permissions().mode() & 0o777, 0o600);
    assert!(!cockpit.log.lock().unwrap().contains("PRIVATE"));
    let cockpit = cockpit.restart();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(cockpit.jobs().await, [sent]);
    assert_eq!(cockpit.times_sent("PRIVATE hi"), 1);
    assert!(!cockpit.log.lock().unwrap().contains("PRIVATE"));
}

#[tokio::test]
async fn missed_prompts_are_sent_once() {
    let home = prepare();
    let hour_ago = now_ms() - 3_600_000;
    let mut paused = once("paused", hour_ago);
    paused["paused"] = json!(true);
    // Two for the same chat at the same time.
    let [same_1, same_2] = ["same 1", "same 2"].map(|text| {
        let mut job = due(once(text, hour_ago));
        job["session_id"] = json!(ID);
        job
    });
    let missed = due(once("missed", hour_ago));
    let jobs = [missed, due(yearly("again")), paused, same_1, same_2];
    leave_jobs(home.path(), &jobs);
    let mut cockpit = Cockpit::start_in(home);
    for restarted in [false, true] {
        if restarted {
            cockpit = cockpit.restart();
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        for id in [1, 2, 4, 5] {
            let job = cockpit.job_after(id, 0).await;
            assert_eq!(job.last.unwrap().error, None, "{id}");
            assert_eq!(job.next_ms.is_some_and(|at| at > now_ms()), id == 2);
        }
        for text in ["missed", "again", "same 1", "same 2"] {
            eventually(|| cockpit.times_sent(text) > 0).await;
            assert_eq!(cockpit.times_sent(text), 1, "{text}");
        }
    }
    assert_eq!(cockpit.times_sent("paused"), 0);
    assert_eq!(cockpit.job(3).await.last, None);
}

#[tokio::test]
async fn a_prompt_for_a_busy_chat_waits_there() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    let mut job = once("then this", now_ms() + 300);
    job["session_id"] = json!(ID);
    let job = cockpit.save_job(job).await;
    let is_waiting = |e: &ChatEvent| matches!(e, ChatEvent::Waiting { .. });
    let frames = until(&mut ws, is_waiting).await;
    assert_eq!(waiting(&frames), [["then this"]]);
    let last = cockpit.job_after(job.id, 0).await.last.unwrap();
    assert_eq!((last.session_id.as_str(), last.error), (ID, None));
    fs::write(cockpit.path("go"), "").unwrap();
    let frames = whole_run(&mut ws).await;
    assert_eq!(heard(&frames)[0].text, "then this");
    assert_eq!(cockpit.times_sent("then this"), 1);
}

#[tokio::test]
async fn repeating_prompts_do_not_pile_up() {
    let home = prepare();
    let soon = now_ms() + 4000;
    let mut same = yearly("again");
    same["session_id"] = json!(ID);
    // The chat of the last time is still at work.
    let mut fresh = yearly("again");
    fresh["last"] = json!({"at_ms": 1, "session_id": ID});
    for job in [&mut same, &mut fresh] {
        job["next_ms"] = json!(soon);
    }
    leave_jobs(home.path(), &[same, fresh]);
    let cockpit = Cockpit::start_in(home);
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    for id in [1, 2] {
        let job = cockpit.job_after(id, 1).await;
        assert!(job.next_ms.unwrap() > soon);
        let last = job.last.unwrap();
        assert!(last.error.unwrap().contains("busy"));
        assert_eq!(last.session_id, ID);
    }
    fs::write(cockpit.path("go"), "").unwrap();
    let frames = whole_run(&mut ws).await;
    assert!(waiting(&frames).is_empty());
    assert_eq!(cockpit.times_sent("again"), 0);
}

#[tokio::test]
async fn refused_scheduled_prompts() {
    let home = prepare();
    fs::create_dir_all(home.path().join("Developer/cloned")).unwrap();
    let cockpit = Cockpit::start_in(home);
    cockpit.open("Developer/cloned").await;
    cockpit.write_chat("my_app", ID);
    let later = now_ms() + 3_600_000;
    let with = |field: &str, value: Value| {
        let mut job = once("PRIVATE", later);
        job[field] = value;
        job
    };
    let cron = |line: &str| with("when", json!({"type": "cron", "line": line}));
    for (job, reason) in [
        (with("text", json!(" \n")), "empty"),
        (with("text", json!("x".repeat((1 << 20) + 1))), "1 MB"),
        (with("folder", json!("cloned")), "not trusted"),
        (with("folder", json!("missing")), "not open"),
        (with("folder", json!("../outside")), "not open"),
        (once("PRIVATE", now_ms() - 360_000), "already passed"),
        (cron("* * * *"), "five fields"),
        (cron("61 * * * *"), "61"),
        (cron("0 0 31 2 *"), "no such date"),
        (with("session_id", json!("../x")), "not a chat"),
        (with("session_id", json!(ID)), "different folder"),
        (with("options", json!({"model": "--evil"})), "model"),
        (with("options", json!({"effort": "none"})), "effort"),
    ] {
        let (status, body) = cockpit.job_request(Method::POST, "/api/jobs", job).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reason}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains(reason), "{error}");
    }
    let odd = with("when", json!("PRIVATE"));
    let (status, body) = cockpit.job_request(Method::POST, "/api/jobs", odd).await;
    assert!(status.is_client_error() && !body.to_string().contains("PRIVATE"));

    for (method, path, body) in [
        (Method::POST, "/api/jobs", with("id", json!(7))),
        (Method::DELETE, "/api/jobs/7", Value::Null),
        (Method::POST, "/api/jobs/7/run", Value::Null),
    ] {
        let (status, body) = cockpit.job_request(method, path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert!(body["error"].is_string());
    }
    assert!(cockpit.jobs().await.is_empty());

    // A time that is as good as never must not overflow.
    cockpit.save_job(once("PRIVATE", u64::MAX)).await;
    for _ in 1..MAX_JOBS {
        cockpit.save_job(once("PRIVATE", later)).await;
    }
    let more = once("PRIVATE", later);
    let (status, body) = cockpit.job_request(Method::POST, "/api/jobs", more).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("already"));
    assert_eq!(cockpit.jobs().await.len(), MAX_JOBS);
    // Changing one is still possible, also to the largest prompt at its largest on the wire.
    let mut largest = with("id", json!(cockpit.jobs().await[0].id));
    largest["text"] = json!("\u{1}".repeat(1 << 20));
    cockpit.save_job(largest).await;
    assert!(!cockpit.log.lock().unwrap().contains("PRIVATE"));
}

#[tokio::test]
async fn scheduled_prompts_can_be_changed() {
    let cockpit = Cockpit::start();
    let run = async |id: u64| {
        let path = format!("/api/jobs/{id}/run");
        let sent = cockpit.job_request(Method::POST, &path, Value::Null).await;
        assert_eq!(sent.0, StatusCode::OK, "{}", sent.1);
        cockpit.job(id).await
    };
    let daily = json!({"folder": "app", "text": "one", "options": {"model": "opus"},
        "when": {"type": "cron", "line": " 0  9 * * * "}});
    let job = cockpit.save_job(daily).await;
    assert_eq!(
        job.when,
        protocol::When::Cron {
            line: "0 9 * * *".into()
        }
    );
    let next = job.next_ms;
    assert!(next.unwrap() > now_ms());
    let job = run(job.id).await;
    let last = job.last.clone().unwrap();
    assert_eq!((job.next_ms, &last.error), (next, &None));
    eventually(|| cockpit.times_sent("one") == 1).await;
    let args = fs::read_to_string(cockpit.path("args")).unwrap();
    assert!(args.contains("--model opus") && args.contains(&last.session_id));

    // What a client says about the past and the future does not count.
    let mut paused = job.clone();
    (paused.text, paused.paused) = ("two".into(), true);
    (paused.last, paused.next_ms) = (None, Some(1));
    let paused = cockpit.save_job(json!(paused)).await;
    assert_eq!((paused.text.as_str(), paused.next_ms), ("two", None));
    assert_eq!(paused.last, job.last);
    let mut resumed = paused;
    resumed.paused = false;
    let resumed = cockpit.save_job(json!(resumed)).await;
    assert!(resumed.next_ms == next && resumed.last == job.last);

    // One that cannot be sent any more says why.
    assert_eq!(cockpit.close("app").await, StatusCode::OK);
    let last = run(job.id).await.last.unwrap();
    assert!(last.error.unwrap().contains("not open"));
    cockpit.open("Developer/app").await;

    let later = cockpit.save_job(once("three", now_ms() + 3_600_000)).await;
    assert!(later.next_ms.is_some());
    let later = run(later.id).await;
    assert_eq!((later.next_ms, later.last.unwrap().error), (None, None));
    eventually(|| cockpit.times_sent("three") == 1).await;

    let path = format!("/api/jobs/{}", job.id);
    let (status, left) = cockpit
        .job_request(Method::DELETE, &path, Value::Null)
        .await;
    assert_eq!(
        (status, left.as_array().unwrap().len()),
        (StatusCode::OK, 1)
    );
    let cockpit = cockpit.restart();
    let ids: Vec<u64> = cockpit.jobs().await.iter().map(|job| job.id).collect();
    assert_eq!(ids, [later.id]);
    // Ids are not used again.
    let new = cockpit.save_job(yearly("four")).await;
    assert!(new.id > later.id);
}

impl Cockpit {
    fn with_codex() -> Self {
        Self::with_codex_settings(&[])
    }

    fn with_codex_settings(settings: &[(&str, &str)]) -> Self {
        let home = prepare();
        let dir = home.path().join("fake");
        let mut options = vec![
            ("CODEX_HOME", dir.to_str().unwrap()),
            (
                "CODEX_BIN",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-codex.py"),
            ),
        ];
        options.extend_from_slice(settings);
        Self::start_with(home, &options)
    }

    async fn codex_chat(&self) -> (String, Ws) {
        let new: NewSession = self
            .http
            .post(self.url("/api/folders/app/sessions"))
            .bearer_auth(TOKEN)
            .json(&json!({"agent":"codex"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(new.agent, protocol::Agent::Codex);
        let mut ws = self.chat(&new.session_id).await;
        idle_hello(&mut ws).await;
        (new.session_id, ws)
    }
}

#[tokio::test]
async fn codex_is_optional_and_unknown_ids_are_not_claude() {
    let cockpit = Cockpit::start();
    let options: PromptOptions = cockpit.json("/api/options").await;
    assert!(!options.codex);
    let res = cockpit
        .http
        .post(cockpit.url("/api/folders/app/sessions"))
        .bearer_auth(TOKEN)
        .json(&json!({"agent":"codex"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let mut ws = cockpit.chat(&uuid::Uuid::new_v4().to_string()).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "unknown").await;
    assert!(matches!(
        frame(&mut ws).await.event,
        ChatEvent::Error { message } if message.contains("Copy your text") && message.contains("New chat")
    ));
    assert!(!cockpit.path("args").exists());
}

#[tokio::test]
async fn codex_replays_a_turn_and_stops_only_that_chat() {
    let cockpit = Cockpit::with_codex();
    let (id, mut ws) = cockpit.codex_chat().await;
    prompt(&mut ws, "app", "hold").await;
    while !matches!(frame(&mut ws).await.event, ChatEvent::TextDelta { .. }) {}
    drop(ws);
    let (_, mut other) = cockpit.codex_chat().await;
    let image = cockpit.upload(PNG).await;
    send(&mut other,json!({"type":"prompt","folder":"app","text":"picture","images":[image],"options":{"plan":true}})).await;
    let frames = whole_run(&mut other).await;
    assert_eq!(done(&frames), (false, false), "{frames:?}");
    assert_eq!(text_of(&frames), "reply");
    assert_eq!(cockpit.history(&id).await.agent, protocol::Agent::Codex);
    let mut late = cockpit.chat(&id).await;
    send(&mut late, json!({"type":"abort"})).await;
    let frames = whole_run(&mut late).await;
    assert_ordered(&frames);
    assert_eq!(text_of(&frames), "reply");
    assert_eq!(done(&frames), (false, true));
    assert!(
        frames
            .iter()
            .any(|f| matches!(f.event, ChatEvent::Thought { duration_ms: 1400 }))
    );
    for tool in ["Bash", "FileChange"] {
        assert!(
            frames
                .iter()
                .any(|f| matches!(&f.event,ChatEvent::ToolUse{name,..} if name==tool))
        );
    }
    assert_eq!(
        fs::read_to_string(cockpit.path("fake/starts")).unwrap(),
        "start\n"
    );
    cockpit.wait_for_file("fake/refused").await;
}

#[tokio::test]
async fn codex_reports_failures_and_restarts() {
    let cockpit = Cockpit::with_codex();
    let (_, mut ws) = cockpit.codex_chat().await;
    for (text, why) in [("fail", "limit"), ("die", "server stopped")] {
        prompt(&mut ws, "app", text).await;
        let frames = whole_run(&mut ws).await;
        assert_eq!(done(&frames), (true, false));
        assert!(
            frames
                .iter()
                .any(|f| matches!(&f.event,ChatEvent::Error{message} if message.contains(why))),
            "{frames:?}"
        );
    }
    prompt(&mut ws, "app", "again").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    assert!(cockpit.path("fake/resumed").exists());
    fs::write(cockpit.path("fake/signed-out"), "").unwrap();
    prompt(&mut ws, "app", "login").await;
    let frames = whole_run(&mut ws).await;
    assert!(frames.iter().any(
        |f| matches!(&f.event,ChatEvent::Error{message} if message=="Run `codex login` on the Mac")
    ));
}

#[tokio::test]
async fn codex_ends_with_the_test_daemon() {
    let mut cockpit = Cockpit::with_codex();
    let (_, mut ws) = cockpit.codex_chat().await;
    prompt(&mut ws, "app", "hold").await;
    while !matches!(frame(&mut ws).await.event, ChatEvent::TextDelta { .. }) {}
    let pid = cockpit.process.id().to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    assert_eq!(done(&whole_run(&mut ws).await), (false, true));
    eventually(|| cockpit.process.try_wait().unwrap().is_some()).await;
}

async fn sandbox_refused(ws: &mut Ws) {
    let frames = whole_run(ws).await;
    assert_eq!(done(&frames), (true, false));
    assert!(frames.iter().any(|f| match &f.event {
        ChatEvent::Error { message } => message.contains("sandbox") && message.contains("server"),
        _ => false,
    }));
}

#[tokio::test]
async fn codex_never_upgrades_a_sandboxed_turn_to_full_access() {
    for host in ["mac", "server"] {
        let cockpit = Cockpit::with_codex_settings(&[
            ("COCKPIT_HOST", host),
            ("CLAUDE_PERMISSION_MODE", "bypassPermissions"),
        ]);
        let (id, mut ws) = cockpit.codex_chat().await;
        let access = cockpit.path("fake/access");
        for (options, expected) in [
            (json!({"plan":true}), "readOnly never"),
            (json!({"ask_first":true}), "workspaceWrite on-request"),
        ] {
            send(
                &mut ws,
                json!({
                    "type":"prompt","folder":"app","text":"report access","options":options
                }),
            )
            .await;
            if host == "server" {
                sandbox_refused(&mut ws).await;
                assert!(!access.exists());
            } else {
                assert_eq!(done(&whole_run(&mut ws).await), (false, false));
                assert_eq!(read_trimmed(&access), expected);
            }
        }
        prompt(&mut ws, "app", "report access").await;
        assert_eq!(done(&whole_run(&mut ws).await), (false, false));
        assert_eq!(read_trimmed(&access), "dangerFullAccess never");
        assert_eq!(
            cockpit.btw("app", &id, "idle").await,
            (StatusCode::OK, "side answer".into())
        );
    }

    // Without bypassPermissions even an ordinary turn needs workspace-write.
    let limited = Cockpit::with_codex_settings(&[("COCKPIT_HOST", "server")]);
    let (_, mut ws) = limited.codex_chat().await;
    prompt(&mut ws, "app", "report access").await;
    sandbox_refused(&mut ws).await;
    assert!(!limited.path("fake/access").exists());
}

#[tokio::test]
async fn codex_permissions_follow_settings_unless_overridden() {
    for (mode, expected) in [("", "full"), ("acceptEdits", "limited")] {
        let home = prepare();
        let dir = home.path().join("fake");
        fs::create_dir(&dir).unwrap();
        if expected == "full" {
            fs::write(dir.join("full"), "").unwrap();
        }
        fs::write(
            home.path().join("cc/settings.json"),
            r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
        )
        .unwrap();
        let cockpit = Cockpit::start_with(
            home,
            &[
                ("CLAUDE_PERMISSION_MODE", mode),
                ("CODEX_HOME", dir.to_str().unwrap()),
                (
                    "CODEX_BIN",
                    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-codex.py"),
                ),
            ],
        );
        let (_, mut ws) = cockpit.codex_chat().await;
        prompt(&mut ws, "app", expected).await;
        assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    }
}

#[tokio::test]
async fn codex_only_replaces_an_empty_thread() {
    let cockpit = Cockpit::with_codex();
    let (id, mut ws) = cockpit.codex_chat().await;
    prompt(&mut ws, "app", "refuse").await;
    assert_eq!(done(&whole_run(&mut ws).await), (true, false));
    let mapping = || {
        serde_json::from_slice::<Value>(&fs::read(cockpit.path("state/chats.json")).unwrap())
            .unwrap()[&id]["thread"]
            .clone()
    };
    assert!(mapping().is_null());
    prompt(&mut ws, "app", "fail").await;
    assert_eq!(done(&whole_run(&mut ws).await), (true, false));
    let failed = mapping();
    fs::write(cockpit.path("fake/missing"), "").unwrap();
    prompt(&mut ws, "app", "retry").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    let good = mapping();
    assert_ne!(failed, good);
    prompt(&mut ws, "app", "another").await;
    assert_eq!(done(&whole_run(&mut ws).await), (true, false));
    assert_eq!(good, mapping());
}

impl Cockpit {
    async fn external_chat(&self) -> SessionSummary {
        fs::create_dir_all(self.path("fake")).unwrap();
        fs::write(self.path("fake/external"), "").unwrap();
        timeout(PATIENCE, async {
            loop {
                let rows: Vec<SessionSummary> = self.json("/api/folders/app/sessions").await;
                if let Some(row) = rows
                    .into_iter()
                    .find(|row| row.agent == protocol::Agent::Codex)
                {
                    return row;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn codex_chats_arrive_after_claude_and_can_be_renamed_and_archived() {
    let cockpit = Cockpit::with_codex();
    cockpit.write_chat("app", ID);
    fs::create_dir_all(cockpit.path("fake")).unwrap();
    fs::write(cockpit.path("fake/slow"), "").unwrap();
    let list = async || -> Vec<SessionSummary> { cockpit.json("/api/folders/app/sessions").await };
    let first = list().await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].agent, protocol::Agent::Claude);
    cockpit.wait_for_file("fake/listing").await;
    fs::remove_file(cockpit.path("fake/slow")).unwrap();
    let chat = cockpit.external_chat().await;
    assert_eq!(chat.title, "Earlier");
    let rows = list().await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].session_id, ID);
    let path = format!("/api/sessions/{}", chat.session_id);
    let res = cockpit
        .http
        .put(cockpit.url(&format!("{path}/title")))
        .bearer_auth(TOKEN)
        .json(&json!({"title":" New   title "}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(cockpit.external_chat().await.title, "New title");
    let res = cockpit
        .http
        .delete(cockpit.url(&path))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert!(cockpit.path("fake/archived").exists());
    assert_eq!(list().await.len(), 1);
}

#[tokio::test]
async fn codex_chats_open_elsewhere_take_no_prompts_until_closed_there() {
    let cockpit = Cockpit::with_codex();
    let locks = cockpit.path("fake/thread-writer-locks");
    fs::create_dir_all(&locks).unwrap();
    let id = cockpit.external_chat().await.session_id;
    let theirs = fs::File::create(locks.join("outside.lock")).unwrap();
    theirs.lock().unwrap();
    assert!(cockpit.external_chat().await.open_elsewhere);

    let mut ws = cockpit.chat(&id).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hi").await;
    let ChatEvent::Error { message } = frame(&mut ws).await.event else {
        panic!()
    };
    assert!(message.contains("open in Codex elsewhere"), "{message}");
    assert!(!cockpit.path("fake/resumed").exists());

    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    drop(theirs);
    fs::remove_file(locks.join("outside.lock")).unwrap();
    while next_event(&mut events).await != DashboardEvent::FoldersChanged {}
    assert!(!cockpit.external_chat().await.open_elsewhere);
    prompt(&mut ws, "app", "hi").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));

    // Our own server keeps it open for a while, which is no reason to refuse.
    let ours = fs::File::create(locks.join("outside.lock")).unwrap();
    ours.lock().unwrap();
    assert!(!cockpit.external_chat().await.open_elsewhere);
}

#[tokio::test]
async fn codex_at_work_elsewhere_shows_beside_claude() {
    let cockpit = Cockpit::with_codex();
    let day = cockpit.path("fake/sessions/2026/01/02");
    let locks = cockpit.path("fake/thread-writer-locks");
    fs::create_dir_all(&day).unwrap();
    fs::create_dir_all(&locks).unwrap();
    let theirs = fs::File::create(locks.join("outside.lock")).unwrap();
    theirs.lock().unwrap();
    cockpit.external_chat().await;
    let event = |kind: &str| {
        json!({"timestamp":"t","type":"event_msg","payload":{"type":kind}}).to_string() + "\n"
    };
    let cwd = cockpit.path("Developer/app");
    let mut log = json!({"type":"session_meta","payload":{"cwd":cwd}}).to_string() + "\n";
    log += &event("task_started");
    let path = day.join("rollout-1-outside.jsonl");
    fs::write(&path, &log).unwrap();
    let working = async || {
        let folders: Vec<FolderInfo> = cockpit.json("/api/folders").await;
        folders
            .into_iter()
            .find(|f| f.name == "app")
            .unwrap()
            .working
    };
    use protocol::Agent::{Claude, Codex};
    assert_eq!(working().await, [Codex]);
    assert!(cockpit.external_chat().await.running);

    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hold").await;
    until(&mut ws, |e| matches!(e, ChatEvent::TextDelta { .. })).await;
    assert_eq!(working().await, [Claude, Codex]);

    fs::write(&path, log + &event("task_complete")).unwrap();
    assert_eq!(working().await, [Claude]);
    assert!(!cockpit.external_chat().await.running);
}

#[tokio::test]
async fn codex_rollouts_refresh_the_list_without_a_reload() {
    let cockpit = Cockpit::with_codex();
    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    fs::create_dir_all(cockpit.path("fake/sessions")).unwrap();
    fs::write(cockpit.path("fake/external"), "").unwrap();
    fs::write(cockpit.path("fake/sessions/rollout.jsonl"), "").unwrap();
    timeout(PATIENCE, async {
        loop {
            if matches!(
                next_event(&mut events).await,
                DashboardEvent::FoldersChanged | DashboardEvent::Lagged
            ) {
                let list: Vec<SessionSummary> = cockpit.json("/api/folders/app/sessions").await;
                if list.iter().any(|s| s.agent == protocol::Agent::Codex) {
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn codex_history_pages_and_replay_meet_at_the_start_of_a_turn() {
    let cockpit = Cockpit::with_codex();
    let id = cockpit.external_chat().await.session_id;
    let url = format!("/api/sessions/{id}/history?limit=100");
    let all: HistoryPage = cockpit.json(&url).await;
    assert!(all.prev_cursor.is_none());
    // Small pages also end within a turn, and lose nothing.
    for limit in [1, 2, 3, 7] {
        let url = format!("/api/sessions/{id}/history?limit={limit}");
        let mut page: HistoryPage = cockpit.json(&url).await;
        let mut read = page.items;
        while let Some(before) = page.prev_cursor {
            page = cockpit.json(&format!("{url}&before={before}")).await;
            assert!(page.items.len() <= limit + 1);
            read.splice(0..0, page.items);
        }
        assert_eq!(read, all.items);
    }
    let url = format!("/api/sessions/{id}/history?limit=7");
    let page: HistoryPage = cockpit.json(&url).await;
    assert_eq!(page.items.len(), 7);
    assert!(
        matches!(&page.items[0].body,HistoryBody::User{text,image_count:1,images} if text=="Later" && images.is_empty())
    );
    assert_eq!(
        page.items[1].body,
        HistoryBody::Thought { duration_ms: 1400 }
    );
    assert!(matches!(&page.items[2].body,HistoryBody::ToolUse{name,..} if name=="Bash"));
    assert!(
        matches!(&page.items[3].body,HistoryBody::ToolResult{is_error:true,content,..} if content=="folder")
    );
    assert!(matches!(&page.items[4].body,HistoryBody::ToolUse{name,..} if name=="FileChange"));
    let before = page.prev_cursor.unwrap();
    let older: HistoryPage = cockpit.json(&format!("{url}&before={before}")).await;
    assert!(older.prev_cursor.is_none());
    assert!(matches!(&older.items[0].body,HistoryBody::User{text,..} if text=="Earlier"));
    let mut ws = cockpit.chat(&id).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hold").await;
    let run = loop {
        let next = frame(&mut ws).await;
        if matches!(next.event, ChatEvent::TextDelta { .. }) {
            break next.run_id;
        }
    };
    assert!(cockpit.path("fake/resumed").exists());
    let during = cockpit.history(&id).await;
    assert_eq!(during.completed_run_id, Some(run - 1));
    assert_eq!(during.items.len(), 8);
    assert_eq!(during.items[1..], page.items);
    send(&mut ws, json!({"type":"abort"})).await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, true));
    let after = cockpit.history(&id).await;
    assert_eq!(after.completed_run_id, Some(run));
    assert!(after.items.len() > 8);
}

#[tokio::test]
async fn codex_controls_and_limits_are_separate() {
    let cockpit = Cockpit::with_codex();
    let models: Vec<protocol::CodexModel> = cockpit.json("/api/codex/models").await;
    assert_eq!(models.len(), 2);
    assert_eq!(models[1].efforts, ["low", "xhigh"]);
    assert_eq!(models[0].default_effort.as_deref(), Some("medium"));
    let limits: protocol::UsageSnapshot = cockpit.json("/api/codex/usage").await;
    assert!(limits.five_hour.is_none());
    assert_eq!(limits.seven_day.unwrap().resets_at_ms, Some(4102444800000));
    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    let (_, mut ws) = cockpit.codex_chat().await;
    for (model, error) in [("unknown", true), ("small", true), ("large", false)] {
        send(&mut ws,json!({"type":"prompt","folder":"app","text":"selection","options":{"model":model,"effort":"xhigh"}})).await;
        assert_eq!(done(&whole_run(&mut ws).await), (error, false));
    }
    loop {
        if let DashboardEvent::CodexUsageUpdate { usage } = next_event(&mut events).await {
            assert_eq!(usage.five_hour.unwrap().used_percent, 32.0);
            break;
        }
    }
    let claude: protocol::UsageSnapshot = cockpit.json("/api/usage").await;
    assert!(claude.five_hour.is_none());
}

#[tokio::test]
async fn codex_waits_for_approval_and_replays_it_to_another_device() {
    let cockpit = Cockpit::with_codex();
    let (id, mut ws) = cockpit.codex_chat().await;
    prompt(&mut ws, "app", "approve").await;
    let command = question(&mut ws).await;
    assert!(
        matches!(&command.about,About::Tool{name,input,reason,..} if name=="Bash" && input["command"]=="pwd" && input["cwd"]=="app" && reason.as_deref()==Some("Check"))
    );
    drop(ws);
    let mut late = cockpit.chat(&id).await;
    assert_eq!(question(&mut late).await, command);
    let (_, mut other) = cockpit.codex_chat().await;
    prompt(&mut other, "app", "deny").await;
    let file = question(&mut other).await;
    assert!(
        matches!(&file.about,About::Tool{name,input,..} if name=="FileChange" && input["changes"][0]["diff"]=="one" && input["grantRoot"]=="src")
    );
    answer(&mut other, &command.id, json!({"decision":"allow"})).await;
    assert_eq!(refused(&mut other).await.0, command.id);
    answer(&mut other, &file.id, json!({"decision":"deny"})).await;
    assert_eq!(closed(&mut other).await, (file.id, QuestionOutcome::Denied));
    assert_eq!(done(&whole_run(&mut other).await), (false, false));
    answer(&mut late, &command.id, json!({"decision":"allow"})).await;
    assert_eq!(
        closed(&mut late).await,
        (command.id, QuestionOutcome::Allowed)
    );
    assert_eq!(done(&whole_run(&mut late).await), (false, false));
}

#[tokio::test]
async fn codex_maps_answers_to_the_original_questions() {
    let cockpit = Cockpit::with_codex();
    let (_, mut ws) = cockpit.codex_chat().await;
    prompt(&mut ws, "app", "choices").await;
    let q = question(&mut ws).await;
    assert!(
        matches!(&q.about,About::Choices{questions} if questions.len()==2 && questions[0].options[0].label=="Blue" && questions[1].options.is_empty())
    );
    answer(&mut ws, &q.id, json!({"decision":"allow"})).await;
    assert_eq!(refused(&mut ws).await.0, q.id);
    answer(
        &mut ws,
        &q.id,
        json!({"decision":"allow","answers":{"Which color?":"Blue","What size?":"10"}}),
    )
    .await;
    assert_eq!(closed(&mut ws).await, (q.id, QuestionOutcome::Allowed));
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    prompt(&mut ws, "app", "skip").await;
    let q = question(&mut ws).await;
    answer(&mut ws, &q.id, json!({"decision":"deny"})).await;
    assert_eq!(closed(&mut ws).await, (q.id, QuestionOutcome::Denied));
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
}

#[tokio::test]
async fn codex_withdraws_unanswered_questions() {
    let cockpit = Cockpit::with_codex();
    for text in ["withdraw", "silent", "lost"] {
        let (_, mut ws) = cockpit.codex_chat().await;
        prompt(&mut ws, "app", text).await;
        let q = question(&mut ws).await;
        if text == "silent" {
            send(&mut ws, json!({"type":"abort"})).await;
        }
        assert_eq!(
            closed(&mut ws).await,
            (q.id.clone(), QuestionOutcome::Withdrawn)
        );
        if text == "withdraw" {
            answer(&mut ws, &q.id, json!({"decision":"allow"})).await;
            assert_eq!(refused(&mut ws).await.0, q.id);
            send(&mut ws, json!({"type":"abort"})).await;
        }
        assert_eq!(
            done(&whole_run(&mut ws).await),
            (text == "lost", text != "lost")
        );
    }
}

#[tokio::test]
async fn codex_waiting_messages_can_be_taken_back_or_sent_now() {
    let cockpit = Cockpit::with_codex();
    let (id, mut ws) = cockpit.codex_chat().await;
    prompt(&mut ws, "app", "hold").await;
    say(&mut ws, "edit", None).await;
    let first = next_list(&mut ws).await.0.remove(0);
    change(&mut ws, "withdraw", &first.id).await;
    let (empty, withdrawn) = next_list(&mut ws).await;
    assert!(empty.is_empty() && matches!(withdrawn,Some(ChatEvent::Withdrawn{id}) if id==first.id));
    say(&mut ws, "later", None).await;
    let later = next_list(&mut ws).await.0.remove(0);
    change(&mut ws, "send_now", &later.id).await;
    assert_eq!(change_refusal(&mut ws).await.0, later.id);
    drop(ws);
    let mut ws = cockpit.chat(&id).await;
    assert_eq!(next_list(&mut ws).await.0, [later]);
    let image = cockpit.upload(PNG).await;
    send(
        &mut ws,
        json!({"type":"message","text":"image","images":[image]}),
    )
    .await;
    let now = next_list(&mut ws).await.0.pop().unwrap();
    change(&mut ws, "send_now", &now.id).await;
    let frames = whole_run(&mut ws).await;
    assert_eq!(heard(&frames), [&now]);
    assert_eq!(done(&frames), (false, false));
    let next = whole_run(&mut ws).await;
    assert!(
        next.iter()
            .any(|f| matches!(&f.event,ChatEvent::UserMessage{text,..} if text=="later"))
    );
    assert_eq!(done(&next), (false, false));
}

#[tokio::test]
async fn codex_keeps_the_queue_without_a_device_and_returns_it_on_stop() {
    let cockpit = Cockpit::with_codex();
    let (id, mut ws) = cockpit.codex_chat().await;
    prompt(&mut ws, "app", "approve").await;
    let q = question(&mut ws).await;
    for text in ["one", "two"] {
        say(&mut ws, text, None).await;
        next_list(&mut ws).await;
    }
    let saved = || {
        let bytes = fs::read(cockpit.path("state/active-runs.json")).unwrap();
        serde_json::from_slice::<Vec<protocol::InterruptedRun>>(&bytes).unwrap()
    };
    let runs = saved();
    assert_eq!(runs[0].session_id, id);
    assert_eq!(runs[0].messages[0].text, "one");
    assert_eq!(runs[0].messages[1].text, "two");
    drop(ws);
    let mut ws = cockpit.chat(&id).await;
    answer(&mut ws, &q.id, json!({"decision":"allow"})).await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    let frames = whole_run(&mut ws).await;
    assert!(
        frames
            .iter()
            .any(|f| matches!(&f.event,ChatEvent::UserMessage{text,..} if text=="one\n\ntwo"))
    );
    prompt(&mut ws, "app", "hold").await;
    say(&mut ws, "unsent", None).await;
    assert_eq!(next_list(&mut ws).await.0[0].text, "unsent");
    send(&mut ws, json!({"type":"abort"})).await;
    let frames = whole_run(&mut ws).await;
    assert!(waiting(&frames).is_empty());
    assert_eq!(done(&frames), (false, true));
    assert!(saved().is_empty());
}

#[tokio::test]
async fn codex_side_questions_leave_the_parent_untouched() {
    let cockpit = Cockpit::with_codex();
    let (id, mut ws) = cockpit.codex_chat().await;
    assert_eq!(
        cockpit.btw("app", &id, "empty").await.0,
        StatusCode::BAD_REQUEST
    );
    prompt(&mut ws, "app", "first").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    let before = cockpit.history(&id).await;
    let mapping = fs::read(cockpit.path("state/chats.json")).unwrap();
    assert_eq!(
        cockpit.btw("app", &id, "idle").await,
        (StatusCode::OK, "side answer".into())
    );
    assert_eq!(cockpit.history(&id).await, before);
    assert!(cockpit.path("fake/released").exists());
    prompt(&mut ws, "app", "hold").await;
    until(&mut ws, |e| matches!(e, ChatEvent::TextDelta { .. })).await;
    let during = cockpit.history(&id).await;
    assert_eq!(
        cockpit.btw("app", &id, "busy").await,
        (StatusCode::OK, "side answer".into())
    );
    assert_eq!(cockpit.history(&id).await, during);
    assert_eq!(fs::read(cockpit.path("state/chats.json")).unwrap(), mapping);
    send(&mut ws, json!({"type":"abort"})).await;
    let frames = whole_run(&mut ws).await;
    assert!(text_of(&frames).is_empty());
    assert_eq!(done(&frames), (false, true));
}

#[tokio::test]
async fn codex_cancels_only_the_side_turn_and_rejects_a_bad_fork() {
    let cockpit = Cockpit::with_codex();
    let (id, mut ws) = cockpit.codex_chat().await;
    prompt(&mut ws, "app", "hold").await;
    until(&mut ws, |e| matches!(e, ChatEvent::TextDelta { .. })).await;
    let http = cockpit.http.clone();
    let url = cockpit.url(&format!("/api/sessions/{id}/btw"));
    let asking = tokio::spawn(async move {
        http.post(url)
            .bearer_auth(TOKEN)
            .json(&json!({"folder":"app","question":"slow"}))
            .send()
            .await
    });
    cockpit.wait_for_file("fake/asking").await;
    asking.abort();
    cockpit.wait_for_file("fake/side-stopped").await;
    cockpit.wait_for_file("fake/released").await;
    fs::write(cockpit.path("fake/bad-fork"), "").unwrap();
    assert_eq!(
        cockpit.btw("app", &id, "again").await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    send(&mut ws, json!({"type":"abort"})).await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, true));
}

#[tokio::test]
async fn codex_subagents_only_update_the_working_list() {
    let cockpit = Cockpit::with_codex();
    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    let (id, mut ws) = cockpit.codex_chat().await;
    prompt(&mut ws, "app", "agents").await;
    let tasks = at_work(&mut ws, "child second").await;
    assert_eq!(tasks[0].task.title, "Scout");
    assert_eq!(tasks[1].task.title, "Look around");
    let mut late = cockpit.chat(&id).await;
    assert_eq!(at_work(&mut late, "child second").await, tasks);
    say(&mut ws, "finish child", None).await;
    let message = next_list(&mut ws).await.0.remove(0);
    change(&mut ws, "send_now", &message.id).await;
    at_work(&mut ws, "").await;
    let mut replay = cockpit.chat(&id).await;
    send(&mut ws, json!({"type":"abort"})).await;
    let frames = whole_run(&mut replay).await;
    assert!(text_of(&frames).is_empty());
    assert_eq!(done(&frames), (false, true));
    loop {
        if let DashboardEvent::RunFinished {
            session_id,
            aborted,
            ..
        } = next_event(&mut events).await
        {
            assert_eq!(session_id, id);
            assert!(aborted);
            break;
        }
    }
}

#[tokio::test]
async fn codex_scheduled_prompts_start_a_chat_or_wait_in_one() {
    let cockpit = Cockpit::with_codex();
    let mut new = once("hold", now_ms() + 200);
    new["agent"] = json!("codex");
    let saved = cockpit.save_job(new).await;
    assert_eq!(saved.agent, protocol::Agent::Codex);
    let last = cockpit.job_after(saved.id, 0).await.last.unwrap();
    assert_eq!(last.error, None);
    let id = last.session_id;
    let mut ws = cockpit.chat(&id).await;
    until(&mut ws, |e| matches!(e, ChatEvent::TextDelta { .. })).await;
    assert_eq!(cockpit.history(&id).await.agent, protocol::Agent::Codex);
    let mut existing = once("scheduled", now_ms() + 300);
    existing["session_id"] = json!(id);
    assert_eq!(
        cockpit
            .job_request(Method::POST, "/api/jobs", existing.clone())
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    existing["agent"] = json!("codex");
    let job = cockpit.save_job(existing).await;
    assert_eq!(next_list(&mut ws).await.0[0].text, "scheduled");
    let last = cockpit.job_after(job.id, 0).await.last.unwrap();
    assert_eq!((last.session_id, last.error), (id, None));
    say(&mut ws, "finish", None).await;
    let now = next_list(&mut ws).await.0.pop().unwrap();
    change(&mut ws, "send_now", &now.id).await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    let next = whole_run(&mut ws).await;
    assert!(
        next.iter()
            .any(|f| matches!(&f.event,ChatEvent::UserMessage{text,..} if text=="scheduled"))
    );
    assert_eq!(done(&next), (false, false));
    assert!(!cockpit.path("args").exists());
}

#[tokio::test]
async fn saved_jobs_default_to_claude_and_unavailable_codex_is_refused() {
    let home = prepare();
    leave_jobs(home.path(), &[due(once("legacy", 1))]);
    let cockpit = Cockpit::start_in(home);
    let job = cockpit.job_after(1, 0).await;
    assert_eq!(job.agent, protocol::Agent::Claude);
    assert_eq!(job.last.unwrap().error, None);
    cockpit.wait_for_file("args").await;
    let mut job = yearly("later");
    job["agent"] = json!("codex");
    assert_eq!(
        cockpit.job_request(Method::POST, "/api/jobs", job).await.0,
        StatusCode::BAD_REQUEST
    );
}

impl Cockpit {
    fn git_in_app(&self, args: &[&str]) {
        let status = Command::new("git")
            .env_clear()
            .env("HOME", self.home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(self.path("Developer/app"))
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }

    async fn review(&self, id: &str) -> reqwest::Response {
        self.http
            .post(self.url(&format!("/api/folders/app/sessions/{id}/review")))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn codex_review_and_return_open_new_chats_in_the_same_folder() {
    let cockpit = Cockpit::with_codex();
    cockpit.git_in_app(&["init", "-q"]);
    fs::write(cockpit.path("Developer/app/new"), "new").unwrap();
    let original = session_ids().next().unwrap();
    let path = cockpit.write_chat("app", &original);
    let before = fs::read(&path).unwrap();
    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    let finished = async |events: &mut Ws, id: &str| {
        loop {
            if let DashboardEvent::RunFinished {
                session_id,
                is_error,
                aborted,
                ..
            } = next_event(events).await
            {
                assert_eq!(session_id, id);
                assert!(!is_error && !aborted);
                break;
            }
        }
    };
    let review: NewSession = cockpit
        .review(&original)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(review.agent, protocol::Agent::Codex);
    assert_eq!(review.folder, "app");
    assert_ne!(review.session_id, original);
    finished(&mut events, &review.session_id).await;
    let findings = cockpit.history(&review.session_id).await;
    assert_eq!(findings.items.len(), 2);
    assert!(
        matches!(&findings.items[1].body,HistoryBody::Assistant{text} if text=="Review finding")
    );
    assert_eq!(fs::read(path).unwrap(), before);
    assert!(!cockpit.path("args").exists());
    cockpit.git_in_app(&["add", "new"]);
    let other: NewSession = cockpit
        .review(&review.session_id)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(other.agent, protocol::Agent::Claude);
    assert_eq!(other.folder, "app");
    assert_ne!(other.session_id, review.session_id);
    assert_ne!(other.session_id, original);
    finished(&mut events, &other.session_id).await;
    assert_eq!(cockpit.history(&review.session_id).await, findings);
    let request = read_trimmed(&cockpit.path("prompt"));
    assert!(
        request.contains("uncommitted changes")
            && request.contains("untracked")
            && request.contains("Do not edit")
    );
    assert!(!request.contains("Review finding"));
    assert!(read_trimmed(&cockpit.path("args")).contains("--permission-mode plan"));
    assert_eq!(read_trimmed(&cockpit.path("Developer/app/new")), "new");
    let mut ws = cockpit.chat(&review.session_id).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "follow up").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    assert!(cockpit.path("fake/resumed").exists());
}

#[tokio::test]
async fn codex_review_checks_the_source_and_changes_before_starting() {
    let cockpit = Cockpit::with_codex();
    let map = || fs::read(cockpit.path("state/chats.json")).unwrap();
    let before = map();
    assert_eq!(cockpit.review(ID).await.status(), StatusCode::BAD_REQUEST);
    cockpit.git_in_app(&["init", "-q"]);
    assert_eq!(cockpit.review(ID).await.status(), StatusCode::BAD_REQUEST);
    fs::write(cockpit.path("Developer/app/new"), "new").unwrap();
    let other = session_ids().next().unwrap();
    assert_eq!(
        cockpit.review(&other).await.status(),
        StatusCode::BAD_REQUEST
    );
    cockpit.write_chat("my_app", &other);
    assert_eq!(
        cockpit.review(&other).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(before, map());
    assert!(!cockpit.path("fake/starts").exists());
    fs::create_dir_all(cockpit.path("fake")).unwrap();
    fs::write(cockpit.path("fake/refuse-review"), "").unwrap();
    let rejected = cockpit.review(ID).await;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    assert!(
        rejected
            .text()
            .await
            .unwrap()
            .contains("Review unavailable")
    );
}

#[tokio::test]
async fn codex_review_replays_and_can_be_stopped() {
    let cockpit = Cockpit::with_codex();
    cockpit.git_in_app(&["init", "-q"]);
    fs::write(cockpit.path("Developer/app/new"), "new").unwrap();
    fs::create_dir_all(cockpit.path("fake")).unwrap();
    fs::write(cockpit.path("fake/hold-review"), "").unwrap();
    let new: NewSession = cockpit
        .review(ID)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut ws = cockpit.chat(&new.session_id).await;
    let frames = until(&mut ws, |e| matches!(e, ChatEvent::TextDelta { .. })).await;
    assert_eq!(text_of(&frames), "Review finding");
    assert!(cockpit.history(&new.session_id).await.items.is_empty());
    let mut late = cockpit.chat(&new.session_id).await;
    send(&mut ws, json!({"type":"abort"})).await;
    let replay = whole_run(&mut late).await;
    assert_eq!(text_of(&replay), "Review finding");
    assert_eq!(done(&replay), (false, true));
}

#[tokio::test]
async fn codex_review_is_unavailable_without_codex() {
    let cockpit = Cockpit::start();
    cockpit.git_in_app(&["init", "-q"]);
    fs::write(cockpit.path("Developer/app/new"), "new").unwrap();
    assert_eq!(cockpit.review(ID).await.status(), StatusCode::BAD_REQUEST);
    assert!(!cockpit.path("args").exists());
}

impl Cockpit {
    async fn markdown(&self, id: &str, options: &str) -> String {
        let res = self
            .get(&format!("/api/sessions/{id}/markdown?folder=app{options}"))
            .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(
            res.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/markdown")
        );
        res.text().await.unwrap()
    }
}

#[tokio::test]
async fn claude_markdown_includes_older_pages_and_fences_output() {
    let cockpit = Cockpit::start();
    let mut lines: Vec<_> = (0..140)
        .map(|i| cockpit.user("app", &format!("Prompt {i}.")))
        .collect();
    lines.extend([
        json!({"type":"assistant","message":{"content":[
            {"type":"tool_use","name":"Bash","id":"b","input":{"command":"echo sample"}}]}}),
        json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"b","content":"sample\n````\nend"}]}}),
    ]);
    cockpit.write_transcript("app", ID, &lines);
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "What **next**?").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    let plain = cockpit.markdown(ID, "").await;
    assert_eq!(plain.matches("Prompt ").count(), 140);
    assert!(plain.find("Prompt 0.").unwrap() < plain.find("Prompt 139.").unwrap());
    assert!(plain.contains("What **next**?") && plain.contains("Hello there"));
    assert!(!plain.contains("sample"));
    let full = cockpit.markdown(ID, "&commands=true").await;
    assert!(full.contains("```sh\necho sample\n```"));
    assert!(full.contains("`````text\nsample\n````\nend\n`````"));
}

#[tokio::test]
async fn codex_markdown_follows_the_cursor_and_respects_the_folder() {
    let cockpit = Cockpit::with_codex();
    let id = cockpit.external_chat().await.session_id;
    let plain = cockpit.markdown(&id, "&commands=false").await;
    assert!(plain.find("Earlier").unwrap() < plain.find("Later").unwrap());
    assert_eq!(plain.matches("Done").count(), 1);
    assert!(!plain.contains("pwd") && !plain.contains("folder"));
    let full = cockpit.markdown(&id, "&commands=true").await;
    assert!(full.contains("```sh\npwd\n```"));
    assert!(full.contains("```text\nfolder\n```"));
    assert!(full.find("pwd").unwrap() < full.find("Done").unwrap());
    let path = format!("/api/sessions/{id}/markdown?folder=my_app");
    assert!(cockpit.get(&path).await.status().is_client_error());
}

#[tokio::test]
async fn codex_fast_is_checked_against_the_selected_model() {
    let cockpit = Cockpit::with_codex();
    let models: Vec<protocol::CodexModel> = cockpit.json("/api/codex/models").await;
    assert!(!models[0].fast);
    assert!(models[1].fast);
    let (_, mut ws) = cockpit.codex_chat().await;
    for (model, fast, error) in [
        ("small", true, true),
        ("large", true, false),
        ("large", false, false),
    ] {
        let text = if fast { "fast turn" } else { "standard turn" };
        send(&mut ws,json!({"type":"prompt","folder":"app","text":text,"options":{"model":model,"fast":fast}})).await;
        assert_eq!(done(&whole_run(&mut ws).await), (error, false));
    }
}

impl Cockpit {
    async fn library_request(&self, id: &str, action: &str, value: Value) -> reqwest::Response {
        let method = if action == "mark" {
            Method::PUT
        } else {
            Method::POST
        };
        self.http
            .request(method, self.url(&format!("/api/sessions/{id}/{action}")))
            .bearer_auth(TOKEN)
            .json(&value)
            .send()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn library_finds_older_messages_and_archives_without_moving_claude() {
    let cockpit = Cockpit::start();
    let mut items = vec![cockpit.user("app", "Needle in original")];
    items.extend((0..405).map(|_| cockpit.user("app", "later")));
    let path = cockpit.write_transcript("app", ID, &items);
    let before = fs::read(&path).unwrap();
    let first: protocol::ChatHits = cockpit
        .library_request(ID, "find", json!({"text":"needle"}))
        .await
        .json()
        .await
        .unwrap();
    assert!(first.hits.is_empty() && first.before.is_some());
    let earlier: protocol::ChatHits = cockpit
        .library_request(ID, "find", json!({"text":"needle","before":first.before}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(earlier.hits[0].item, "0:0");
    for action in ["pin", "archive", "restore", "unpin"] {
        assert_eq!(
            cockpit
                .library_request(ID, "mark", json!(action))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        let chats: Vec<SessionSummary> = cockpit.json("/api/folders/app/sessions").await;
        if action == "archive" {
            assert!(chats.is_empty());
            let archived: Vec<SessionSummary> = cockpit
                .json("/api/folders/app/library?agent=claude&archived=true")
                .await;
            assert_eq!(archived[0].session_id, ID);
        } else {
            assert_eq!(chats[0].pinned, action != "unpin");
        }
    }
    assert_eq!(fs::read(path).unwrap(), before);
}

#[tokio::test]
async fn library_codex_find_archive_restore_and_fork() {
    let cockpit = Cockpit::with_codex();
    let id = cockpit.external_chat().await.session_id;
    let result: protocol::ChatHits = cockpit
        .library_request(&id, "find", json!({"text":"DONE"}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(result.hits[0].excerpt, "Done");
    let before = cockpit.history(&id).await;
    let fork: NewSession = cockpit
        .library_request(
            &id,
            "fork",
            json!({"folder":"app","title":"Sample","item":result.hits[0].item}),
        )
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(fork.session_id, id);
    assert_eq!(cockpit.history(&fork.session_id).await.items, before.items);
    assert_eq!(
        read_trimmed(&cockpit.path("fake/fork-name")),
        "Fork of Sample"
    );
    assert_eq!(cockpit.history(&id).await, before);
    assert_eq!(
        cockpit
            .library_request(&id, "mark", json!("archive"))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    let archived: Vec<SessionSummary> = cockpit
        .json("/api/folders/app/library?agent=codex&archived=true")
        .await;
    assert_eq!(archived[0].session_id, id);
    assert_eq!(
        cockpit
            .library_request(&id, "mark", json!("restore"))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(!cockpit.path("fake/archived").exists());
}

#[tokio::test]
async fn library_claude_forks_through_a_reply_without_touching_the_original() {
    let cockpit = Cockpit::start();
    let reply = json!({"type":"assistant","uuid":session_ids().next().unwrap(),"message":{"model":"claude-test-1","content":[{"type":"text","text":"ok"}]}});
    let path = cockpit.write_transcript(
        "app",
        ID,
        &[
            cockpit.user("app", "Earlier"),
            reply,
            cockpit.user("app", "Later"),
        ],
    );
    let before = fs::read(&path).unwrap();
    let history = cockpit.history(ID).await;
    let fork: NewSession = cockpit
        .library_request(
            ID,
            "fork",
            json!({"folder":"app","title":"Sample","item":history.items[1].id}),
        )
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(fork.session_id, ID);
    assert_eq!(cockpit.history(&fork.session_id).await.items.len(), 2);
    assert_eq!(fs::read(path).unwrap(), before);
    let chats: Vec<SessionSummary> = cockpit.json("/api/folders/app/sessions").await;
    assert!(
        chats
            .iter()
            .any(|chat| chat.session_id == fork.session_id && chat.title == "Fork of Sample")
    );
}

#[tokio::test]
async fn rewind_requires_preview_and_undo_never_clobbers_follow_up_edits() {
    let cockpit = Cockpit::start();
    cockpit.git_in_app(&["init", "-q"]);
    let path = cockpit.path("Developer/app/file.txt");
    for name in [
        "file.txt",
        ".env",
        "credentials.json",
        "ignored.txt",
        "later-link",
    ] {
        fs::write(cockpit.path(&format!("Developer/app/{name}")), "old").unwrap();
    }
    fs::write(cockpit.path("Developer/app/.gitignore"), "ignored.txt\n").unwrap();
    fs::hard_link(
        cockpit.path("Developer/app/.env"),
        cockpit.path("Developer/app/hardlink"),
    )
    .unwrap();
    cockpit.git_in_app(&["add", "--force", "."]);
    let reply = json!({"type":"assistant","uuid":session_ids().next().unwrap(),"message":{"model":"claude-test-1","content":[{"type":"text","text":"ok"}]}});
    let mut records = vec![cockpit.user("app", "First"), reply];
    cockpit.write_transcript("app", ID, &records);
    let res = cockpit
        .library_request(ID, "rewind", json!({"folder":"app","action":"save"}))
        .await;
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "{}",
        res.text().await.unwrap()
    );
    let saved: protocol::Rewind = res.json().await.unwrap();
    assert_eq!(saved.files, vec!["file.txt", "later-link"]);
    let mut saves = fs::read_dir(cockpit.path("state/checkpoints")).unwrap();
    let file = saves.next().unwrap().unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert!(saves.next().is_none());
    for name in [
        "file.txt",
        ".env",
        "credentials.json",
        "ignored.txt",
        "untracked",
    ] {
        fs::write(cockpit.path(&format!("Developer/app/{name}")), "new").unwrap();
    }
    let link = cockpit.path("Developer/app/later-link");
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(cockpit.path("Developer/app/.env"), link).unwrap();
    records.push(cockpit.user("app", "Second"));
    cockpit.write_transcript("app", ID, &records);
    let history = cockpit.history(ID).await;
    let item = &history.items[2].id;
    let preview: protocol::Rewind = cockpit
        .library_request(
            ID,
            "rewind",
            json!({"folder":"app","action":"preview","item":item}),
        )
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(preview.files, vec!["file.txt"]);
    assert_eq!(preview.count, 1);
    let apply = json!({"folder":"app","action":"both","item":item,"token":preview.token});
    assert_eq!(
        cockpit
            .library_request(
                ID,
                "rewind",
                json!({"folder":"app","action":"files","item":item})
            )
            .await
            .status(),
        StatusCode::CONFLICT
    );
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(cockpit.path("Developer/app/.env"), &path).unwrap();
    assert_eq!(
        cockpit
            .library_request(ID, "rewind", apply.clone())
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(read_trimmed(&path), "new");
    fs::remove_file(&path).unwrap();
    fs::write(&path, "another edit").unwrap();
    assert_eq!(
        cockpit
            .library_request(ID, "rewind", apply.clone())
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(read_trimmed(&path), "another edit");
    fs::write(&path, "new").unwrap();
    let res = cockpit.library_request(ID, "rewind", apply).await;
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "{}",
        res.text().await.unwrap()
    );
    let changed: protocol::Rewind = res.json().await.unwrap();
    assert_ne!(changed.session.unwrap(), ID);
    assert_eq!(cockpit.history(ID).await, history);
    assert_eq!(read_trimmed(&path), "old");
    for name in [".env", "credentials.json", "ignored.txt", "untracked"] {
        assert_eq!(
            read_trimmed(&cockpit.path(&format!("Developer/app/{name}"))),
            "new"
        );
    }
    let undo = json!({"folder":"app","action":"undo","token":changed.token});
    fs::write(&path, "another edit").unwrap();
    assert_eq!(
        cockpit
            .library_request(ID, "rewind", undo.clone())
            .await
            .status(),
        StatusCode::CONFLICT
    );
    fs::write(&path, "old").unwrap();
    assert_eq!(
        cockpit.library_request(ID, "rewind", undo).await.status(),
        StatusCode::OK
    );
    assert_eq!(read_trimmed(&path), "new");
}

#[tokio::test]
async fn rewind_codex_first_prompt_keeps_original_and_opens_empty_chat() {
    let cockpit = Cockpit::with_codex();
    let id = cockpit.external_chat().await.session_id;
    let history = cockpit.history(&id).await;
    let item = &history.items[0].id;
    let preview: protocol::Rewind = cockpit
        .library_request(
            &id,
            "rewind",
            json!({"folder":"app","action":"preview","item":item}),
        )
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(preview.files.is_empty());
    let changed: protocol::Rewind = cockpit
        .library_request(
            &id,
            "rewind",
            json!({"folder":"app","action":"chat","item":item,"token":preview.token}),
        )
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(changed.session.as_ref().unwrap(), &id);
    assert_eq!(cockpit.history(&id).await, history);
}

#[tokio::test]
async fn an_update_is_built_at_once_and_installed_when_nothing_runs() {
    let cockpit = Cockpit::start();
    let repo = cockpit.path("repo");
    let copy = cockpit.path("copy");
    fs::create_dir_all(repo.join("deploy")).unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=a", "-c", "user.email=a@example.com"])
            .args(args)
            .current_dir(dir)
            .env("HOME", cockpit.home.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let installer = "#!/bin/bash\necho \"$*\" >> \"$HOME/calls\"\n";
    fs::write(repo.join("deploy/install.sh"), installer).unwrap();
    git(&repo, &["init", "-qb", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "Old one"]);
    let old = git(&repo, &["rev-parse", "HEAD"]);
    let place = copy.to_str().unwrap();
    git(&repo, &["worktree", "add", "-q", "--detach", place]);
    // No file of the page or the documentation, so the daemon has to be replaced.
    fs::write(repo.join("Cargo.lock"), "new").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "New button"]);
    let new = git(&repo, &["rev-parse", "HEAD"]);

    let status = || cockpit.json::<UpdateStatus>("/api/update");
    assert_eq!(status().await, UpdateStatus::default());
    let prefix = cockpit.path("prefix");
    let source = format!("{place}\n{old}\n{}\n", prefix.display());
    fs::write(cockpit.path("state/source"), source).unwrap();
    let before = status().await;
    assert_eq!(before.installed.unwrap().subject, "Old one");
    assert_eq!(
        (before.count, &before.changes[..]),
        (1, &["New button".to_owned()][..])
    );

    let set = async |on: bool| {
        let request = cockpit.http.put(cockpit.url("/api/update"));
        let request = request.bearer_auth(TOKEN).json(&json!({"on": on}));
        request.send().await.unwrap().status()
    };
    let until = async |step: UpdateStep| {
        let start = Instant::now();
        loop {
            let now = status().await;
            if now.step == step {
                return now;
            }
            assert!(start.elapsed() < PATIENCE, "still {now:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    // Somebody's work in the checkout is left alone.
    fs::write(copy.join("deploy/install.sh"), "mine").unwrap();
    assert_eq!(set(true).await, StatusCode::OK);
    let refused = until(UpdateStep::Idle).await;
    assert!(refused.problem.unwrap().contains("not committed"));
    assert_eq!(git(&copy, &["rev-parse", "HEAD"]), old);
    git(&copy, &["checkout", "-q", "deploy/install.sh"]);

    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    let calls = || fs::read_to_string(cockpit.path("calls")).unwrap_or_default();
    let build = format!("--build-only --prefix {}\n", prefix.display());
    let install = format!("--built --prefix {}\n", prefix.display());
    assert_eq!(set(true).await, StatusCode::OK);
    let waiting = until(UpdateStep::Waiting).await;
    assert_eq!(waiting.running.len(), 1, "{waiting:?}");
    assert_eq!(calls(), build);
    assert_eq!(
        set(true).await,
        StatusCode::BAD_REQUEST,
        "only one at a time"
    );
    assert_eq!(set(false).await, StatusCode::OK);
    assert_eq!(status().await.step, UpdateStep::Idle);

    assert_eq!(set(true).await, StatusCode::OK);
    until(UpdateStep::Waiting).await;
    fs::write(cockpit.path("go"), "").unwrap();
    eventually(|| calls() == format!("{build}{build}{install}")).await;
    assert_eq!(status().await.step, UpdateStep::Installing);
    assert_eq!(git(&copy, &["rev-parse", "HEAD"]), new);
}
