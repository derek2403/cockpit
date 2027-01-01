//! Notifications about commands in terminals, with a real shell that runs `sleep`.

use super::*;

type Terminal =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A command counts as long after this, so that the tests need not wait for half a minute.
const LONG: Duration = Duration::from_millis(1000);
/// Enough for the daemon to look at the terminal after its last output, and to send.
const SETTLED: Duration = Duration::from_millis(1500);

impl Cockpit {
    /// A terminal in `app` at its prompt, which no page has said that it shows.
    async fn terminal(&self) -> Terminal {
        let path = format!(
            "ws://{}/ws/terminal?folder=app&cols=80&rows=24",
            self.address
        );
        let mut request = path.into_client_request().unwrap();
        let protocols = format!("{WS_PROTOCOL}, bearer.{}", self.token);
        let headers = request.headers_mut();
        headers.insert("sec-websocket-protocol", protocols.parse().unwrap());
        let (mut ws, _) = connect_async(request).await.unwrap();
        printed(&mut ws, "ready> ").await;
        ws
    }

    async fn noted(&self) -> Vec<Value> {
        let (status, body) = self.call(Method::GET, "/api/journal", Value::Null).await;
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    }
}

/// Reads what the terminal prints until this is in it.
async fn printed(ws: &mut Terminal, wanted: &str) {
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains(wanted) {
        let message = timeout(PATIENCE, ws.next()).await.unwrap().unwrap();
        if let Message::Binary(bytes) = message.unwrap() {
            seen.extend_from_slice(&bytes);
        }
    }
}

/// Runs a command and waits until the shell is back.
async fn run(ws: &mut Terminal, command: &str) {
    // Its echo does not have the sum.
    let line = format!("{command}; echo back$((1+1))\r");
    ws.send(Message::binary(line.into_bytes())).await.unwrap();
    printed(ws, "back2").await;
}

async fn watching(ws: &mut Terminal, on: bool) {
    let text = json!({"type": "watching", "on": on}).to_string();
    ws.send(Message::text(text)).await.unwrap();
}

#[tokio::test]
async fn a_long_command_that_nobody_sees_end_is_told_once() {
    let home = prepare();
    fs::write(home.path().join(".zshrc"), "PS1='ready> '\n").unwrap();
    let (service, mut pushes) = service().await;
    let long = |config: &mut Config| config.terminal_notice_after = LONG;
    let cockpit = Cockpit::start_with(home.path(), TOKEN, true, long).await;
    let browser = Browser::new();
    let device = browser.subscription(&format!("{service}/done"));
    cockpit.subscribe(device).await;
    let quiet = async |pushes: &mut tokio::sync::mpsc::UnboundedReceiver<crate::support::Push>| {
        assert!(timeout(SETTLED, pushes.recv()).await.is_err());
    };
    let mut ws = cockpit.terminal().await;

    // Too short to be worth it, and a shell is no command that comes to an end.
    run(&mut ws, "sleep 0.1").await;
    run(&mut ws, "sh -c 'sleep 1.3; true'").await;
    quiet(&mut pushes).await;
    // A page shows the terminal, so somebody sees it end.
    watching(&mut ws, true).await;
    run(&mut ws, "sleep 1.3").await;
    quiet(&mut pushes).await;
    assert!(cockpit.noted().await.is_empty());

    // It shows something else now.
    watching(&mut ws, false).await;
    run(&mut ws, "sleep 1.3").await;
    let (_, _, body) = timeout(PATIENCE, pushes.recv()).await.unwrap().unwrap();
    let note = browser.open(&body);
    assert_eq!(note["title"], "sleep finished");
    assert_eq!(note["body"], "app \u{b7} 1 s");
    assert_eq!(
        (&note["folder"], &note["terminal"]),
        (&json!("app"), &json!(1))
    );
    // It says nothing of success, and names no chat.
    assert!(note.get("session_id").is_none());
    quiet(&mut pushes).await;
    let noted = cockpit.noted().await;
    assert_eq!(noted.len(), 1);
    assert_eq!(
        (&noted[0]["kind"], &noted[0]["program"], &noted[0]["folder"]),
        (&json!("terminal"), &json!("sleep"), &json!("app"))
    );
    assert!((1000..5000).contains(&noted[0]["duration_ms"].as_u64().unwrap()));

    // Turned off, it is still noted for whoever comes back.
    let path = "/api/journal/notices";
    let (status, body) = cockpit.call(Method::GET, path, Value::Null).await;
    assert_eq!((status, body.as_str()), (200, r#"{"terminal":true}"#));
    let off = json!({"terminal": false});
    let (status, _) = cockpit.call(Method::PUT, path, off.clone()).await;
    assert_eq!(status, 200);
    run(&mut ws, "sleep 1.3").await;
    quiet(&mut pushes).await;
    assert_eq!(cockpit.noted().await.len(), 2);
    let (status, _) = cockpit
        .call(Method::PUT, path, json!({"terminal": "x"}))
        .await;
    assert!((400..500).contains(&status));
    drop(ws);
    cockpit.daemon.shutdown().await;

    // The choice is kept, and a page that has gone does not watch.
    let cockpit = Cockpit::start_with(home.path(), TOKEN, true, long).await;
    let (_, body) = cockpit.call(Method::GET, path, Value::Null).await;
    assert_eq!(body, off.to_string());
    let (status, _) = cockpit
        .call(Method::PUT, path, json!({"terminal": true}))
        .await;
    assert_eq!(status, 200);
    let other = Browser::new();
    let device = other.subscription(&format!("{service}/again"));
    cockpit.subscribe(device).await;
    let mut ws = cockpit.terminal().await;
    watching(&mut ws, true).await;
    ws.send(Message::binary(&b"sleep 1.3\r"[..])).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(ws);
    // Both devices are told.
    let mut bodies = Vec::new();
    for _ in 0..2 {
        let (uri, _, body) = timeout(PATIENCE, pushes.recv()).await.unwrap().unwrap();
        bodies.push((uri.path().to_owned(), body));
    }
    bodies.sort();
    let paths = (bodies[0].0.as_str(), bodies[1].0.as_str());
    assert_eq!(paths, ("/again", "/done"));
    assert_eq!(other.open(&bodies[0].1)["title"], "sleep finished");
    cockpit.daemon.shutdown().await;
}

#[tokio::test]
async fn a_loop_that_goes_on_by_itself_is_told_once() {
    let home = prepare();
    fs::write(home.path().join(".zshrc"), "PS1='ready> '\n").unwrap();
    let (service, mut pushes) = service().await;
    let long = |config: &mut Config| config.terminal_notice_after = LONG;
    let cockpit = Cockpit::start_with(home.path(), TOKEN, true, long).await;
    let browser = Browser::new();
    let device = browser.subscription(&format!("{service}/done"));
    cockpit.subscribe(device).await;
    let mut ws = cockpit.terminal().await;

    // In between the shell has the terminal to itself for a while.
    let again = "repeat 3; do echo on; sleep 1.3; echo off; read -t 1; done";
    run(&mut ws, again).await;
    timeout(PATIENCE, pushes.recv()).await.unwrap().unwrap();
    assert!(timeout(SETTLED, pushes.recv()).await.is_err());
    assert_eq!(cockpit.noted().await.len(), 1);

    // What is typed next counts again.
    run(&mut ws, "sleep 1.3").await;
    timeout(PATIENCE, pushes.recv()).await.unwrap().unwrap();
    assert!(timeout(SETTLED, pushes.recv()).await.is_err());
    cockpit.daemon.shutdown().await;
}
