//! Dev sites on other devices: the real binary with a fake `tailscale` and local web servers.

use std::{
    fs,
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use axum::{
    Router,
    extract::{Request, WebSocketUpgrade, ws},
    http::{StatusCode, header},
    response::IntoResponse,
    routing::{any, get, post},
};
use futures_util::{SinkExt, StreamExt};
use protocol::{PreviewShare, PreviewSite, Previews};
use reqwest::{Method, RequestBuilder, Response};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{self, Message, client::IntoClientRequest},
};

const TOKEN: &str = "0123456789abcdef-test-token-0123456789";
const HOST: &str = "mac.tail1.ts.net";

struct Mac {
    home: TempDir,
    daemon: Option<Child>,
    address: String,
    http: reqwest::Client,
}

impl Drop for Mac {
    fn drop(&mut self) {
        self.crash();
    }
}

impl Mac {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        for dir in ["Developer/app", "cc", "ui", "state", "ts/web"] {
            fs::create_dir_all(home.path().join(dir)).unwrap();
        }
        let mut mac = Self {
            home,
            daemon: None,
            address: String::new(),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
        };
        mac.set_status("Running", json!([HOST]));
        // What the user has set up for cockpit itself.
        fs::write(mac.path("ts/web/443"), "http://127.0.0.1:4123").unwrap();
        mac.start();
        mac
    }

    fn start(&mut self) {
        let mut daemon = Command::new(env!("CARGO_BIN_EXE_cockpit"))
            .env_clear()
            .env("HOME", self.home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("WATCH_ROOT", self.path("Developer"))
            .env("CLAUDE_DIR", self.path("cc"))
            .env(
                "CLAUDE_BIN",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-claude.sh"),
            )
            .env(
                "TAILSCALE_BIN",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-tailscale.sh"),
            )
            .env("COCKPIT_STATE_DIR", self.path("state"))
            // Its folder is read only, which would keep the temporary one from going away.
            .env("COCKPIT_COMMIT_CHECK", "off")
            .env("UI_DIR", self.path("ui"))
            .env("BIND_ADDR", "127.0.0.1:0")
            .env("AGENT_AUTH_TOKEN", TOKEN)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(daemon.stderr.take().unwrap()).lines();
        self.address = log
            .by_ref()
            .map_while(Result::ok)
            .find_map(|line| Some(line.split_once("listening on http://")?.1.to_owned()))
            .expect("the daemon did not start");
        std::thread::spawn(move || log.map_while(Result::ok).for_each(drop));
        self.daemon = Some(daemon);
    }

    fn crash(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
    }

    fn quit(&mut self) {
        let mut daemon = self.daemon.take().unwrap();
        let pid = daemon.id().to_string();
        Command::new("/bin/kill").arg(pid).status().unwrap();
        assert!(daemon.wait().unwrap().success());
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.home.path().canonicalize().unwrap().join(relative)
    }

    fn set_status(&self, state: &str, domains: Value) {
        let status = json!({"BackendState": state, "CertDomains": domains,
            "Self": {"DNSName": format!("{HOST}.")}});
        fs::write(self.path("ts/status.json"), status.to_string()).unwrap();
    }

    /// The HTTPS ports in the configuration of Tailscale.
    fn serving(&self) -> Vec<String> {
        let files = fs::read_dir(self.path("ts/web")).unwrap();
        let mut ports: Vec<_> = files
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .collect();
        ports.sort();
        ports
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.path("ts/calls")).unwrap_or_default()
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let url = format!("http://{}{path}", self.address);
        self.http.request(method, url)
    }

    async fn list(&self) -> Previews {
        let req = self.request(Method::GET, "/api/previews");
        req.bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn try_share(&self, port: u16) -> Response {
        let req = self.request(Method::POST, "/api/previews");
        req.bearer_auth(TOKEN)
            .json(&json!({ "port": port }))
            .send()
            .await
            .unwrap()
    }

    async fn refusal(&self, port: u16) -> String {
        let res = self.try_share(port).await;
        assert!(!res.status().is_success());
        res.json::<Value>().await.unwrap()["error"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn share(&self, port: u16) -> Preview {
        let res = self.try_share(port).await;
        assert_eq!(res.status(), StatusCode::OK);
        let previews: Previews = res.json().await.unwrap();
        let link = share_of(&previews.sites, port).unwrap().link;
        let rest = link.strip_prefix("https://").unwrap();
        let (authority, path) = rest.split_at(rest.find('/').unwrap());
        let (host, https) = authority.split_once(':').unwrap();
        assert_eq!(host, HOST);
        let target = fs::read_to_string(self.path("ts/web").join(https)).unwrap();
        Preview {
            http: self.http.clone(),
            authority: authority.to_owned(),
            address: target.strip_prefix("http://").unwrap().to_owned(),
            path: path.to_owned(),
            cookie: String::new(),
        }
    }

    async fn stop(&self, port: u16) -> Previews {
        let req = self.request(Method::DELETE, &format!("/api/previews/{port}"));
        let res = req.bearer_auth(TOKEN).send().await.unwrap();
        res.json().await.unwrap()
    }
}

fn share_of(sites: &[PreviewSite], port: u16) -> Option<PreviewShare> {
    sites.iter().find(|site| site.port == port)?.share.clone()
}

/// A device that uses a shared site, through what Tailscale would connect to.
struct Preview {
    http: reqwest::Client,
    authority: String,
    address: String,
    path: String,
    cookie: String,
}

impl Preview {
    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let url = format!("http://{}{path}", self.address);
        let req = self.http.request(method, url);
        let req = req.header("host", &self.authority);
        if self.cookie.is_empty() {
            req
        } else {
            req.header("cookie", &self.cookie)
        }
    }

    async fn get(&self, path: &str) -> Response {
        self.request(Method::GET, path).send().await.unwrap()
    }

    async fn enter(&mut self) {
        let res = self.get(&self.path).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers()[header::LOCATION], "/");
        let cookie = res.headers()[header::SET_COOKIE].to_str().unwrap();
        for part in [
            "__Host-cockpit-preview-",
            "HttpOnly",
            "Secure",
            "SameSite=Lax",
            "Path=/",
        ] {
            assert!(cookie.contains(part), "{cookie}");
        }
        self.cookie = cookie.split(';').next().unwrap().to_owned();
    }
}

/// Checks `Host` and `Origin` as Vite and Next do, and shows what it gets.
async fn dev_server(address: &str) -> u16 {
    let listener = TcpListener::bind(address).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let local = format!("localhost:{port}");
    let origin = format!("http://{local}");
    let is_local = move |headers: &axum::http::HeaderMap| {
        headers.get(header::HOST).is_some_and(|h| *h == *local)
            && headers.get(header::ORIGIN).is_none_or(|o| *o == *origin)
    };
    let check = is_local.clone();
    let router = Router::new()
        .route(
            "/",
            any(move |req: Request| async move {
                if !is_local(req.headers()) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                let headers: serde_json::Map<_, _> = req
                    .headers()
                    .iter()
                    .map(|(k, v)| (k.to_string(), json!(v.to_str().unwrap())))
                    .collect();
                let shown = json!({"uri": req.uri().to_string(), "headers": headers});
                axum::Json(shown).into_response()
            }),
        )
        .route(
            "/hmr",
            get(move |req: Request| async move {
                if !check(req.headers()) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                use axum::extract::FromRequestParts;
                let (mut parts, _) = req.into_parts();
                let ws = WebSocketUpgrade::from_request_parts(&mut parts, &());
                let ws = ws.await.unwrap().protocols(["vite-hmr"]);
                ws.on_upgrade(|mut socket| async move {
                    while let Some(Ok(message)) = socket.recv().await {
                        if let ws::Message::Text(text) = message {
                            let answer = format!("got {text}");
                            socket.send(ws::Message::text(answer)).await.unwrap();
                        }
                    }
                })
            }),
        )
        .route(
            "/login",
            get(move || async move {
                (
                    StatusCode::FOUND,
                    [
                        (
                            header::LOCATION,
                            format!("http://localhost:{port}/home?a=b"),
                        ),
                        (
                            header::SET_COOKIE,
                            "s=1; Domain=localhost; Path=/".to_owned(),
                        ),
                    ],
                )
            }),
        )
        .route(
            "/away",
            get(|| async {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, "http://localhost.example/x")],
                )
            }),
        )
        .route(
            "/stream",
            get(|| async {
                let (sender, receiver) = tokio::sync::mpsc::channel::<&str>(1);
                tokio::spawn(async move {
                    sender.send("first").await.unwrap();
                    sender.closed().await;
                });
                let parts = futures_util::stream::unfold(receiver, |mut receiver| async {
                    let part = receiver.recv().await?;
                    Some((Ok::<_, std::io::Error>(part), receiver))
                });
                axum::body::Body::from_stream(parts)
            }),
        )
        .route("/echo", post(|body: String| async { body }));
    tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
    port
}

#[tokio::test]
async fn a_dev_site_on_another_device() {
    let mac = Mac::new();
    let port = dev_server("127.0.0.1:0").await;
    let mut preview = mac.share(port).await;
    assert_eq!(mac.serving().len(), 2);

    // Any device in the tailnet gets this far.
    let res = preview.get("/").await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(res.text().await.unwrap().contains("new link from cockpit"));
    let wrong = format!("{}x", preview.path);
    assert_eq!(preview.get(&wrong).await.status(), StatusCode::FORBIDDEN);
    let head = preview.request(Method::HEAD, &preview.path);
    assert_eq!(head.send().await.unwrap().status(), StatusCode::FORBIDDEN);

    preview.enter().await;
    let cookie = std::mem::take(&mut preview.cookie);
    let again = preview.get(&preview.path).await;
    assert_eq!(again.status(), StatusCode::FORBIDDEN);

    preview.cookie = format!("theme=dark; {cookie}; __Host-cockpit-preview-1=other; n=2");
    let own = format!("https://{}", preview.authority);
    let res = preview
        .request(Method::GET, "/?q=%20x")
        .header("origin", &own)
        .header("referer", format!("{own}/page"))
        .header("x-forwarded-host", &preview.authority)
        .header("tailscale-user-login", "someone")
        .header("connection", "x-hop")
        .header("x-hop", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let seen: Value = res.json().await.unwrap();
    assert_eq!(seen["uri"], "/?q=%20x");
    let headers = seen["headers"].as_object().unwrap();
    assert_eq!(headers["cookie"], "theme=dark; n=2");
    assert_eq!(headers["referer"], format!("http://localhost:{port}/page"));
    for name in ["x-forwarded-host", "tailscale-user-login", "x-hop"] {
        assert!(!headers.contains_key(name), "{name}");
    }

    let res = preview.get("/login").await;
    assert_eq!(res.headers()[header::LOCATION], format!("{own}/home?a=b"));
    assert_eq!(res.headers()[header::SET_COOKIE], "s=1; Path=/");
    let res = preview.get("/away").await;
    assert_eq!(
        res.headers()[header::LOCATION],
        "http://localhost.example/x"
    );

    let body = "x".repeat(1 << 20);
    let req = preview.request(Method::POST, "/echo").body(body.clone());
    let echo = req.send().await.unwrap().text().await.unwrap();
    assert!(echo == body, "{} bytes", echo.len());
    let mut res = preview.get("/stream").await;
    let first = tokio::time::timeout(Duration::from_secs(5), res.chunk()).await;
    assert_eq!(first.unwrap().unwrap().unwrap(), "first");

    // The stream above is still open.
    let after = mac.stop(port).await;
    assert!(share_of(&after.sites, port).is_none());
    assert_eq!(mac.serving(), ["443"]);
    let end = tokio::time::timeout(Duration::from_secs(5), res.chunk()).await;
    assert!(end.unwrap().is_err());
    let req = preview.request(Method::GET, "/").send().await;
    assert!(req.is_err());
}

#[tokio::test]
async fn a_signed_out_device_loses_its_previews() {
    let mac = Mac::new();
    let port = dev_server("127.0.0.1:0").await;
    let mut mine = mac.share(port).await;
    mine.enter().await;

    let req = mac.request(Method::POST, "/api/devices").bearer_auth(TOKEN);
    let req = req.json(&json!({"name": "iPad"}));
    let made: Value = req.send().await.unwrap().json().await.unwrap();
    let list = mac.request(Method::GET, "/api/previews");
    let list = list.bearer_auth(made["token"].as_str().unwrap());
    let list: Previews = list.send().await.unwrap().json().await.unwrap();
    let link = share_of(&list.sites, port).unwrap().link;
    let mut other = Preview {
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        authority: mine.authority.clone(),
        address: mine.address.clone(),
        path: link.split_once(&mine.authority).unwrap().1.to_owned(),
        cookie: String::new(),
    };
    other.enter().await;
    assert_ne!(mine.cookie, other.cookie);
    let mut streams = [mine.get("/stream").await, other.get("/stream").await];
    for stream in &mut streams {
        assert_eq!(stream.chunk().await.unwrap().unwrap(), "first");
    }

    let path = format!("/api/devices/{}", made["id"].as_str().unwrap());
    let req = mac.request(Method::DELETE, &path).bearer_auth(TOKEN);
    assert_eq!(req.send().await.unwrap().status(), StatusCode::OK);
    let [still, ended] = &mut streams;
    let end = tokio::time::timeout(Duration::from_secs(5), ended.chunk()).await;
    assert!(end.unwrap().is_err());
    assert_eq!(other.get("/").await.status(), StatusCode::FORBIDDEN);
    assert_eq!(mine.get("/").await.status(), StatusCode::OK);
    let more = tokio::time::timeout(Duration::from_millis(200), still.chunk()).await;
    assert!(more.is_err(), "the stream of the other device has ended");
}

#[tokio::test]
async fn websockets_pass_and_others_do_not() {
    let mac = Mac::new();
    // As `localhost` can mean only this one.
    let port = dev_server("[::1]:0").await;
    let mut preview = mac.share(port).await;
    preview.enter().await;
    let connect = async |origin: &str, cookie: &str| {
        let url = format!("ws://{}/hmr", preview.address);
        let mut req = url.into_client_request().unwrap();
        let headers = req.headers_mut();
        headers.insert("host", preview.authority.parse().unwrap());
        headers.insert("origin", origin.parse().unwrap());
        headers.insert("cookie", cookie.parse().unwrap());
        headers.insert("sec-websocket-protocol", "vite-hmr".parse().unwrap());
        connect_async(req).await
    };
    let own = format!("https://{}", preview.authority);
    let (mut socket, res) = connect(&own, &preview.cookie).await.unwrap();
    assert_eq!(res.headers()["sec-websocket-protocol"], "vite-hmr");
    for text in ["a", "b"] {
        socket.send(Message::text(text)).await.unwrap();
        let answer = socket.next().await.unwrap().unwrap();
        assert_eq!(answer.to_text().unwrap(), format!("got {text}"));
    }
    let refused = |result| match result {
        Err(tungstenite::Error::Http(res)) => assert_eq!(res.status(), StatusCode::FORBIDDEN),
        other => panic!("{other:?}"),
    };
    // Another preview. Which port this one has depends on that of the dev server.
    let other = if own.ends_with(":8450") { 8449 } else { 8450 };
    for origin in [
        format!("https://{HOST}"),
        format!("https://{HOST}:{other}"),
        "null".into(),
    ] {
        refused(connect(&origin, &preview.cookie).await.map(drop));
    }
    refused(connect(&own, "x=y").await.map(drop));

    // Rebinding, and pages at another port of this Mac.
    for host in [
        preview.address.as_str(),
        "evil.example",
        &format!("localhost:{port}"),
        HOST,
    ] {
        let url = format!("http://{}/", preview.address);
        let req = mac.http.get(url).header("cookie", &preview.cookie);
        let res = req.header("host", host).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::MISDIRECTED_REQUEST, "{host}");
    }
    for (site, mode, status) in [
        ("same-site", "no-cors", StatusCode::FORBIDDEN),
        ("same-site", "navigate", StatusCode::OK),
        ("same-origin", "cors", StatusCode::OK),
    ] {
        let req = preview.request(Method::GET, "/");
        let req = req.header("sec-fetch-site", site);
        let res = req.header("sec-fetch-mode", mode).send().await.unwrap();
        assert_eq!(res.status(), status, "{site} {mode}");
    }

    mac.stop(port).await;
    let end = tokio::time::timeout(Duration::from_secs(5), socket.next()).await;
    assert!(!matches!(end.unwrap(), Some(Ok(_))));
}

#[tokio::test]
async fn what_is_not_shared() {
    let mac = Mac::new();
    for (method, path) in [
        (Method::GET, "/api/previews"),
        (Method::POST, "/api/previews"),
        (Method::DELETE, "/api/previews/3000"),
    ] {
        let res = mac.request(method, path).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }
    let own: u16 = mac.address.rsplit(':').next().unwrap().parse().unwrap();
    assert!(mac.refusal(own).await.contains("cockpit's own"));
    assert!(mac.refusal(0).await.contains("not a port"));
    let port = dev_server("127.0.0.1:0").await;
    let preview = mac.share(port).await;
    let proxy = preview.address.rsplit(':').next().unwrap();
    let refusal = mac.refusal(proxy.parse().unwrap()).await;
    assert!(refusal.contains("cockpit's own"));

    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent = silent.local_addr().unwrap().port();
    assert!(mac.refusal(silent).await.contains("No web server answers"));

    // A second time gives the same address and a new link.
    let again = mac.share(port).await;
    assert_eq!(again.address, preview.address);
    assert_ne!(again.path, preview.path);
    let changes = mac.calls().matches("--bg").count();
    assert_eq!(changes, 1);
}

#[tokio::test]
async fn foreign_entries_are_left_alone() {
    let mut mac = Mac::new();
    for port in 8443..8450 {
        fs::write(
            mac.path("ts/web").join(port.to_string()),
            "http://127.0.0.1:9",
        )
        .unwrap();
    }
    let sites = [
        dev_server("127.0.0.1:0").await,
        dev_server("127.0.0.1:0").await,
    ];
    let preview = mac.share(sites[0]).await;
    assert_eq!(preview.authority, format!("{HOST}:8450"));
    assert!(mac.refusal(sites[1]).await.contains("in use"));

    // Somebody has given the port to something else meanwhile.
    fs::write(mac.path("ts/web/8450"), "http://127.0.0.1:10").unwrap();
    mac.stop(sites[0]).await;
    assert_eq!(mac.serving().len(), 9);
    fs::remove_file(mac.path("ts/web/8450")).unwrap();

    mac.share(sites[0]).await;
    assert_eq!(mac.serving().len(), 9);
    mac.quit();
    assert_eq!(mac.serving().len(), 8);
    assert!(!mac.serving().contains(&"8450".into()));
    let calls = mac.calls();
    assert!(!calls.contains("reset") && !calls.contains("443 off") && !calls.contains("=443 "));
    let saved = fs::read_to_string(mac.path("state/previews.json")).unwrap();
    assert_eq!(saved, r#"{"entries":[]}"#);
}

#[tokio::test]
async fn cleans_up_after_a_crash() {
    let mut mac = Mac::new();
    let port = dev_server("127.0.0.1:0").await;
    mac.share(port).await;
    mac.crash();
    assert_eq!(mac.serving().len(), 2);

    // Tailscale does not answer at first.
    fs::rename(mac.path("ts/status.json"), mac.path("ts/later")).unwrap();
    mac.start();
    let previews = mac.list().await;
    assert!(previews.problem.unwrap().contains("not connected"));
    assert_eq!(mac.serving().len(), 2);
    fs::rename(mac.path("ts/later"), mac.path("ts/status.json")).unwrap();
    assert_eq!(mac.list().await.problem, None);
    assert_eq!(mac.serving(), ["443"]);

    mac.share(port).await;
    mac.crash();
    mac.start();
    let start = Instant::now();
    while mac.serving().len() > 1 {
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(share_of(&mac.list().await.sites, port).is_none());
}

#[tokio::test]
async fn says_what_is_missing() {
    let mac = Mac::new();
    let port = dev_server("127.0.0.1:0").await;
    mac.set_status("Running", Value::Null);
    let problem = mac.list().await.problem.unwrap();
    assert!(problem.contains("HTTPS is off"));
    assert_eq!(mac.refusal(port).await, problem);
    mac.set_status("Stopped", Value::Null);
    assert!(mac.refusal(port).await.contains("not connected"));
    assert_eq!(mac.serving(), ["443"]);

    mac.set_status("Running", json!([HOST]));
    // Open to the internet all of a sudden.
    fs::write(mac.path("ts/late-funnel"), "").unwrap();
    mac.refusal(port).await;
    assert_eq!(mac.serving(), ["443"]);
    fs::remove_file(mac.path("ts/late-funnel")).unwrap();
    fs::remove_file(mac.path("ts/funnel")).unwrap();

    fs::write(mac.path("ts/serve-is-off"), "").unwrap();
    let refusal = mac.refusal(port).await;
    assert!(refusal.contains("https://login.tailscale.com/f/serve?node=x"));
    assert_eq!(mac.serving(), ["443"]);
}

#[tokio::test]
async fn finds_servers_of_projects() {
    let mac = Mac::new();
    let serve = "use IO::Socket::INET; $| = 1;
        my $s = IO::Socket::INET->new(Listen => 5, LocalAddr => '127.0.0.1') or die;
        print $s->sockport, \"\\n\";
        while (my $c = $s->accept) { <$c>; print $c \"HTTP/1.1 200 OK\\r\\n\\r\\n\"; close $c }";
    let run = |dir: PathBuf| {
        let mut server = Command::new("/usr/bin/perl")
            .args(["-e", serve])
            .current_dir(dir)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut port = String::new();
        let mut output = BufReader::new(server.stdout.take().unwrap());
        output.read_line(&mut port).unwrap();
        (server, port.trim().parse::<u16>().unwrap())
    };
    let (mut project, port) = run(mac.path("Developer/app"));
    let (mut elsewhere, other) = run("/".into());
    let sites = mac.list().await.sites;
    for server in [&mut project, &mut elsewhere] {
        server.kill().unwrap();
        server.wait().unwrap();
    }
    let found = sites.iter().find(|site| site.port == port).unwrap();
    assert_eq!(found.folder.as_deref(), Some("app"));
    assert!(found.program.as_ref().unwrap().starts_with("perl"));
    assert!(sites.iter().all(|site| site.port != other));
}
