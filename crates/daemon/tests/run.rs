//! Saved commands in temporary projects, through the real binary.

use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use futures_util::StreamExt;
use protocol::{FixPrompt, RunPage, RunResult, TerminalEvent, TerminalInfo, WS_PROTOCOL};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

const TOKEN: &str = "0123456789abcdef-test-token-0123456789";
const PATIENCE: Duration = Duration::from_secs(15);

struct Cockpit {
    process: Child,
    address: String,
    home: TempDir,
}

impl Drop for Cockpit {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn spawn(home: &Path) -> (Child, String) {
    let mut process = Command::new(env!("CARGO_BIN_EXE_cockpit"))
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("WATCH_ROOT", home.join("Developer"))
        .env("CLAUDE_DIR", home.join("cc"))
        .env(
            "CLAUDE_BIN",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-claude.sh"),
        )
        .env("TAILSCALE_BIN", "/nonexistent/tailscale")
        .env("COCKPIT_STATE_DIR", home.join("state"))
        // Its folder is read only, which would keep the temporary one from going away.
        .env("COCKPIT_COMMIT_CHECK", "off")
        // What nobody looks at would end at once, if it were a plain shell.
        .env("COCKPIT_TERMINAL_KEEP_MINUTES", "0")
        .env("UI_DIR", home.join("ui"))
        .env("BIND_ADDR", "127.0.0.1:0")
        .env("AGENT_AUTH_TOKEN", TOKEN)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = BufReader::new(process.stderr.take().unwrap()).lines();
    let address = log
        .by_ref()
        .map_while(Result::ok)
        .find_map(|line| Some(line.split_once("listening on http://")?.1.to_owned()))
        .expect("the daemon did not start");
    std::thread::spawn(move || log.map_while(Result::ok).for_each(drop));
    (process, address)
}

impl Cockpit {
    fn start() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap().join("Developer");
        for folder in ["app/src", "app/sub", "unsafe"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        for folder in ["cc", "state", "ui"] {
            fs::create_dir_all(home.path().join(folder)).unwrap();
        }
        fs::write(root.join("app/src/a.c"), "int x\n").unwrap();
        fs::write(root.join("app/Makefile"), "test:\n\techo hi\n").unwrap();
        let open = ["app", "unsafe"].map(|f| json!({"name":f,"path":root.join(f),"open":true}));
        let state = json!({ "folders": open }).to_string();
        fs::write(home.path().join("state/folders.json"), state).unwrap();
        let trusted = json!({ "folders": [root.join("app")] }).to_string();
        fs::write(home.path().join("state/trusted.json"), trusted).unwrap();
        fs::write(home.path().join(".zshrc"), "alias greet='echo hello'\n").unwrap();
        let (process, address) = spawn(home.path());
        Self {
            process,
            address,
            home,
        }
    }

    fn app(&self) -> PathBuf {
        self.home
            .path()
            .canonicalize()
            .unwrap()
            .join("Developer/app")
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let url = format!("http://{}/api/{path}", self.address);
        let mut request = reqwest::Client::new()
            .request(method, url)
            .bearer_auth(TOKEN);
        if !body.is_null() {
            request = request.json(&body);
        }
        let answer = request.send().await.unwrap();
        (answer.status(), answer.json().await.unwrap_or_default())
    }

    async fn page(&self) -> RunPage {
        let (status, page) = self.call(Method::GET, "folders/app/run", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        serde_json::from_value(page).unwrap()
    }

    /// Replaces the list, with new ids.
    async fn save(&self, commands: &[(&str, &str)]) -> RunPage {
        let revision = self.page().await.revision;
        let commands: Vec<_> = commands
            .iter()
            .map(|(name, command)| json!({"id":0,"name":name,"command":command}))
            .collect();
        let body = json!({"revision":revision,"commands":commands});
        let (status, page) = self.call(Method::PUT, "folders/app/run", body).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        serde_json::from_value(page).unwrap()
    }

    async fn act(&self, what: &str, id: u64) -> (StatusCode, Value) {
        let body = json!({"type":what,"id":id});
        self.call(Method::POST, "folders/app/run", body).await
    }

    async fn wait(&self, id: u64, until: impl Fn(&RunResult, &RunPage) -> bool) -> RunPage {
        let start = Instant::now();
        loop {
            let page = self.page().await;
            let last = page.commands.iter().find(|c| c.command.id == id);
            if last
                .unwrap()
                .last
                .as_ref()
                .is_some_and(|last| until(last, &page))
            {
                return page;
            }
            assert!(start.elapsed() < PATIENCE, "{page:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn run(&self, id: u64) -> RunPage {
        let (status, answer) = self.act("start", id).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        self.wait(id, |last, _| last.ended_ms.is_some()).await
    }

    /// Everything that a terminal shows, and its last message.
    async fn output(&self, id: &str) -> (String, TerminalEvent) {
        let mut request = format!("ws://{}/ws/terminal?id={id}", self.address)
            .into_client_request()
            .unwrap();
        let protocols = format!("{WS_PROTOCOL}, bearer.{TOKEN}").parse().unwrap();
        request
            .headers_mut()
            .insert("sec-websocket-protocol", protocols);
        let (mut socket, _) = connect_async(request).await.unwrap();
        let mut shown = Vec::new();
        loop {
            match socket.next().await.unwrap().unwrap() {
                Message::Binary(bytes) => shown.extend_from_slice(&bytes),
                Message::Text(text) => match serde_json::from_str(&text).unwrap() {
                    TerminalEvent::Attached { .. } => {}
                    event => return (String::from_utf8_lossy(&shown).into_owned(), event),
                },
                _ => {}
            }
        }
    }
}

fn last(page: &RunPage, at: usize) -> RunResult {
    page.commands[at].last.clone().unwrap()
}

fn is_alive(pid: &str) -> bool {
    let kill = Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status();
    kill.unwrap().success()
}

#[tokio::test]
async fn commands_run_and_their_problems_are_read() {
    let cockpit = Cockpit::start();
    let page = cockpit.page().await;
    assert!(page.commands.is_empty());
    assert_eq!(page.suggestions[0].command, "make test");

    let fails = "greet; pwd; printf 'src/a.c:1:6: \\033[31merror:\\033[0m no semicolon\\nAPI_KEY=abc\\n'; exit 3";
    let page = cockpit
        .save(&[("Fails", fails), ("Works", "make test")])
        .await;
    assert!(page.suggestions.is_empty(), "it is saved now");
    let (fails, works) = (page.commands[0].command.id, page.commands[1].command.id);

    let page = cockpit.run(fails).await;
    let result = last(&page, 0);
    assert_eq!((result.exit, result.stopped), (Some(3), false));
    assert_eq!(page.problems.len(), 1);
    let problem = &page.problems[0];
    assert_eq!(
        (problem.path.as_str(), problem.line, problem.column),
        ("src/a.c", Some(1), Some(6))
    );
    assert_eq!(
        problem.file.as_deref(),
        cockpit.app().join("src/a.c").to_str()
    );

    // The output can be looked at again and again, and takes nobody's place.
    for _ in 0..2 {
        let (shown, event) = cockpit.output(result.terminal.as_deref().unwrap()).await;
        assert!(shown.contains("hello") && shown.contains(cockpit.app().to_str().unwrap()));
        assert_eq!(event, TerminalEvent::Exit { code: Some(3) });
    }
    let (_, list) = cockpit.call(Method::GET, "terminals", Value::Null).await;
    assert_eq!(list, json!([]));

    let fix = async |body: Value| {
        let (status, answer) = cockpit
            .call(Method::POST, "folders/app/run/fix", body)
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        serde_json::from_value::<FixPrompt>(answer).unwrap().text
    };
    let text = fix(json!({"type":"command","id":fails})).await;
    assert!(
        text.contains("exit code 3") && text.contains("error: no semicolon"),
        "{text}"
    );
    assert!(!text.contains("abc") && !text.contains('\x1b'), "{text}");
    let one = fix(json!({"type":"problem","command":fails,"id":0})).await;
    let all = fix(json!({"type":"problems"})).await;
    for text in [one, all] {
        assert!(text.contains("src/a.c:1:6: error: no semicolon"), "{text}");
    }

    assert_eq!(last(&cockpit.run(works).await, 1).exit, Some(0));
    // A new run replaces what the one before has found, and its output.
    fs::remove_file(cockpit.app().join("src/a.c")).unwrap();
    let page = cockpit.run(fails).await;
    assert_eq!(page.problems.len(), 1);
    assert_eq!(page.problems[0].file, None);
    let (_, event) = cockpit.output(result.terminal.as_deref().unwrap()).await;
    assert_eq!(event, TerminalEvent::Unknown);
}

#[tokio::test]
async fn a_command_goes_on_until_it_is_stopped_with_all_it_started() {
    let cockpit = Cockpit::start();
    let script = "echo http://localhost:4321/; (trap '' HUP; sh -c 'echo $$ > child; exec sleep 60'); echo end";
    let page = cockpit.save(&[("Server", script), ("Quick", "true")]).await;
    let (server, quick) = (page.commands[0].command.id, page.commands[1].command.id);
    assert_eq!(cockpit.act("start", server).await.0, StatusCode::OK);
    assert_eq!(
        cockpit.act("start", server).await.0,
        StatusCode::BAD_REQUEST
    );
    // Nobody looks at it, and still it goes on.
    let page = cockpit
        .wait(server, |last, _| last.port == Some(4321))
        .await;
    assert_eq!(last(&page, 0).ended_ms, None);
    let (_, list) = cockpit.call(Method::GET, "terminals", Value::Null).await;
    let list: Vec<TerminalInfo> = serde_json::from_value(list).unwrap();
    assert_eq!(list[0].command.as_deref(), Some("Server"));
    assert_eq!(Some(&list[0].id), last(&page, 0).terminal.as_ref());

    let child = fs::read_to_string(cockpit.app().join("child")).unwrap();
    assert!(is_alive(child.trim()));
    assert_eq!(cockpit.act("stop", server).await.0, StatusCode::OK);
    let page = cockpit
        .wait(server, |last, _| last.ended_ms.is_some())
        .await;
    let result = last(&page, 0);
    assert!(result.stopped && !is_alive(child.trim()));
    // What it has printed is still there.
    let (shown, _) = cockpit.output(result.terminal.as_deref().unwrap()).await;
    assert!(shown.contains("localhost:4321"));

    // Closing its terminal ends it as well, and so does deleting the command.
    cockpit.act("start", server).await;
    let page = cockpit.wait(server, |last, _| last.port.is_some()).await;
    let id = last(&page, 0).terminal.unwrap();
    cockpit
        .call(Method::DELETE, &format!("terminals/{id}"), Value::Null)
        .await;
    let page = cockpit
        .wait(server, |last, _| last.ended_ms.is_some())
        .await;
    assert_eq!(
        (last(&page, 0).stopped, last(&page, 0).terminal),
        (true, None)
    );
    cockpit.act("start", server).await;
    let page = cockpit.wait(server, |last, _| last.port.is_some()).await;
    let child = fs::read_to_string(cockpit.app().join("child")).unwrap();
    let body = json!({"revision":page.revision,"commands":[page.commands[1].command]});
    assert_eq!(
        cockpit.call(Method::PUT, "folders/app/run", body).await.0,
        StatusCode::OK
    );
    let start = Instant::now();
    while is_alive(child.trim()) {
        assert!(start.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(last(&cockpit.run(quick).await, 0).exit, Some(0));
}

#[tokio::test]
async fn commands_need_an_open_and_trusted_folder_and_the_token() {
    let cockpit = Cockpit::start();
    let start = json!({"type":"start","id":1});
    for (folder, wanted) in [
        ("unsafe", StatusCode::FORBIDDEN),
        ("nope", StatusCode::NOT_FOUND),
    ] {
        let path = format!("folders/{folder}/run");
        let put = json!({"revision":0,"commands":[{"id":0,"name":"","command":"ls"}]});
        for (method, body) in [
            (Method::GET, Value::Null),
            (Method::PUT, put),
            (Method::POST, start.clone()),
        ] {
            assert_eq!(
                cockpit.call(method, &path, body).await.0,
                wanted,
                "{folder}"
            );
        }
        let fix = json!({"type":"problems"});
        assert_eq!(
            cockpit
                .call(Method::POST, &format!("{path}/fix"), fix)
                .await
                .0,
            wanted
        );
    }
    assert_eq!(cockpit.act("start", 1).await.0, StatusCode::NOT_FOUND);
    let url = format!("http://{}/api/folders/app/run", cockpit.address);
    let answer = reqwest::Client::new()
        .post(url)
        .json(&start)
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_list_and_the_results_survive_a_restart() {
    let mut cockpit = Cockpit::start();
    let page = cockpit
        .save(&[("One", "exit 2"), ("Long", "sleep 60")])
        .await;
    cockpit.run(page.commands[0].command.id).await;
    cockpit.act("start", page.commands[1].command.id).await;
    let stale = json!({"revision":0,"commands":[]});
    let (status, _) = cockpit.call(Method::PUT, "folders/app/run", stale).await;
    assert_eq!(status, StatusCode::CONFLICT);

    cockpit.process.kill().unwrap();
    cockpit.process.wait().unwrap();
    (cockpit.process, cockpit.address) = spawn(cockpit.home.path());
    let page = cockpit.page().await;
    assert_eq!(
        (last(&page, 0).exit, last(&page, 0).terminal),
        (Some(2), None)
    );
    assert!(last(&page, 1).stopped && last(&page, 1).ended_ms.is_some());
    let body = json!({"type":"command","id":page.commands[0].command.id});
    let (_, answer) = cockpit
        .call(Method::POST, "folders/app/run/fix", body)
        .await;
    assert!(answer["text"].as_str().unwrap().contains("run it again"));
}

#[tokio::test]
async fn stopping_lets_a_command_clean_up_as_ctrl_c_does() {
    let cockpit = Cockpit::start();
    let script = "sh -c 'trap \"echo yes > cleaned; exit\" INT; echo http://localhost:4322/; while :; do sleep 0.1; done'";
    let page = cockpit.save(&[("Server", script)]).await;
    let id = page.commands[0].command.id;
    cockpit.act("start", id).await;
    cockpit.wait(id, |last, _| last.port.is_some()).await;
    cockpit.act("stop", id).await;
    let page = cockpit.wait(id, |last, _| last.ended_ms.is_some()).await;
    assert!(last(&page, 0).stopped);
    assert!(cockpit.app().join("cleaned").exists());
}
