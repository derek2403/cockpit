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
            ("COCKPIT_TAKE_OVER", "on"),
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

fn reserved_address() -> String {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string()
}

fn restart_paired(c: &mut Cockpit, host: &str, url: &str) -> Cockpit {
    let home = std::mem::replace(&mut c.home, tempfile::tempdir().unwrap());
    paired(home, host, &c.address, url)
}

#[tokio::test]
async fn returning_mac_adopts_the_newer_server_switch_before_a_due_schedule() {
    let home = prepare();
    let old = switch(
        &home.path().join(ROLE),
        None,
        HostKind::Mac,
        Phase::Active,
        None,
    )
    .unwrap();
    let server_home = prepare();
    let path = server_home.path().join(ROLE);
    fs::create_dir(path.parent().unwrap()).unwrap();
    fs::copy(home.path().join(ROLE), &path).unwrap();
    let next = switch(
        &path,
        Some(&old.switch),
        HostKind::Server,
        Phase::Active,
        Some("copy".into()),
    )
    .unwrap();
    let address = reserved_address();
    let server = paired(
        server_home,
        "server",
        "127.0.0.1:0",
        &format!("http://{address}"),
    );
    leave_jobs(
        home.path(),
        &[due(once("missed schedule", now_ms() - 1000))],
    );
    let jobs = fs::read(home.path().join("state/jobs.json")).unwrap();
    let mut mac = paired(home, "mac", &address, &server.url(""));
    stopped(&mut mac).await;
    assert_eq!(fs::read(mac.path("state/jobs.json")).unwrap(), jobs);
    assert_eq!(mac.times_sent("missed schedule"), 0);
    assert_eq!(
        serde_json::from_slice::<cockpit::host::Role>(&fs::read(mac.path(ROLE)).unwrap()).unwrap(),
        next
    );
    let mac = restart_paired(&mut mac, "mac", &server.url(""));
    assert_eq!(mac.get("/api/jobs").await.status(), StatusCode::CONFLICT);
    assert_eq!(mac.json::<Value>("/api/host").await["active"], "server");
}

#[tokio::test]
async fn silence_leaves_work_alone_and_the_mac_checks_again_when_the_server_returns() {
    let address = reserved_address();
    let home = prepare();
    leave_jobs(home.path(), &[due(once("already sent", now_ms() - 1000))]);
    let mut mac = paired(home, "mac", "127.0.0.1:0", &format!("http://{address}"));
    let start = Instant::now();
    let info = loop {
        assert!(start.elapsed() < PATIENCE);
        let info = mac.json::<Value>("/api/host").await;
        if info["note"].is_string() {
            break info;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(info["note"].as_str().unwrap().contains("server"));
    assert_eq!(info["active"], "mac");
    assert!(!mac.path(ROLE).exists());
    let mut chat = mac.chat(ID).await;
    idle_hello(&mut chat).await;
    prompt(&mut chat, "app", "hold").await;
    mac.wait_for_file("started").await;
    let server_home = prepare();
    switch(
        &server_home.path().join(ROLE),
        None,
        HostKind::Server,
        Phase::Active,
        None,
    )
    .unwrap();
    let server = paired(server_home, "server", &address, &mac.url(""));
    stopped(&mut mac).await;
    // One failed try must not release a job that the server has seen to.
    assert_eq!(mac.times_sent("already sent"), 0);
    assert_eq!(done(&whole_run(&mut chat).await), (false, true));
    assert_eq!(
        fs::read(mac.path(ROLE)).unwrap(),
        fs::read(server.path(ROLE)).unwrap()
    );
}

#[tokio::test]
async fn split_blocks_both_hosts_until_a_dashboard_choice_joins_both_histories() {
    let home = prepare();
    let server_home = prepare();
    let left = switch(
        &home.path().join(ROLE),
        None,
        HostKind::Mac,
        Phase::Active,
        None,
    )
    .unwrap();
    let right = switch(
        &server_home.path().join(ROLE),
        None,
        HostKind::Server,
        Phase::Active,
        None,
    )
    .unwrap();
    let address = reserved_address();
    let url = format!("http://{address}");
    let server = paired(server_home, "server", "127.0.0.1:0", &url);
    let server_url = server.url("");
    let mac = paired(home, "mac", &address, &server_url);
    // Simulate launchd and Docker restarting either side as it notices the fork.
    let restart = |mut c: Cockpit, host: &'static str, peer: String| async move {
        stopped(&mut c).await;
        restart_paired(&mut c, host, &peer)
    };
    let (mut mac, mut server) = tokio::join!(
        restart(mac, "mac", server_url),
        restart(server, "server", url)
    );
    for c in [&mac, &server] {
        assert_eq!(c.json::<Value>("/api/host").await["phase"], "split");
        assert_eq!(
            rejected(c.try_ws(&format!("/ws/chat/{ID}"), Some(TOKEN), None).await),
            409
        );
        assert_eq!(c.get("/api/jobs").await.status(), StatusCode::CONFLICT);
    }
    let path = "/api/host/resolve";
    let mut choice = json!({"active":"mac", "switch":left.switch, "split_with":"stale"});
    assert_eq!(
        mac.call(TOKEN, Method::POST, path, choice.clone()).await.0,
        409
    );
    choice["split_with"] = json!(right.switch);
    assert_eq!(
        mac.call(MAC, Method::POST, path, choice.clone()).await.0,
        401
    );
    let (_, device) = mac.new_device("phone").await;
    let (code, saved) = mac.call(&device, Method::POST, path, choice).await;
    assert_eq!(code, 200, "{saved}");
    stopped(&mut mac).await;
    stopped(&mut server).await;
    assert_eq!(
        fs::read(mac.path(ROLE)).unwrap(),
        fs::read(server.path(ROLE)).unwrap()
    );
    assert_eq!(saved["active"], "mac");
    assert_eq!(saved["phase"], "active");
    assert_eq!(saved["earlier"], json!([right.switch, left.switch]));
    assert_ne!(saved["switch"], left.switch);
    assert_ne!(saved["switch"], right.switch);
}

const TAKE: &str = "/api/host/take-over";

fn standby(home: TempDir, mac: &str) -> Cockpit {
    Cockpit::start_with(
        home,
        &[
            ("COCKPIT_HOST", "server"),
            ("COCKPIT_ROLE_FILE", ROLE),
            ("COCKPIT_PEER_URL", mac),
            ("COCKPIT_PEER_KEY", SERVER),
            ("COCKPIT_PEER_SEND_KEY", MAC),
            ("COCKPIT_TAKE_OVER", "on"),
        ],
    )
}

fn copy_note(c: &Cockpit, id: &str, state: &str) {
    fs::write(
        c.path("control/home.json"),
        json!({"state":state,"copy":id,"commit":"old","problems":[]}).to_string(),
    )
    .unwrap();
    fs::write(
        c.path("control/status.json"),
        json!({"copy":id,"checks":{"versions":{"commit":"new"}}}).to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn takeover_after_a_kill_resumes_the_chat_but_no_schedule() {
    let home = prepare();
    let old = switch(
        &home.path().join(ROLE),
        None,
        HostKind::Mac,
        Phase::Active,
        None,
    )
    .unwrap();
    let mut mac = paired(
        home,
        "mac",
        "127.0.0.1:0",
        &format!("http://{}", reserved_address()),
    );
    let other = prepare();
    fs::create_dir(other.path().join("control")).unwrap();
    fs::copy(mac.path(ROLE), other.path().join(ROLE)).unwrap();
    let mut server = standby(other, &mac.url(""));
    let mut ws = mac.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "queue").await;
    mac.wait_for_file("started").await;
    say(&mut ws, "pending", None).await;
    next_list(&mut ws).await;
    mac.process.kill().unwrap();
    mac.process.wait().unwrap();

    // The container mounts home at the same path. Translate for two isolated test homes.
    let project = fs::read_dir(mac.path("cc/projects"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let log = server.write_transcript("app", ID, &[]);
    let text = fs::read_to_string(project.join(format!("{ID}.jsonl")))
        .unwrap()
        .replace(
            mac.path("").to_str().unwrap().trim_end_matches('/'),
            server.path("").to_str().unwrap().trim_end_matches('/'),
        );
    fs::write(&log, format!("{text}{{\"partial\"")).unwrap();
    let codex = server.path(".codex/sessions/year/month");
    fs::create_dir_all(&codex).unwrap();
    fs::write(codex.join("turn.jsonl"), "{}\nunfinished").unwrap();
    fs::write(codex.join("empty.jsonl"), "partial").unwrap();
    let outside = server.path("outside.jsonl");
    fs::write(&outside, "outside").unwrap();
    std::os::unix::fs::symlink(&outside, codex.join("link.jsonl")).unwrap();
    fs::copy(
        mac.path("state/active-runs.json"),
        server.path("state/active-runs.json"),
    )
    .unwrap();
    fs::remove_file(server.path("cc/.claude.json")).unwrap();
    fs::create_dir_all(server.path(".cockpit/standby")).unwrap();
    fs::write(
        server.path(".cockpit/standby/trusted-folders.txt"),
        format!("{}\n", server.path("Developer/app").display()),
    )
    .unwrap();
    leave_jobs(
        server.home.path(),
        &[
            due(once("overdue", now_ms() - 1000)),
            due(yearly("missed repeat")),
        ],
    );
    copy_note(&server, "latest", "complete");
    let (status, first) = server.call(TOKEN, Method::POST, TAKE, json!({})).await;
    assert_eq!(status, 200, "{first}");
    assert!(first["confirm"].is_string() && first["warning"].is_string());
    assert_eq!(
        fs::read_to_string(codex.join("turn.jsonl")).unwrap(),
        "{}\nunfinished"
    );
    let (status, response) = server
        .call(
            TOKEN,
            Method::POST,
            TAKE,
            json!({"confirm":first["confirm"]}),
        )
        .await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["active"], "server");
    stopped(&mut server).await;
    let role: Value = serde_json::from_slice(&fs::read(server.path(ROLE)).unwrap()).unwrap();
    assert_eq!(role["parent"], old.switch);
    assert_eq!(role["base"], "latest");
    assert_eq!(fs::read_to_string(&log).unwrap(), text);
    assert_eq!(
        fs::read_to_string(codex.join("turn.jsonl")).unwrap(),
        "{}\n"
    );
    assert_eq!(fs::metadata(codex.join("empty.jsonl")).unwrap().len(), 0);
    assert_eq!(fs::read_to_string(outside).unwrap(), "outside");

    let server = restart_paired(&mut server, "server", &mac.url(""));
    let runs = server.json::<Value>("/api/interrupted").await;
    assert_eq!(runs[0]["messages"][0]["text"], "pending");
    let mut ws = server.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "continue here").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    assert!(read_trimmed(&server.path("args")).contains("--resume"));
    assert_eq!(server.times_sent("continue here"), 1);
    for text in ["overdue", "missed repeat", "pending"] {
        assert_eq!(server.times_sent(text), 0);
    }
    let jobs = server.json::<Vec<Job>>("/api/jobs").await;
    assert!(jobs.iter().all(|j| j.overdue));
    for job in jobs {
        let path = format!("/api/jobs/{}/overdue", job.id);
        let decision = json!({"at_ms":job.next_ms,"send":job.id==1});
        assert_eq!(
            server
                .call(TOKEN, Method::POST, &path, decision.clone())
                .await
                .0,
            200
        );
        assert_ne!(
            server.call(TOKEN, Method::POST, &path, decision).await.0,
            200
        );
    }
    eventually(|| server.times_sent("overdue") == 1).await;
    assert_eq!(server.times_sent("missed repeat"), 0);
    assert!(server.job(2).await.next_ms.unwrap() > now_ms());
    let mut mac = restart_paired(&mut mac, "mac", &server.url(""));
    stopped(&mut mac).await;
    let mac = restart_paired(&mut mac, "mac", &server.url(""));
    assert_eq!(mac.get("/api/folders").await.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn takeover_refuses_disabled_busy_incomplete_or_incompatible_copies() {
    let (mac, off) = pair(prepare());
    assert_eq!(off.call(TOKEN, Method::POST, TAKE, json!({})).await.0, 400);
    let c = standby(prepare(), &mac.url(""));
    copy_note(&c, "one", "complete");
    let log = c.write_transcript("app", ID, &[]);
    fs::write(&log, "unfinished").unwrap();
    let lock = fs::File::open(c.path("control/lock")).unwrap();
    lock.lock().unwrap();
    let attempt = async || c.call(TOKEN, Method::POST, TAKE, json!({})).await;
    let (status, body) = timeout(Duration::from_secs(2), attempt()).await.unwrap();
    assert_eq!(status, 400);
    assert!(body["error"].as_str().unwrap().contains("lock"));
    drop(lock);
    copy_note(&c, "one", "applying");
    assert_eq!(attempt().await.0, 400);
    copy_note(&c, "one", "complete");
    fs::write(c.path("state/jobs.json"), r#"{"new_format":true}"#).unwrap();
    assert!(
        attempt().await.1["error"]
            .as_str()
            .unwrap()
            .contains("jobs.json")
    );
    assert!(!c.path(ROLE).exists() && !mac.path(ROLE).exists());
    assert_eq!(fs::read_to_string(log).unwrap(), "unfinished");
    assert!(!c.path("state/jobs.unreadable.json").exists());
}

#[tokio::test]
async fn takeover_asks_a_live_mac_for_a_final_copy_after_draining() {
    let mut mac = paired(
        prepare(),
        "mac",
        "127.0.0.1:0",
        &format!("http://{}", reserved_address()),
    );
    let mut server = standby(prepare(), &mac.url(""));
    copy_note(&server, "before", "complete");
    let mut ws = mac.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "queue").await;
    mac.wait_for_file("started").await;
    say(&mut ws, "still waiting", None).await;
    next_list(&mut ws).await;
    fs::create_dir_all(mac.path(".cockpit/standby")).unwrap();
    let script = mac.path(".cockpit/standby/copy.sh");
    fs::write(
        &script,
        format!(
            r#"#!/bin/sh
set -eu
test "$1" = --last
grep -q 'still waiting' state/active-runs.json
test -z "${{COCKPIT_PEER_KEY:-}}"
cd '{}'
printf '%s' '{{"state":"complete","copy":"last"}}' > home.json
printf '%s' '{{"copy":"last"}}' > status.json
"#,
            server.path("control").display()
        ),
    )
    .unwrap();
    fs::set_permissions(script, fs::Permissions::from_mode(0o700)).unwrap();
    let (status, reply) = server.call(TOKEN, Method::POST, TAKE, json!({})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["active"], "server");
    stopped(&mut mac).await;
    stopped(&mut server).await;
    let role =
        |c: &Cockpit| serde_json::from_slice::<Value>(&fs::read(c.path(ROLE)).unwrap()).unwrap();
    assert_eq!(role(&mac)["switch"], role(&server)["switch"]);
    assert_eq!(role(&server)["base"], "last");
}

mod alert;
mod returning;

#[tokio::test]
async fn a_mac_with_take_over_switched_off_never_yields() {
    let address = reserved_address();
    let home = prepare();
    let mac = Cockpit::start_with(
        home,
        &[
            ("COCKPIT_HOST", "mac"),
            ("COCKPIT_ROLE_FILE", ROLE),
            ("COCKPIT_PEER_URL", &format!("http://{address}")),
            ("COCKPIT_PEER_KEY", MAC),
            ("COCKPIT_PEER_SEND_KEY", SERVER),
        ],
    );
    let server_home = prepare();
    let role = switch(
        &server_home.path().join(ROLE),
        None,
        HostKind::Server,
        Phase::Active,
        Some("copy".into()),
    )
    .unwrap();
    let _server = paired(server_home, "server", &address, &mac.url(""));
    let start = Instant::now();
    while mac.json::<Value>("/api/host").await["peer_last_seen_ms"].is_null() {
        assert!(start.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (status, reply) = mac.call(MAC, Method::POST, DOWN, json!(role)).await;
    assert_eq!(status, 409, "{reply}");
    assert!(reply["error"].as_str().unwrap().contains("switched off"));
    let info = mac.json::<Value>("/api/host").await;
    assert_eq!(info["active"], "mac");
    assert!(!mac.path(ROLE).exists());
}
