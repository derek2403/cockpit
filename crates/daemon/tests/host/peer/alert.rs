//! The standby server tells its devices when the Mac stops answering. The Mac is the real
//! binary, which can be killed. The server runs in this process, as only there can a test
//! name the push service, which is one on this machine.

use super::*;
use cockpit::{Daemon, config::Config};
use tokio::sync::mpsc::UnboundedReceiver;

#[path = "../../support/push.rs"]
mod support;
use support::{Browser, Push, service};

const ALERT: &str = "/api/host/alert";
/// Longer than the five seconds between two looks at the Mac.
const TWO_LOOKS: Duration = Duration::from_secs(7);

struct Server {
    daemon: Daemon,
    config: Config,
    home: TempDir,
}

impl Server {
    /// `waits` are the minutes of silence after work and without, as in the setting.
    async fn start(home: TempDir, bind: &str, mac: &str, waits: &str, take_over: bool) -> Self {
        let at = |path: &str| home.path().join(path).to_str().unwrap().to_owned();
        let mut config = Config::from_lookup(home.path(), |key| {
            Some(match key {
                "HOME" => at(""),
                "WATCH_ROOT" => at("Developer"),
                "CLAUDE_DIR" => at("cc"),
                "CLAUDE_BIN" => concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-claude.sh").into(),
                "TAILSCALE_BIN" => "/nonexistent/tailscale".into(),
                "COCKPIT_STATE_DIR" => at("state"),
                "UI_DIR" => at("ui"),
                "BIND_ADDR" => bind.into(),
                "AGENT_AUTH_TOKEN" => TOKEN.into(),
                "COCKPIT_HOST" => "server".into(),
                "COCKPIT_ROLE_FILE" => ROLE.into(),
                "COCKPIT_PEER_URL" => mac.into(),
                "COCKPIT_PEER_KEY" => SERVER.into(),
                "COCKPIT_PEER_SEND_KEY" => MAC.into(),
                "COCKPIT_PEER_ALERT_MINUTES" => waits.into(),
                "COCKPIT_TAKE_OVER" if take_over => "on".into(),
                _ => return None,
            })
        })
        .unwrap();
        config.push_service = |endpoint| endpoint.host() == Some("127.0.0.1");
        let daemon = Daemon::start(config.clone()).await.unwrap();
        Self {
            daemon,
            config,
            home,
        }
    }

    async fn restart(self) -> Self {
        let mut config = self.config;
        config.bind = self.daemon.addresses.clone();
        self.daemon.shutdown().await;
        let daemon = Daemon::start(config.clone()).await.unwrap();
        Self {
            daemon,
            config,
            home: self.home,
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.daemon.addresses[0])
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (u16, Value) {
        let request = reqwest::Client::new().request(method, format!("{}{path}", self.url()));
        let answer = request.bearer_auth(TOKEN).json(&body).send().await.unwrap();
        let status = answer.status().as_u16();
        (status, answer.json().await.unwrap_or_default())
    }

    async fn info(&self) -> Value {
        let (status, info) = self.call(Method::GET, "/api/host", Value::Null).await;
        assert_eq!(status, 200, "{info}");
        info
    }

    /// Waits until the page of this host would show this about the Mac.
    async fn shows(&self, is: impl Fn(&Value) -> bool) -> Value {
        let start = Instant::now();
        loop {
            let info = self.info().await;
            if is(&info) {
                return info;
            }
            assert!(start.elapsed() < PATIENCE, "still {info}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A device that is signed in here. It can read one notification.
    async fn device(&self, endpoint: &str) -> Browser {
        let browser = Browser::new();
        let subscription = browser.subscription(endpoint);
        let (status, said) = self.call(Method::POST, "/api/push", subscription).await;
        assert_eq!(status, 204, "{said}");
        browser
    }

    fn saved(&self) -> Value {
        let raw = fs::read(self.home.path().join("state/push.peer.json")).unwrap();
        serde_json::from_slice(&raw).unwrap()
    }
}

/// A Mac and a server that watches it, which tells the device at `/phone` of the service.
async fn watched(waits: &str) -> (Cockpit, Server, String, UnboundedReceiver<Push>) {
    let (service, pushes) = service().await;
    let address = reserved_address();
    let mac = paired(
        prepare(),
        "mac",
        "127.0.0.1:0",
        &format!("http://{address}"),
    );
    let server = Server::start(prepare(), &address, &mac.url(""), waits, true).await;
    (mac, server, format!("{service}/phone"), pushes)
}

fn kill(mac: &mut Cockpit) {
    mac.process.kill().unwrap();
    mac.process.wait().unwrap();
}

async fn hold_a_chat(mac: &Cockpit) -> Ws {
    let mut chat = mac.chat(ID).await;
    idle_hello(&mut chat).await;
    prompt(&mut chat, "app", "hold").await;
    mac.wait_for_file("started").await;
    chat
}

async fn told(pushes: &mut UnboundedReceiver<Push>, device: Browser, within: Duration) -> Value {
    let (uri, _, body) = timeout(within, pushes.recv()).await.unwrap().unwrap();
    assert_eq!(uri.path(), "/phone");
    device.open(&body)
}

async fn quiet(pushes: &mut UnboundedReceiver<Push>, during: Duration) {
    let extra = timeout(during, pushes.recv()).await;
    assert!(extra.is_err(), "a notification that nobody should get");
}

#[tokio::test]
async fn a_busy_mac_that_falls_silent_is_told_once_and_its_return_once() {
    let (mut mac, server, phone, mut pushes) = watched("0.01,600").await;
    let device = server.device(&phone).await;
    let good = json!({"copy":"one","parts":{"claude":{"ok":true,"good_at":now_ms()}}});
    fs::write(
        server.home.path().join("control/status.json"),
        good.to_string(),
    )
    .unwrap();
    let alert = server
        .shows(|info| info["peer_last_seen_ms"].is_u64())
        .await["alert"]
        .clone();
    assert_eq!(
        alert,
        json!({"on":true,"busy_ms":600,"idle_ms":36_000_000,"was":null})
    );
    assert!(!server.home.path().join("state/push.peer.json").exists());

    // The Mac says what runs there, but only to the poll that asks for all of it.
    let _chat = hold_a_chat(&mac).await;
    let (mut terminal, _) = mac.terminal().await;
    mac.run_in(&mut terminal, "sleep 90").await;
    let full = format!("{READ}?full=true");
    timeout(PATIENCE, async {
        let busy = json!({"chats":1,"steps":0,"terminals":1});
        while mac.call(MAC, Method::GET, &full, Value::Null).await.1["work"] != busy {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    let plain = mac.call(MAC, Method::GET, READ, Value::Null).await.1;
    assert!(plain.get("work").is_none(), "{plain}");
    let standby = reqwest::Client::new().get(format!("{}{full}", server.url()));
    let standby: Value = standby
        .bearer_auth(SERVER)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        standby["earlier"].is_array() && standby.get("work").is_none(),
        "{standby}"
    );
    let was = "1 chat and 1 terminal were running";
    server.shows(|info| info["alert"]["was"] == was).await;
    quiet(&mut pushes, Duration::from_millis(200)).await;

    kill(&mut mac);
    let down = told(&mut pushes, device, PATIENCE).await;
    assert_eq!(down["title"], "The Mac does not answer");
    let body = down["body"].as_str().unwrap();
    assert!(body.starts_with("No answer for "), "{body}");
    assert!(body.contains(&format!("seconds, while {was}. ")), "{body}");
    assert!(body.contains("The last good copy is "), "{body}");
    // Nothing names a chat, so a tap opens the page of the server itself.
    assert!(down.get("session_id").is_none() && down.get("folder").is_none());
    let outage = server.saved()["outage"].clone();
    assert!(outage["told_ms"].is_u64(), "{outage}");

    // Not again for the same outage, also not from a daemon that starts anew.
    quiet(&mut pushes, TWO_LOOKS).await;
    let server = server.restart().await;
    quiet(&mut pushes, TWO_LOOKS).await;
    assert_eq!(server.saved()["outage"], outage);

    let device = server.device(&phone).await;
    let mut mac = restart_paired(&mut mac, "mac", &server.url());
    let back = told(&mut pushes, device, PATIENCE).await;
    assert_eq!(back["title"], "The Mac is back");
    assert!(
        back["body"]
            .as_str()
            .unwrap()
            .starts_with("It answers again, after ")
    );
    assert_eq!(server.saved(), json!({"on":true}));

    // It is idle now. A Mac that sleeps is no news for a long time.
    server.shows(|info| info["alert"]["was"].is_null()).await;
    kill(&mut mac);
    quiet(&mut pushes, TWO_LOOKS).await;
    let outage = server.saved()["outage"].clone();
    assert!(
        outage["since_ms"].is_u64() && outage.get("told_ms").is_none(),
        "{outage}"
    );
}

#[tokio::test]
async fn silence_is_no_news_when_switched_off_or_without_take_over() {
    let (mut mac, server, phone, mut pushes) = watched("0.01,600").await;
    server.device(&phone).await;
    // A second server that may not take over, so it has nothing to offer either.
    let other = Server::start(prepare(), "127.0.0.1:0", &mac.url(""), "0.01,600", false).await;
    other.device(&phone).await;
    let info = other.shows(|info| info["peer_last_seen_ms"].is_u64()).await;
    assert_eq!(
        (&info["take_over"], &info["alert"]),
        (&json!(false), &Value::Null)
    );
    let (status, said) = other.call(Method::PUT, ALERT, json!({"on":true})).await;
    assert_eq!(status, 400, "{said}");

    let (status, said) = server.call(Method::PUT, ALERT, json!({"on":false})).await;
    assert_eq!((status, &said), (200, &json!({"on":false})));
    assert_eq!(server.saved(), json!({"on":false}));
    let device = reqwest::Client::new().put(format!("{}{ALERT}", server.url()));
    let refused = device.json(&json!({"on":true})).send().await.unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

    let _chat = hold_a_chat(&mac).await;
    let is_busy = |info: &Value| info["alert"]["was"] == "1 chat was running";
    assert_eq!(server.shows(is_busy).await["alert"]["on"], false);
    other.shows(|info| info["peer_last_seen_ms"].is_u64()).await;
    kill(&mut mac);
    quiet(&mut pushes, TWO_LOOKS).await;
    assert!(!other.home.path().join("state/push.peer.json").exists());
    assert_eq!(server.saved()["on"], false);

    // The choice outlives the daemon, and switched on again it tells what is still true.
    let server = server.restart().await;
    assert_eq!(server.info().await["alert"]["on"], false);
    let device = server.device(&phone).await;
    let (status, _) = server.call(Method::PUT, ALERT, json!({"on":true})).await;
    assert_eq!(status, 200);
    let down = told(&mut pushes, device, PATIENCE).await;
    assert_eq!(down["title"], "The Mac does not answer");
    assert!(
        down["body"]
            .as_str()
            .unwrap()
            .contains("while 1 chat was running")
    );
    quiet(&mut pushes, TWO_LOOKS).await;
}

/// A Mac that answers with this as its `work`, or as an older cockpit does without. Once `down` is set,
/// Tailscale's proxy answers in its place, as it does for a Mac that is asleep.
async fn made_up_mac(work: Option<Value>) -> (String, Arc<std::sync::atomic::AtomicBool>) {
    use axum::{extract::State, response::IntoResponse};
    let down = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let answer = move |State(down): State<Arc<std::sync::atomic::AtomicBool>>| async move {
        if down.load(std::sync::atomic::Ordering::Relaxed) {
            return (axum::http::StatusCode::BAD_GATEWAY, "no backend").into_response();
        }
        let mut role =
            json!({"active":"mac","switch":null,"parent":null,"earlier":[],"phase":"active"});
        if let Some(work) = work {
            role["work"] = work;
        }
        axum::Json(role).into_response()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let router = axum::Router::new()
        .route(READ, axum::routing::get(answer))
        .with_state(down.clone());
    tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
    (address, down)
}

#[tokio::test]
async fn an_idle_mac_may_fall_silent_as_may_one_of_an_older_version() {
    let (service, mut pushes) = service().await;
    for work in [None, Some(json!({"chats":0,"steps":0,"terminals":0}))] {
        let (mac, down) = made_up_mac(work).await;
        // Without any wait, whatever could be told would be told at once.
        let server = Server::start(prepare(), "127.0.0.1:0", &mac, "0,0", true).await;
        server.device(&format!("{service}/phone")).await;
        let heard = |info: &Value| info["peer_last_seen_ms"].is_u64();
        assert_eq!(server.shows(heard).await["active"], "mac");
        down.store(true, std::sync::atomic::Ordering::Relaxed);
        quiet(&mut pushes, TWO_LOOKS).await;
        assert!(server.saved()["outage"].get("told_ms").is_none());
    }
}

#[tokio::test]
async fn a_mac_that_was_kept_awake_is_missed_without_work_too() {
    let (service, mut pushes) = service().await;
    let (mac, down) = made_up_mac(Some(json!({"awake":true}))).await;
    // Eighteen seconds without work: more than three looks, less than the test may take.
    let server = Server::start(prepare(), "127.0.0.1:0", &mac, "0.01,0.3", true).await;
    let device = server.device(&format!("{service}/phone")).await;
    let info = server
        .shows(|info| info["peer_last_seen_ms"].is_u64())
        .await;
    assert_eq!(info["alert"]["was"], Value::Null);
    assert_eq!(info["active"], "mac");

    down.store(true, std::sync::atomic::Ordering::Relaxed);
    // After work it would have come with the first look.
    quiet(&mut pushes, TWO_LOOKS).await;
    let told = told(&mut pushes, device, Duration::from_secs(30)).await;
    assert_eq!(told["title"], "The Mac does not answer");
    let body = told["body"].as_str().unwrap();
    assert!(
        body.starts_with("No answer for ") && !body.contains("while"),
        "{body}"
    );
    assert!(
        body.ends_with("seconds. There is no good copy yet."),
        "{body}"
    );
}

#[tokio::test]
async fn an_active_server_tells_nothing_and_forgets_an_outage_from_before() {
    let (service, mut pushes) = service().await;
    let home = prepare();
    let role = switch(
        &home.path().join(ROLE),
        None,
        HostKind::Server,
        Phase::Active,
        Some("copy".into()),
    )
    .unwrap();
    // As left by the standby that told the devices and then took over.
    let before = json!({"on":true,"outage":{"since_ms":1,"work":{"chats":1},"told_ms":2}});
    fs::write(home.path().join("state/push.peer.json"), before.to_string()).unwrap();
    let mac = format!("http://{}", reserved_address());
    let server = Server::start(home, "127.0.0.1:0", &mac, "0,0", true).await;
    server.device(&format!("{service}/phone")).await;
    let info = server.info().await;
    assert_eq!(
        (&info["active"], &info["at_ms"]),
        (&json!("server"), &json!(role.at_ms))
    );
    assert!(info.get("alert").is_none(), "{info}");
    timeout(PATIENCE, async {
        while server.saved() != json!({"on":true}) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    quiet(&mut pushes, TWO_LOOKS).await;
    let (status, _) = server.call(Method::PUT, ALERT, json!({"on":false})).await;
    assert_eq!(status, 400);
}
