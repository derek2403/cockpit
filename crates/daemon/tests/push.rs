//! Notifications, sent by a daemon in this process to a push service on this Mac.

use std::{fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD as BASE64};
use cockpit::{Daemon, config::Config};
use futures_util::{SinkExt, StreamExt};
use protocol::{PushKey, WS_PROTOCOL};
use reqwest::Method;
use ring::{aead, agreement, hkdf, rand::SystemRandom, signature};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::mpsc, time::timeout};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

const TOKEN: &str = "0123456789abcdef-test-token-0123456789";
const OTHER_TOKEN: &str = "fedcba9876543210-test-token-0123456789";
const CONTACT: &str = "https://cockpit.example";
const ID: &str = "2b1f7c3e-0c5e-4d83-9f0a-6a5b1d1c9e10";
const PATIENCE: Duration = Duration::from_secs(15);

/// What the fake push service has received.
type Push = (Uri, HeaderMap, Bytes);

/// Answers with the status that the path names; `/slow` never answers.
async fn service() -> (String, mpsc::UnboundedReceiver<Push>) {
    let (sender, pushes) = mpsc::unbounded_channel();
    let answer = |State(sender): State<mpsc::UnboundedSender<Push>>,
                  uri: Uri,
                  headers: HeaderMap,
                  body: Bytes| async move {
        let path = uri.path().to_owned();
        sender.send((uri, headers, body)).unwrap();
        if path == "/slow" {
            std::future::pending::<()>().await;
        }
        let status = path[1..4].parse().unwrap_or(StatusCode::CREATED);
        (status, [("location", "/redirected")]).into_response()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().fallback(answer).with_state(sender);
    tokio::spawn(async { axum::serve(listener, router).await });
    (address, pushes)
}

struct Browser {
    private: agreement::EphemeralPrivateKey,
    public: Vec<u8>,
    auth: [u8; 16],
}

impl Browser {
    fn new() -> Self {
        let private =
            agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &SystemRandom::new())
                .unwrap();
        let public = private.compute_public_key().unwrap().as_ref().to_vec();
        let auth = *b"sixteen bytes ok";
        Self {
            private,
            public,
            auth,
        }
    }

    fn subscription(&self, endpoint: &str) -> Value {
        json!({
            "endpoint": endpoint,
            "expirationTime": null,
            "keys": {"p256dh": BASE64.encode(&self.public), "auth": BASE64.encode(self.auth)},
        })
    }

    /// The way back, as RFC 8291 and RFC 8188 describe it for the receiver.
    fn open(self, body: &[u8]) -> Value {
        let (salt, rest) = body.split_at(16);
        assert_eq!(rest[..5], [0, 0, 16, 0, 65]);
        let (sender, record) = rest[5..].split_at(65);
        let derive = |salt: &[u8], secret: &[u8], info: &[u8], length: usize| {
            struct Length(usize);
            impl hkdf::KeyType for Length {
                fn len(&self) -> usize {
                    self.0
                }
            }
            let mut out = vec![0; length];
            hkdf::Salt::new(hkdf::HKDF_SHA256, salt)
                .extract(secret)
                .expand(&[info], Length(length))
                .unwrap()
                .fill(&mut out)
                .unwrap();
            out
        };
        let info = [b"WebPush: info\0", &self.public[..], sender].concat();
        let sender = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, sender);
        let secret = agreement::agree_ephemeral(self.private, &sender, |shared| {
            derive(&self.auth, shared, &info, 32)
        })
        .unwrap();
        let key = derive(salt, &secret, b"Content-Encoding: aes128gcm\0", 16);
        let nonce = derive(salt, &secret, b"Content-Encoding: nonce\0", 12);
        let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &key).unwrap());
        let nonce = aead::Nonce::try_assume_unique_for_key(&nonce).unwrap();
        let mut record = record.to_vec();
        let text = key
            .open_in_place(nonce, aead::Aad::empty(), &mut record)
            .unwrap();
        assert_eq!(text.last(), Some(&2));
        serde_json::from_slice(&text[..text.len() - 1]).unwrap()
    }
}

/// Checks the signature and returns the claims.
fn claims(headers: &HeaderMap, public_key: &str) -> Value {
    let header = headers["authorization"].to_str().unwrap();
    let (token, key) = header
        .strip_prefix("vapid t=")
        .unwrap()
        .split_once(", k=")
        .unwrap();
    assert_eq!(key, public_key);
    let (signed, signature) = token.rsplit_once('.').unwrap();
    signature::UnparsedPublicKey::new(
        &signature::ECDSA_P256_SHA256_FIXED,
        BASE64.decode(key).unwrap(),
    )
    .verify(signed.as_bytes(), &BASE64.decode(signature).unwrap())
    .unwrap();
    let (head, claims) = signed.split_once('.').unwrap();
    let decoded = |part| serde_json::from_slice::<Value>(&BASE64.decode(part).unwrap()).unwrap();
    assert_eq!(decoded(head), json!({"typ": "JWT", "alg": "ES256"}));
    decoded(claims)
}

struct Cockpit {
    daemon: Daemon,
    address: String,
    token: &'static str,
    http: reqwest::Client,
}

fn prepare() -> TempDir {
    let home = tempfile::tempdir().unwrap();
    for dir in ["Developer/app", "cc", "ui"] {
        fs::create_dir_all(home.path().join(dir)).unwrap();
    }
    let folder = home.path().canonicalize().unwrap().join("Developer/app");
    let trusted = json!({"projects": {folder.to_str().unwrap(): {"hasTrustDialogAccepted": true}}});
    fs::write(home.path().join("cc/.claude.json"), trusted.to_string()).unwrap();
    let open = json!({"folders": [{"name": "app", "path": folder, "open": true}]});
    fs::create_dir_all(home.path().join("state")).unwrap();
    fs::write(
        home.path().join("state/chats.json"),
        json!({(ID):{"folder":"app","agent":"claude"}}).to_string(),
    )
    .unwrap();
    fs::write(home.path().join("state/folders.json"), open.to_string()).unwrap();
    // The fake CLI looks for its files in $HOME, which is not the test's own.
    let cli = home.path().join("claude.sh");
    let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-claude.sh");
    let script = format!(
        "#!/bin/sh\nexport HOME='{}'\nexec '{fake}' \"$@\"\n",
        home.path().display()
    );
    fs::write(&cli, script).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    home
}

impl Cockpit {
    async fn start(home: &Path, token: &'static str, any_service: bool) -> Self {
        let at = |path: &str| home.join(path).to_str().unwrap().to_owned();
        let mut config = Config::from_lookup(home, |key| {
            Some(match key {
                "HOME" => at(""),
                "WATCH_ROOT" => at("Developer"),
                "CLAUDE_DIR" => at("cc"),
                "CLAUDE_BIN" => at("claude.sh"),
                "CODEX_BIN" if home.join("codex.sh").exists() => at("codex.sh"),
                "COCKPIT_STATE_DIR" => at("state"),
                "UI_DIR" => at("ui"),
                "BIND_ADDR" => "127.0.0.1:0".into(),
                "ALLOWED_ORIGIN" => format!("http://localhost:1,{CONTACT}"),
                "AGENT_AUTH_TOKEN" => token.into(),
                _ => return None,
            })
        })
        .unwrap();
        if any_service {
            config.push_service = |endpoint| endpoint.host() == Some("127.0.0.1");
        }
        let daemon = Daemon::start(config).await.unwrap();
        Self {
            address: daemon.addresses[0].to_string(),
            daemon,
            token,
            http: reqwest::Client::new(),
        }
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (u16, String) {
        let url = format!("http://{}{path}", self.address);
        let request = self.http.request(method, url).bearer_auth(self.token);
        let answer = request.json(&body).send().await.unwrap();
        (answer.status().as_u16(), answer.text().await.unwrap())
    }

    async fn key(&self) -> String {
        let (status, body) = self.call(Method::GET, "/api/push", Value::Null).await;
        assert_eq!(status, 200);
        serde_json::from_str::<PushKey>(&body).unwrap().public_key
    }

    async fn subscribe(&self, subscription: Value) {
        let (status, body) = self.call(Method::POST, "/api/push", subscription).await;
        assert_eq!(status, 204, "{body}");
    }

    async fn test(&self, endpoint: &str) -> (u16, String) {
        let target = json!({"endpoint": endpoint});
        self.call(Method::POST, "/api/push/test", target).await
    }

    /// Runs one prompt; `hold` is stopped by the user.
    async fn run(&self, home: &Path, text: &str) {
        let mut request = format!("ws://{}/ws/chat/{ID}", self.address)
            .into_client_request()
            .unwrap();
        let protocols = format!("{WS_PROTOCOL}, bearer.{}", self.token);
        let headers = request.headers_mut();
        headers.insert("sec-websocket-protocol", protocols.parse().unwrap());
        let (mut ws, _) = connect_async(request).await.unwrap();
        let prompt = json!({"type": "prompt", "folder": "app", "text": text});
        ws.send(Message::text(prompt.to_string())).await.unwrap();
        if text == "hold" {
            while !home.join("started").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            ws.send(Message::text(json!({"type": "abort"}).to_string()))
                .await
                .unwrap();
        }
        loop {
            let message = timeout(PATIENCE, ws.next()).await.unwrap().unwrap();
            if message.unwrap().to_string().contains(r#""type":"done""#) {
                return;
            }
        }
    }
}

fn stored(home: &Path, file: &str) -> Value {
    let path = home.join("state").join(file);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn endpoints(home: &Path) -> Vec<String> {
    let stored = stored(home, "push.json");
    let devices = stored["devices"].as_array().unwrap().iter();
    devices
        .map(|device| device["endpoint"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn finished_runs_reach_the_devices() {
    let home = prepare();
    let (service, mut pushes) = service().await;
    let cockpit = Cockpit::start(home.path(), TOKEN, true).await;
    assert!(!home.path().join("state/push-key.json").exists());
    let key = cockpit.key().await;
    stored(home.path(), "push-key.json");

    let mut received = async |text: &str, path: &str| {
        let browser = Browser::new();
        cockpit
            .subscribe(browser.subscription(&format!("{service}{path}")))
            .await;
        cockpit.run(home.path(), text).await;
        let (uri, headers, body) = timeout(PATIENCE, pushes.recv()).await.unwrap().unwrap();
        assert_eq!(uri.path(), path);
        assert_eq!(headers["content-encoding"], "aes128gcm");
        assert!(headers.contains_key("ttl"));
        let claims = claims(&headers, &key);
        assert_eq!(claims["aud"], service);
        assert_eq!(claims["sub"], CONTACT);
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        assert!((now + 60..=now + 24 * 60 * 60).contains(&claims["exp"].as_u64().unwrap()));
        browser.open(&body)
    };

    let finished = received("Fix it\nplease", "/a").await;
    assert_eq!(
        finished,
        json!({
            "title": "Claude finished",
            "body": "app \u{b7} Fix it",
            "folder": "app",
            "session_id": ID,
        })
    );
    // Subscribing again replaces the keys of the same device.
    let failed = received("crash", "/a").await;
    assert_eq!(failed["title"], "Claude stopped with an error");
    assert_eq!(endpoints(home.path()), [format!("{service}/a")]);

    // The user knows about a run that they stopped.
    cockpit.run(home.path(), "hold").await;
    let extra = timeout(Duration::from_millis(500), pushes.recv()).await;
    assert!(extra.is_err());

    let target = json!({"endpoint": format!("{service}/a")});
    let (status, _) = cockpit.call(Method::DELETE, "/api/push", target).await;
    assert_eq!(status, 204);
    cockpit.run(home.path(), "hi").await;
    let extra = timeout(Duration::from_millis(500), pushes.recv()).await;
    assert!(extra.is_err());
    cockpit.daemon.shutdown().await;
}

#[tokio::test]
async fn a_silent_service_does_not_delay_runs() {
    let home = prepare();
    let (service, mut pushes) = service().await;
    let cockpit = Cockpit::start(home.path(), TOKEN, true).await;
    for path in ["/slow", "/fine"] {
        cockpit
            .subscribe(Browser::new().subscription(&format!("{service}{path}")))
            .await;
    }
    for _ in 0..2 {
        // Well below the limit for sending.
        timeout(Duration::from_secs(5), cockpit.run(home.path(), "hi"))
            .await
            .unwrap();
        for _ in 0..2 {
            timeout(PATIENCE, pushes.recv()).await.unwrap().unwrap();
        }
    }
    timeout(Duration::from_secs(5), cockpit.daemon.shutdown())
        .await
        .unwrap();
}

#[tokio::test]
async fn devices_that_are_gone_are_forgotten() {
    let home = prepare();
    let (service, mut pushes) = service().await;
    let cockpit = Cockpit::start(home.path(), TOKEN, true).await;
    let at = |path: &str| format!("{service}{path}");
    for path in ["/404", "/410", "/500", "/302", "/fine"] {
        cockpit
            .subscribe(Browser::new().subscription(&at(path)))
            .await;
    }
    assert_eq!(cockpit.test(&at("/404")).await.0, 410);
    assert_eq!(cockpit.test(&at("/410")).await.0, 410);
    let (status, body) = cockpit.test(&at("/500")).await;
    assert!(status == 502 && body.contains("500"), "{body}");
    assert_eq!(cockpit.test(&at("/302")).await.0, 502);
    assert_eq!(cockpit.test(&at("/fine")).await.0, 204);
    assert_eq!(cockpit.test(&at("/unknown")).await.0, 410);
    let kept: Vec<_> = ["/500", "/302", "/fine"].map(at).into();
    assert_eq!(endpoints(home.path()), kept);
    let mut paths = Vec::new();
    while let Ok((uri, ..)) = pushes.try_recv() {
        paths.push(uri.path().to_owned());
    }
    // Neither followed nor repeated.
    assert_eq!(paths, ["/404", "/410", "/500", "/302", "/fine"]);
    cockpit.daemon.shutdown().await;
}

#[tokio::test]
async fn devices_are_limited_and_belong_to_the_token() {
    let home = prepare();
    let endpoint = |i: usize| format!("http://127.0.0.1:1/{i}");
    let cockpit = Cockpit::start(home.path(), TOKEN, true).await;
    let key = cockpit.key().await;
    for i in 0..21 {
        cockpit
            .subscribe(Browser::new().subscription(&endpoint(i)))
            .await;
    }
    assert_eq!(
        endpoints(home.path()),
        (1..21).map(endpoint).collect::<Vec<_>>()
    );
    cockpit.daemon.shutdown().await;

    let cockpit = Cockpit::start(home.path(), TOKEN, true).await;
    assert_eq!(cockpit.key().await, key);
    // Known, but nothing listens there.
    assert_eq!(cockpit.test(&endpoint(5)).await.0, 502);
    cockpit.daemon.shutdown().await;

    let cockpit = Cockpit::start(home.path(), OTHER_TOKEN, true).await;
    assert_eq!(cockpit.test(&endpoint(5)).await.0, 410);
    cockpit
        .subscribe(Browser::new().subscription(&endpoint(99)))
        .await;
    assert_eq!(endpoints(home.path()), [endpoint(99)]);
    cockpit.daemon.shutdown().await;
}

#[tokio::test]
async fn strange_subscriptions_are_refused() {
    let home = prepare();
    let cockpit = Cockpit::start(home.path(), TOKEN, false).await;
    let browser = Browser::new();
    let known = "https://web.push.apple.com/abc";
    let mut bad_key = browser.subscription(known);
    bad_key["keys"]["p256dh"] = BASE64.encode([4; 65]).into();
    let mut bad_auth = browser.subscription(known);
    bad_auth["keys"]["auth"] = "AAAA".into();
    for bad in [
        browser.subscription("http://127.0.0.1:1/x"),
        browser.subscription("https://evil.example/x"),
        browser.subscription(&format!("{known}{}", "x".repeat(2048))),
        browser.subscription(""),
        bad_key,
        bad_auth,
        json!({"endpoint": known}),
    ] {
        let (status, body) = cockpit.call(Method::POST, "/api/push", bad).await;
        assert!((400..500).contains(&status), "{status}");
        assert!(serde_json::from_str::<Value>(&body).unwrap()["error"].is_string());
    }
    assert!(!home.path().join("state/push.json").exists());
    cockpit.subscribe(browser.subscription(known)).await;
    cockpit.daemon.shutdown().await;
}

#[tokio::test]
async fn unanswered_questions_push_once_for_either_agent() {
    for (agent, prompt, helps) in [
        ("Claude", "ask", false),
        ("Codex", "approve", false),
        ("Claude", "helper ask", true),
    ] {
        let home = prepare();
        if agent == "Codex" {
            let cli = home.path().join("codex.sh");
            let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-codex.py");
            fs::write(&cli,format!("#!/bin/sh\nexport HOME='{}'\nexport CODEX_HOME=\"$HOME/fake\"\nexec '{fake}' \"$@\"\n",home.path().display())).unwrap();
            fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(
                home.path().join("state/chats.json"),
                json!({(ID):{"folder":"app","agent":"codex"}}).to_string(),
            )
            .unwrap();
        }
        let (service, mut pushes) = service().await;
        let cockpit = Cockpit::start(home.path(), TOKEN, true).await;
        let browser = Browser::new();
        cockpit
            .subscribe(browser.subscription(&format!("{service}/answer")))
            .await;
        let mut id = ID.to_owned();
        if helps {
            // A reviewer in Brain, whose end is no news.
            let act = async |body: Value| {
                let (status, body) = cockpit.call(Method::POST, "/api/brain", body).await;
                assert_eq!(status, 200, "{body}");
                serde_json::from_str::<Value>(&body).unwrap()
            };
            let task = json!({"type":"create","folder":"app","title":"Shop","goal":"Test it"});
            let task = act(task).await["id"].clone();
            let task = act(json!({"type":"cluster","id":task,"name":"Check","agent":"claude","helper":"reviewer"})).await;
            id = task["members"][0]["session_id"].as_str().unwrap().into();
        }
        let mut request = format!("ws://{}/ws/chat/{id}", cockpit.address)
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            "sec-websocket-protocol",
            format!("{WS_PROTOCOL}, bearer.{TOKEN}").parse().unwrap(),
        );
        let (mut ws, _) = connect_async(request).await.unwrap();
        ws.send(Message::text(
            json!({"type":"prompt","folder":"app","text":prompt}).to_string(),
        ))
        .await
        .unwrap();
        assert!(
            timeout(Duration::from_secs(2), pushes.recv())
                .await
                .is_err()
        );
        let (_, _, body) = timeout(PATIENCE, pushes.recv()).await.unwrap().unwrap();
        let note = browser.open(&body);
        assert_eq!(note["title"], format!("{agent} needs an answer"));
        assert_eq!(note["session_id"], id);
        assert_eq!(note["folder"], "app");
        ws.send(Message::text(json!({"type":"abort"}).to_string()))
            .await
            .unwrap();
        assert!(
            timeout(Duration::from_millis(200), pushes.recv())
                .await
                .is_err()
        );
        cockpit.daemon.shutdown().await;
    }
}

#[tokio::test]
async fn a_signed_out_device_gets_no_notifications() {
    let home = prepare();
    let endpoint = |i: usize| format!("http://127.0.0.1:1/{i}");
    let subscription = |i| Browser::new().subscription(&endpoint(i));
    // From before devices had a token of their own.
    let old = json!({"endpoint": endpoint(1), "keys": subscription(1)["keys"]});
    let token = Config::from_lookup(home.path(), |key| {
        Some(match key {
            "HOME" | "WATCH_ROOT" => home.path().to_str()?.into(),
            "CLAUDE_BIN" => "/bin/sh".into(),
            "AGENT_AUTH_TOKEN" => TOKEN.into(),
            _ => return None,
        })
    });
    let token = token.unwrap().token.fingerprint();
    let file = home.path().join("state/push.json");
    fs::write(file, json!({"token": token, "devices": [old]}).to_string()).unwrap();

    let cockpit = Cockpit::start(home.path(), TOKEN, true).await;
    assert_eq!(cockpit.test(&endpoint(1)).await.0, 502);
    let body = json!({"name": "iPad"});
    let (_, made) = cockpit.call(Method::POST, "/api/devices", body).await;
    let made: Value = serde_json::from_str(&made).unwrap();
    cockpit.subscribe(subscription(2)).await;
    // It registers again with its own token, and is then known by it.
    let url = format!("http://{}/api/push", cockpit.address);
    let request = cockpit.http.post(url).json(&subscription(1));
    let request = request.bearer_auth(made["token"].as_str().unwrap());
    assert_eq!(request.send().await.unwrap().status(), 204);
    assert_eq!(endpoints(home.path()), [endpoint(2), endpoint(1)]);

    let path = format!("/api/devices/{}", made["id"].as_str().unwrap());
    let (status, _) = cockpit.call(Method::DELETE, &path, Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(endpoints(home.path()), [endpoint(2)]);
    cockpit.daemon.shutdown().await;
}
