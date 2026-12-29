use super::*;

const READ: &str = "/api/peer/role";
const DOWN: &str = "/api/peer/step-down";
const MAC: &str = "test-mac-incoming-key-0123456789";
const SERVER: &str = "test-server-incoming-key-0123456789";

fn paired(home: TempDir, host: &str, bind: &str, url: &str) -> Cockpit {
    let (incoming, outgoing) = if host == "mac" {
        (MAC, SERVER)
    } else {
        (SERVER, MAC)
    };
    Cockpit::start_with(
        home,
        &[
            ("BIND_ADDR", bind),
            ("COCKPIT_HOST", host),
            ("COCKPIT_ROLE_FILE", ROLE),
            ("COCKPIT_PEER_URL", url),
            ("COCKPIT_PEER_KEY", incoming),
            ("COCKPIT_PEER_SEND_KEY", outgoing),
        ],
    )
}

fn pair(home: TempDir) -> (Cockpit, Cockpit) {
    let server_port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = server_port.local_addr().unwrap().to_string();
    let mac = paired(home, "mac", "127.0.0.1:0", &format!("http://{address}"));
    drop(server_port);
    let server = paired(prepare(), "server", &address, &mac.url(""));
    (mac, server)
}

#[tokio::test]
async fn peers_answer_only_their_own_key_in_both_roles() {
    let (mac, server) = pair(prepare());
    for (host, other, key, wrong) in [(&mac, &server, MAC, SERVER), (&server, &mac, SERVER, MAC)] {
        let (_, device) = host.new_device("phone").await;
        for token in [TOKEN, &device, wrong, ""] {
            for (method, path) in [(Method::GET, READ), (Method::POST, DOWN)] {
                assert_eq!(
                    host.call(token, method, path, Value::Null).await.0,
                    401,
                    "{path}"
                );
            }
        }
        assert_eq!(
            host.call(key, Method::GET, READ, Value::Null).await,
            (
                200,
                json!({"active":"mac","switch":null,"parent":null,"earlier":[],"phase":"active"})
            )
        );
        let health = host.json::<Value>("/api/health").await;
        for field in [
            "active",
            "switch",
            "parent",
            "earlier",
            "phase",
            "peer_url",
            "peer_last_seen_ms",
        ] {
            assert!(health.get(field).is_none(), "{health}");
        }
        timeout(PATIENCE, async {
            loop {
                let info = host.json::<Value>("/api/host").await;
                assert_eq!(info["peer_url"], other.url(""));
                if info["peer_last_seen_ms"].as_u64().is_some_and(|t| t > 0) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();
    }
    for token in [MAC, SERVER] {
        for path in ["/api/folders", "/api/host", "/api/devices"] {
            assert_eq!(mac.call(token, Method::GET, path, Value::Null).await.0, 401);
        }
        assert_eq!(
            rejected(mac.try_ws("/ws/terminal", Some(token), None).await),
            401
        );
        assert_eq!(
            mac.call(token, Method::POST, "/brain/mcp", json!({}))
                .await
                .0,
            401
        );
    }
}

#[tokio::test]
async fn peer_step_down_only_acknowledges_after_stopping_and_saving() {
    let home = prepare();
    let current = switch(
        &home.path().join(ROLE),
        None,
        HostKind::Mac,
        Phase::Active,
        None,
    )
    .unwrap();
    let (mut mac, server) = pair(home);
    let mut chat = mac.chat(ID).await;
    idle_hello(&mut chat).await;
    prompt(&mut chat, "app", "hold").await;
    mac.wait_for_file("started").await;
    let (mut terminal, _) = mac.terminal().await;
    let shell = mac
        .run_in(&mut terminal, "env > ~/shell.env && sleep 90")
        .await;
    eventually(|| !read_trimmed(&mac.path("shell.env")).is_empty()).await;
    for file in ["env", "shell.env"] {
        let env = read_trimmed(&mac.path(file));
        assert!(!env.is_empty());
        assert!(!env.contains("COCKPIT_PEER") && !env.contains(MAC) && !env.contains(SERVER));
    }
    let (id, command) = start_saved_command(&mac).await;
    assert!(alive(&shell) && alive(&command));
    let mut next = json!({
        "active":"server", "switch":uuid::Uuid::new_v4(), "parent":null,
        "base":"copy", "phase":"active", "at_ms":now_ms(), "earlier":[current.switch]
    });
    assert_eq!(mac.call(MAC, Method::POST, DOWN, next.clone()).await.0, 409);
    assert_eq!(
        mac.call(MAC, Method::GET, READ, Value::Null).await.1["switch"],
        current.switch
    );
    next["parent"] = json!(current.switch);
    let (status, answer) = mac.call(MAC, Method::POST, DOWN, next.clone()).await;
    assert_eq!(status, 200, "{answer}");
    // Look immediately, before waiting for either the socket or process to exit.
    assert!(!alive(&shell) && !alive(&command));
    let saved = |name| serde_json::from_slice::<Value>(&fs::read(mac.path(name)).unwrap()).unwrap();
    assert_eq!(saved("state/flags.json")[ID]["flag"], "failed");
    let runs = saved("state/run.json");
    let last = &runs[mac.path("Developer/app").to_str().unwrap()]["results"][id.to_string()];
    assert_eq!(last["stopped"], true, "{runs}");
    assert!(last["ended_ms"].is_number());
    assert_eq!(saved(ROLE), next);
    assert_eq!(answer["switch"], next["switch"]);
    assert_eq!(done(&whole_run(&mut chat).await), (false, true));
    stopped(&mut mac).await;
    let home = std::mem::replace(&mut mac.home, tempfile::tempdir().unwrap());
    let standby = paired(home, "mac", "127.0.0.1:0", &server.url(""));
    assert_eq!(
        standby.get("/api/folders").await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        standby.call(MAC, Method::GET, READ, Value::Null).await,
        (200, answer)
    );
}

#[tokio::test]
async fn unpaired_host_has_no_peer_or_peer_routes() {
    let mac = start(prepare(), "mac");
    let info = mac.json::<Value>("/api/host").await;
    assert!(info.get("peer_url").is_none() && info.get("peer_last_seen_ms").is_none());
    assert_eq!(mac.get(READ).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(mac.call(MAC, Method::POST, DOWN, Value::Null).await.0, 401);
    assert!(!mac.path(ROLE).exists());
}

#[tokio::test]
async fn peer_gets_no_success_if_the_interrupted_turn_cannot_be_saved() {
    let (mut mac, _server) = pair(prepare());
    let mut chat = mac.chat(ID).await;
    idle_hello(&mut chat).await;
    prompt(&mut chat, "app", "hold").await;
    mac.wait_for_file("started").await;
    // Make replacing the flags file fail, even when tests run as root.
    fs::create_dir(mac.path("state/flags.json")).unwrap();
    let next = json!({
        "active":"server", "switch":uuid::Uuid::new_v4(), "parent":null,
        "base":null, "phase":"active", "at_ms":now_ms(), "earlier":[]
    });
    let (status, _) = mac.call(MAC, Method::POST, DOWN, next.clone()).await;
    assert_eq!(status, 503);
    stopped(&mut mac).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(mac.path(ROLE)).unwrap()).unwrap(),
        next
    );
}
