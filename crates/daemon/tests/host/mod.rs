use super::*;
use cockpit::host::{Phase, switch};
use protocol::HostKind;

const ROLE: &str = "control/role.json";

fn start(home: TempDir, host: &str) -> Cockpit {
    Cockpit::start_with(home, &[("COCKPIT_HOST", host), ("COCKPIT_ROLE_FILE", ROLE)])
}

async fn stopped(c: &mut Cockpit) {
    eventually(|| c.process.try_wait().unwrap().is_some()).await;
    assert!(c.process.wait().unwrap().success());
}

#[tokio::test]
async fn no_setting_leaves_either_host_active() {
    for host in ["mac", "server"] {
        let c = Cockpit::start_with(prepare(), &[("COCKPIT_HOST", host)]);
        assert_eq!(
            c.json::<Value>("/api/host").await,
            json!({
                "host":host, "active":host, "phase":"active", "at_ms":null, "status":null
            })
        );
        assert_eq!(c.get("/api/jobs").await.status(), StatusCode::OK);
        assert!(!c.path("control").exists());
    }
}

fn work_files(dir: &Path) -> HashMap<PathBuf, Vec<u8>> {
    let mut files = HashMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(work_files(&path));
        } else if !matches!(
            path.file_name().unwrap().to_str(),
            Some("devices.json" | "push.json" | "push-key.json")
        ) {
            files.insert(path.clone(), fs::read(path).unwrap());
        }
    }
    files
}

#[tokio::test]
async fn standby_leaves_due_jobs_uploads_and_unreadable_work_alone() {
    let home = prepare();
    let state = home.path().join("state");
    leave_jobs(
        home.path(),
        &[due(once("waiting prompt", now_ms() - 3600000))],
    );
    // Loading these stores would set the unreadable files aside.
    for name in ["previews.json", "brain.json", "prompts.json"] {
        fs::write(state.join(name), "invalid").unwrap();
    }
    fs::create_dir(state.join("uploads")).unwrap();
    let expired = state.join(format!("uploads/{ID}.png"));
    fs::File::create(&expired)
        .unwrap()
        .set_modified(UNIX_EPOCH)
        .unwrap();
    fs::write(home.path().join("ui/index.html"), "dashboard").unwrap();
    let before = work_files(&state);

    let mut c = start(home, "server");
    assert_eq!(c.get("/").await.text().await.unwrap(), "dashboard");
    assert_eq!(c.json::<Value>("/api/health").await["host"], "server");
    let info = c.json::<Value>("/api/host").await;
    assert_eq!(
        info,
        json!({"host":"server","active":"mac","phase":"active","at_ms":null,"status":null})
    );
    let (_, token) = c.new_device("phone").await;
    assert_eq!(
        c.call(&token, Method::GET, "/api/devices", Value::Null)
            .await
            .0,
        200
    );
    assert_eq!(c.get("/api/push").await.status(), StatusCode::OK);
    assert!(state.join("devices.json").exists());
    assert!(state.join("push-key.json").exists());

    let status = json!({"copy":"last","parts":{"projects":{"at":123}}});
    fs::write(c.path("control/status.json"), status.to_string()).unwrap();
    assert_eq!(c.json::<Value>("/api/host").await["status"], status);
    assert_eq!(
        c.http
            .get(c.url("/api/host"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for (method, path) in [
        (Method::GET, "/api/jobs"),
        (Method::POST, "/api/jobs/1/run"),
        (Method::POST, "/api/push/test"),
        (Method::GET, "/api/codex/models"),
        (Method::PUT, "/api/update"),
        (Method::POST, "/brain/mcp"),
        (Method::GET, "/files/ticket"),
        (Method::GET, "/api/anything"),
        (Method::POST, "/api/host"),
        (Method::POST, "/"),
        (Method::DELETE, "/api/devices/this"),
    ] {
        let (code, body) = c.call(TOKEN, method, path, Value::Null).await;
        assert_eq!(code, 409, "{path}");
        assert!(
            body["error"].as_str().unwrap().contains("the Mac"),
            "{body}"
        );
    }
    for path in ["/ws/events", "/ws/chat/abc", "/ws/terminal", "/ws/screen"] {
        assert_eq!(rejected(c.try_ws(path, Some(TOKEN), None).await), 409);
    }
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(c.times_sent("waiting prompt"), 0);
    assert_eq!(work_files(&state), before);
    assert!(!c.path(ROLE).exists());

    // A switch ends this process. Only the next daemon can pick up the job.
    let role = switch(
        &c.path(ROLE),
        None,
        HostKind::Server,
        Phase::Active,
        Some("last".into()),
    )
    .unwrap();
    stopped(&mut c).await;
    assert_eq!(work_files(&state), before);
    let home = std::mem::replace(&mut c.home, tempfile::tempdir().unwrap());
    let c = start(home, "server");
    assert_eq!(c.json::<Value>("/api/host").await["at_ms"], role.at_ms);
    eventually(|| c.times_sent("waiting prompt") == 1).await;
    eventually(|| !expired.exists()).await;
}

#[tokio::test]
async fn a_role_change_stops_an_active_mac_and_a_standby_mac() {
    let mut c = start(prepare(), "mac");
    let mut events = c.ws("/ws/events").await;
    let path = c.path(ROLE);
    let first = switch(
        &path,
        None,
        HostKind::Server,
        Phase::Returning,
        Some("copy".into()),
    )
    .unwrap();
    stopped(&mut c).await;
    is_cut(&mut events).await;
    let home = std::mem::replace(&mut c.home, tempfile::tempdir().unwrap());
    let mut c = start(home, "mac");
    assert_eq!(
        c.json::<Value>("/api/host").await,
        json!({
            "host":"mac","active":"server","phase":"returning","at_ms":first.at_ms,"status":null
        })
    );
    let blocked = c.get("/api/folders").await;
    assert_eq!(blocked.status(), StatusCode::CONFLICT);
    assert!(blocked.text().await.unwrap().contains("the server"));
    switch(
        &path,
        Some(&first.switch),
        HostKind::Server,
        Phase::Split,
        None,
    )
    .unwrap();
    stopped(&mut c).await;
}
