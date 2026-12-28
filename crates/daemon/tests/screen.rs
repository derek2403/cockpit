//! The way to the screen of the Mac, with a listener in place of Screen Sharing.

use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use protocol::{SCREEN_BUSY, SCREEN_OFF, ScreenStatus, WS_PROTOCOL};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{self, Message, client::IntoClientRequest},
};

const TOKEN: &str = "0123456789abcdef-test-token-0123456789";
const PATIENCE: Duration = Duration::from_secs(10);
const GREETING: &[u8] = b"RFB 003.889\n";

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Cockpit {
    process: Child,
    address: String,
    _home: TempDir,
}

impl Drop for Cockpit {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Cockpit {
    fn start(screen: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut process = Command::new(env!("CARGO_BIN_EXE_cockpit"))
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("WATCH_ROOT", home.path())
            .env("CLAUDE_BIN", "/usr/bin/false")
            .env("TAILSCALE_BIN", "/nonexistent/tailscale")
            .env("BIND_ADDR", "127.0.0.1:0")
            .env("AGENT_AUTH_TOKEN", TOKEN)
            .env("SCREEN_ADDR", screen)
            .current_dir(home.path())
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
        Self {
            process,
            address,
            _home: home,
        }
    }

    async fn status(&self) -> ScreenStatus {
        let request = reqwest::Client::new().get(format!("http://{}/api/screen", self.address));
        let response = request.bearer_auth(TOKEN).send().await.unwrap();
        response.json().await.unwrap()
    }

    async fn try_ws(&self, token: &str, origin: &str) -> Result<Ws, tungstenite::Error> {
        let url = format!("ws://{}/ws/screen", self.address);
        let mut request = url.into_client_request().unwrap();
        let protocols = format!("{WS_PROTOCOL}, bearer.{token}");
        let headers = request.headers_mut();
        headers.insert("sec-websocket-protocol", protocols.parse().unwrap());
        headers.insert("origin", origin.parse().unwrap());
        connect_async(request).await.map(|(ws, _)| ws)
    }

    async fn ws(&self) -> Ws {
        let origin = format!("http://{}", self.address);
        self.try_ws(TOKEN, &origin).await.unwrap()
    }
}

/// The bytes that arrive until there are `len`.
async fn read(ws: &mut Ws, len: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    while bytes.len() < len {
        match timeout(PATIENCE, ws.next()).await.unwrap() {
            Some(Ok(Message::Binary(more))) => bytes.extend_from_slice(&more),
            Some(Ok(Message::Ping(_))) => {}
            other => panic!("{other:?}"),
        }
    }
    bytes
}

async fn close_code(ws: &mut Ws) -> u16 {
    loop {
        match timeout(PATIENCE, ws.next()).await.unwrap() {
            Some(Ok(Message::Close(Some(frame)))) => return frame.code.into(),
            Some(Ok(Message::Ping(_))) => {}
            other => panic!("{other:?}"),
        }
    }
}

/// Greets as Screen Sharing does.
async fn greet(listener: &TcpListener) -> TcpStream {
    let (mut stream, _) = timeout(PATIENCE, listener.accept()).await.unwrap().unwrap();
    stream.write_all(GREETING).await.unwrap();
    stream
}

async fn ends(stream: &mut TcpStream) -> bool {
    let read = timeout(PATIENCE, stream.read(&mut [0; 16])).await.unwrap();
    matches!(read, Ok(0) | Err(_))
}

#[tokio::test]
async fn bytes_pass_both_ways_and_both_sides_end_together() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cockpit = Cockpit::start(&listener.local_addr().unwrap().to_string());

    let (status, _) = tokio::join!(cockpit.status(), greet(&listener));
    assert!(status.is_on);

    let mut ws = cockpit.ws().await;
    let mut screen = greet(&listener).await;
    assert_eq!(read(&mut ws, GREETING.len()).await, GREETING);
    let every: Vec<u8> = (0..=255).collect();
    ws.send(Message::binary(every.clone())).await.unwrap();
    let mut got = vec![0; 256];
    screen.read_exact(&mut got).await.unwrap();
    assert_eq!(got, every);

    // Far more than fits on the way, and nobody reads it yet.
    let picture: Vec<u8> = (0..24 << 20).map(|i: u32| (i % 251) as u8).collect();
    let sent = picture.clone();
    let writer = tokio::spawn(async move {
        screen.write_all(&sent).await.unwrap();
        screen
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!writer.is_finished(), "the daemon must not keep it all");
    assert!(read(&mut ws, picture.len()).await == picture);
    let screen = writer.await.unwrap();

    drop(screen);
    assert_eq!(close_code(&mut ws).await, 1000);

    let ws = cockpit.ws().await;
    let mut screen = greet(&listener).await;
    drop(ws);
    assert!(ends(&mut screen).await);

    let mut ws = cockpit.ws().await;
    let mut screen = greet(&listener).await;
    read(&mut ws, GREETING.len()).await;
    let _ = ws.send(Message::binary(vec![0; 1 << 20])).await;
    assert!(ends(&mut screen).await, "too large a message");
}

#[tokio::test]
async fn only_with_the_token_and_from_the_page() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cockpit = Cockpit::start(&listener.local_addr().unwrap().to_string());
    let own = format!("http://{}", cockpit.address);
    for (token, origin, status) in [
        ("wrong", own.as_str(), 401),
        ("", own.as_str(), 401),
        (TOKEN, "https://evil.example", 403),
    ] {
        match cockpit.try_ws(token, origin).await {
            Err(tungstenite::Error::Http(response)) => assert_eq!(response.status(), status),
            other => panic!("{other:?}"),
        }
    }
    let nobody = timeout(Duration::from_millis(200), listener.accept()).await;
    assert!(nobody.is_err(), "Screen Sharing must not hear of these");
}

#[tokio::test]
async fn it_ends_when_the_device_is_signed_out() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cockpit = Cockpit::start(&listener.local_addr().unwrap().to_string());
    let http = reqwest::Client::new();
    let url = format!("http://{}/api/devices", cockpit.address);
    let made = http.post(&url).bearer_auth(TOKEN);
    let made = made.json(&serde_json::json!({"name": "iPad"})).send().await;
    let made: serde_json::Value = made.unwrap().json().await.unwrap();
    let origin = format!("http://{}", cockpit.address);
    let mut ws = cockpit
        .try_ws(made["token"].as_str().unwrap(), &origin)
        .await
        .unwrap();
    let mut screen = greet(&listener).await;
    assert_eq!(read(&mut ws, GREETING.len()).await, GREETING);

    let others = http.delete(&url).bearer_auth(TOKEN).send().await.unwrap();
    assert!(others.status().is_success());
    assert!(ends(&mut screen).await);
}

#[tokio::test]
async fn a_screen_that_is_off_or_taken_says_so() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let mut cockpit = Cockpit::start(&address);

    let mut screens = Vec::new();
    for _ in 0..2 {
        let ws = cockpit.ws().await;
        screens.push((ws, greet(&listener).await));
    }
    assert_eq!(close_code(&mut cockpit.ws().await).await, SCREEN_BUSY);

    // SAFETY: only sends a signal to our own child.
    unsafe { libc::kill(cockpit.process.id() as i32, libc::SIGTERM) };
    let (ws, screen) = &mut screens[0];
    read(ws, GREETING.len()).await;
    assert_eq!(close_code(ws).await, 1001);
    assert!(ends(screen).await);
    cockpit.process.wait().unwrap();

    drop(listener);
    let cockpit = Cockpit::start(&address);
    assert!(!cockpit.status().await.is_on);
    assert_eq!(close_code(&mut cockpit.ws().await).await, SCREEN_OFF);
}
