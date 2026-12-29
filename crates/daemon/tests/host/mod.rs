mod peer;

use super::*;
use cockpit::host::{Phase, switch};
use protocol::HostKind;

const ROLE: &str = "control/role.json";

fn start(home: TempDir, host: &str) -> Cockpit {
    Cockpit::start_with(home, &[("COCKPIT_HOST", host), ("COCKPIT_ROLE_FILE", ROLE)])
}

pub(super) async fn stopped(c: &mut Cockpit) {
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

    // The next daemon can list the missed job, but only the user may send it.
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
    let job = c.job(1).await;
    assert!(job.overdue);
    assert_eq!(c.times_sent("waiting prompt"), 0);
    let send = json!({"send":true,"at_ms":job.next_ms});
    assert_eq!(
        c.call(TOKEN, Method::POST, "/api/jobs/1/overdue", send)
            .await
            .0,
        200
    );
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

/// Hold the copy process's exclusive lock long enough for work to come due.
/// The monitor cannot see a new role until we publish it and let go.
pub(super) struct Handover(fs::File);

impl Handover {
    pub(super) fn begin(c: &Cockpit) -> Self {
        let file = fs::File::options()
            .write(true)
            .open(c.path("control/lock"))
            .unwrap();
        file.lock().unwrap();
        Self(file)
    }

    pub(super) fn finish(self, c: &Cockpit) {
        let next = json!({
            "active":"server","switch":uuid::Uuid::new_v4(),"parent":null,
            "base":null,"phase":"active","at_ms":now_ms(),"earlier":[]
        });
        cockpit::state::write_private(&c.path(ROLE), &serde_json::to_vec(&next).unwrap()).unwrap();
        drop(self.0);
    }
}

#[tokio::test]
async fn handover_keeps_a_newly_due_prompt_for_the_next_host() {
    let mut c = start(prepare(), "mac");
    let at = now_ms() + 1200;
    c.save_job(once("due during switch", at)).await;
    let jobs = c.path("state/jobs.json");
    let before = fs::read(&jobs).unwrap();
    let switch = Handover::begin(&c);
    eventually(|| now_ms() > at + 300).await;
    assert_eq!(fs::read(&jobs).unwrap(), before);
    switch.finish(&c);
    stopped(&mut c).await;
    assert_eq!(fs::read(jobs).unwrap(), before);
    assert_eq!(c.times_sent("due during switch"), 0);
}

async fn start_saved_command(c: &Cockpit) -> (u64, String) {
    let path = "/api/folders/app/run";
    let (status, page) = c
        .call(
            TOKEN,
            Method::PUT,
            path,
            json!({"revision":0,"commands":[
                {"id":0,"name":"wait","command":"echo $$ > ~/command.pid && sleep 90"}
            ]}),
        )
        .await;
    assert_eq!(status, 200, "{page}");
    let id = page["commands"][0]["id"].as_u64().unwrap();
    let (status, page) = c
        .call(TOKEN, Method::POST, path, json!({"type":"start","id":id}))
        .await;
    assert_eq!(status, 200, "{page}");
    eventually(|| !read_trimmed(&c.path("command.pid")).is_empty()).await;
    let command = read_trimmed(&c.path("command.pid"));
    (id, command)
}

#[tokio::test]
async fn handover_ends_the_turn_terminal_and_saved_command_and_saves_results() {
    let mut c = start(prepare(), "mac");
    let mut ws = c.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hold").await;
    c.wait_for_file("started").await;
    let (mut terminal, _) = c.terminal().await;
    let shell = c.run_in(&mut terminal, "sleep 90").await;
    let (id, command) = start_saved_command(&c).await;
    assert!(alive(&shell) && alive(&command));
    switch(&c.path(ROLE), None, HostKind::Server, Phase::Active, None).unwrap();
    assert_eq!(done(&whole_run(&mut ws).await), (false, true));
    stopped(&mut c).await;
    assert!(!alive(&shell) && !alive(&command));
    let saved = |name| serde_json::from_slice::<Value>(&fs::read(c.path(name)).unwrap()).unwrap();
    assert_eq!(saved("state/flags.json")[ID]["flag"], "failed");
    let runs = saved("state/run.json");
    let last = &runs[c.path("Developer/app").to_str().unwrap()]["results"][id.to_string()];
    assert_eq!(last["stopped"], true, "{runs}");
    assert!(last["ended_ms"].is_number());
}

#[tokio::test]
async fn handover_does_not_publish_an_upload_already_in_progress() {
    let mut c = start(prepare(), "mac");
    let dir = c.path("Developer/app");
    let mut stream = TcpStream::connect(&c.address).await.unwrap();
    let head = format!(
        "POST /api/files/upload?path={}&name=late HTTP/1.1\r\nhost: x\r\n\
         authorization: Bearer {TOKEN}\r\nconnection: close\r\ncontent-length: 8\r\n\r\nsome",
        dir.display()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let temporary = || {
        fs::read_dir(&dir).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".cockpit-upload-")
        })
    };
    eventually(temporary).await;
    let change = Handover::begin(&c);
    stream.write_all(b"more").await.unwrap();
    change.finish(&c);
    let mut reply = String::new();
    timeout(PATIENCE, stream.read_to_string(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.starts_with("HTTP/1.1 409"), "{reply}");
    stopped(&mut c).await;
    assert!(!dir.join("late").exists());
    assert!(!temporary());
}

#[tokio::test]
async fn without_a_role_setting_a_nearby_role_file_has_no_effect() {
    let c = Cockpit::start();
    switch(&c.path(ROLE), None, HostKind::Server, Phase::Active, None).unwrap();
    let mut chat = c.chat(ID).await;
    idle_hello(&mut chat).await;
    prompt(&mut chat, "app", "ordinary work").await;
    assert_eq!(done(&whole_run(&mut chat).await), (false, false));
    assert_eq!(c.times_sent("ordinary work"), 1);
}
