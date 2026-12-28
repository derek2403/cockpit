use super::*;
use protocol::{Agent, BrainTask};

mod board;
mod clusters;
mod planning;
mod tools;

async fn post(cockpit: &Cockpit, body: Value) -> reqwest::Response {
    cockpit
        .http
        .post(cockpit.url("/api/brain"))
        .bearer_auth(TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap()
}

async fn action(cockpit: &Cockpit, body: Value) -> BrainTask {
    post(cockpit, body)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn create(cockpit: &Cockpit) -> String {
    let room = action(
        cockpit,
        json!({"type":"create","folder":"app","title":"Checkout","goal":"Run tests"}),
    )
    .await;
    assert_eq!(room.title, "Checkout");
    assert_eq!(room.goal, "Run tests");
    assert!(!room.done && room.members.is_empty());
    room.id
}

fn attach(room: &str, chat: &str) -> Value {
    json!({"type":"attach","id":room,"session_id":chat,"name":"Developer"})
}
fn remove(room: &str, chat: &str) -> Value {
    json!({"type":"remove","id":room,"session_id":chat})
}

#[tokio::test]
async fn membership_survives_restart_and_removing_keeps_the_chat() {
    let cockpit = Cockpit::start();
    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    let id = create(&cockpit).await;
    while next_event(&mut events).await != DashboardEvent::BrainChanged {}
    let path = cockpit.path("state/brain.json");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let room = action(&cockpit, attach(&id, ID)).await;
    assert_eq!(room.members[0].session_id, ID);
    assert_eq!(room.members[0].agent, Agent::Claude);
    let room = action(&cockpit, json!({"type":"set_done","id":id,"done":true})).await;
    let cockpit = cockpit.restart();
    assert!(room.done);
    assert_eq!(cockpit.json::<Vec<BrainTask>>("/api/brain").await, [room]);
    let denied = post(
        &cockpit,
        json!({"type":"invite","id":id,"name":"Extra","agent":"claude","message":"no"}),
    )
    .await;
    assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
    assert!(!cockpit.path("args").exists());
    let reopened = action(&cockpit, json!({"type":"set_done","id":id,"done":false})).await;
    assert!(!reopened.done);
    assert!(action(&cockpit, remove(&id, ID)).await.members.is_empty());
    let mut chat = cockpit.chat(ID).await;
    idle_hello(&mut chat).await;
    prompt(&mut chat, "app", "again").await;
    assert_eq!(done(&whole_run(&mut chat).await), (false, false));
    let closed = cockpit
        .http
        .delete(cockpit.url("/api/folders/app"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert!(closed.status().is_success());
    assert!(
        cockpit
            .json::<Vec<BrainTask>>("/api/brain")
            .await
            .is_empty()
    );
    assert!(
        cockpit
            .json::<Vec<protocol::AgentSnapshot>>("/api/agents")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn validates_the_chat_and_serializes_two_devices() {
    let cockpit = Cockpit::start();
    let id = create(&cockpit).await;
    let other = create(&cockpit).await;
    for bad in [
        attach(&id, "5b1f7c3e-0c5e-4d83-9f0a-6a5b1d1c9e10"),
        attach(&id, &uuid::Uuid::new_v4().to_string()),
        json!({"type":"invite","id":id,"name":"x","agent":"claude","options":{"model":"--bad"},"message":"hi"}),
        json!({"type":"invite","id":id,"name":"x","agent":"codex","message":"hi"}),
        json!({"type":"invite","id":id,"name":"x","agent":"claude","message":" "}),
    ] {
        assert_eq!(post(&cockpit, bad).await.status(), StatusCode::BAD_REQUEST);
    }
    assert!(!cockpit.path("args").exists());
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    assert_eq!(
        post(&cockpit, attach(&id, ID)).await.status(),
        StatusCode::BAD_REQUEST
    );
    fs::write(cockpit.path("go"), "").unwrap();
    whole_run(&mut ws).await;
    let (a, b) = tokio::join!(
        post(&cockpit, attach(&id, ID)),
        post(&cockpit, attach(&other, ID))
    );
    assert_ne!(a.status().is_success(), b.status().is_success());
    let saved: Vec<BrainTask> = cockpit.json("/api/brain").await;
    assert_eq!(saved.iter().map(|r| r.members.len()).sum::<usize>(), 1);
}

#[tokio::test]
async fn claude_members_start_in_plan_and_cannot_leak_into_editing() {
    let cockpit = Cockpit::start();
    let id = create(&cockpit).await;
    action(&cockpit, attach(&id, ID)).await;
    let room = action(
        &cockpit,
        json!({"type":"invite","id":id,"name":"Tests","agent":"claude",
        "options":{"model":"sonnet","effort":"medium"},"message":"ask plan"}),
    )
    .await;
    let child = &room.members[1].session_id;
    let mut ws = cockpit.chat(child).await;
    let asked = question(&mut ws).await;
    let args = fs::read_to_string(cockpit.path("args")).unwrap();
    assert!(args.contains("--model sonnet --effort medium --permission-mode plan"));
    assert_eq!(
        post(&cockpit, remove(&id, child)).await.status(),
        StatusCode::BAD_REQUEST
    );
    // Only the user lets it edit, and only for this run.
    answer(&mut ws, &asked.id, json!({"decision":"allow"})).await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    let configured = json!({"type":"configure","id":id,"session_id":child,"name":"Tests",
        "options":{"plan":true},"roles":[]});
    action(&cockpit, configured).await;
    prompt(&mut ws, "app", "ask plan").await;
    let asked = question(&mut ws).await;
    answer(&mut ws, &asked.id, json!({"decision":"allow"})).await;
    assert!(refused(&mut ws).await.1.contains("only plans"));
    answer(&mut ws, &asked.id, json!({"decision":"deny"})).await;
    whole_run(&mut ws).await;
    let configured = json!({"type":"configure","id":id,"session_id":child,"name":"Tests",
        "options":{},"roles":[]});
    action(&cockpit, configured).await;
    prompt(&mut ws, "app", "next").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    assert!(
        fs::read_to_string(cockpit.path("args"))
            .unwrap()
            .contains("--permission-mode plan")
    );
    action(&cockpit, remove(&id, ID)).await;
    prompt(&mut ws, "app", "now edit").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    assert!(
        !fs::read_to_string(cockpit.path("args"))
            .unwrap()
            .contains("--permission-mode plan")
    );
}

async fn finished(events: &mut Ws, id: &str) {
    loop {
        if let DashboardEvent::RunFinished {
            session_id,
            is_error,
            ..
        } = next_event(events).await
        {
            assert_eq!(session_id, id);
            assert!(!is_error);
            break;
        }
    }
}

#[tokio::test]
async fn codex_members_have_distinct_chats_and_a_read_only_reviewer() {
    let cockpit = Cockpit::with_codex();
    let id = create(&cockpit).await;
    let (existing, _) = cockpit.codex_chat().await;
    let first = action(&cockpit, attach(&id, &existing)).await;
    assert_eq!(first.members[0].agent, Agent::Codex);
    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    let room = action(
        &cockpit,
        json!({"type":"invite","id":id,"name":"Reviewer","agent":"codex",
        "options":{"model":"large","effort":"xhigh"},"message":"brain review"}),
    )
    .await;
    let reviewer = &room.members[1].session_id;
    assert_ne!(reviewer, &existing);
    assert_eq!(room.members[1].agent, Agent::Codex);
    finished(&mut events, reviewer).await;
    let mut ws = cockpit.chat(reviewer).await;
    idle_hello(&mut ws).await;
    let image = cockpit.upload(PNG).await;
    send(&mut ws,json!({"type":"prompt","folder":"app","text":"picture","images":[image],"options":{"plan":false}})).await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    action(&cockpit, remove(&id, reviewer)).await;
    prompt(&mut ws, "app", "limited").await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
}

#[tokio::test]
async fn a_failed_save_cannot_start_an_unrestricted_chat() {
    let cockpit = Cockpit::with_codex();
    let id = create(&cockpit).await;
    let (existing, _) = cockpit.codex_chat().await;
    let saved = action(&cockpit, attach(&id, &existing)).await;
    let path = cockpit.path("state/brain.json");
    fs::rename(&path, cockpit.path("state/brain.bak")).unwrap();
    fs::create_dir(&path).unwrap();
    let invite = json!({"type":"invite","id":id,"name":"Tests","agent":"claude","message":"hi"});
    assert_eq!(
        post(&cockpit, invite.clone()).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(!cockpit.path("args").exists());
    assert_eq!(cockpit.json::<Vec<BrainTask>>("/api/brain").await, [saved]);
    fs::remove_dir(path).unwrap();
    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    let mixed = action(&cockpit, invite).await;
    assert_eq!(mixed.members[1].agent, Agent::Claude);
    finished(&mut events, &mixed.members[1].session_id).await;
    assert!(
        fs::read_to_string(cockpit.path("args"))
            .unwrap()
            .contains("--permission-mode plan")
    );
    assert_eq!(fs::read_to_string(cockpit.path("prompt")).unwrap(), "hi");
}

#[tokio::test]
async fn a_finished_task_takes_its_chats_along_when_deleted() {
    let cockpit = Cockpit::start();
    let id = create(&cockpit).await;
    let cluster = json!({"type":"cluster","id":id,"name":"Setup docs","agent":"claude"});
    let task = action(&cockpit, cluster).await;
    let first = task.members[0].session_id.clone();
    let cluster = json!({"type":"cluster","id":id,"name":"Never used","agent":"claude"});
    action(&cockpit, cluster).await;
    let mut ws = cockpit.chat(&first).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "write the setup guide").await;
    whole_run(&mut ws).await;
    let chats = || cockpit.json::<Vec<SessionSummary>>("/api/folders/app/sessions");
    let listed = chats().await;
    assert_eq!(listed.len(), 1);
    // It is called what the user called it, not what it was told first.
    assert!(listed[0].in_task && listed[0].title == "Setup docs");
    let renamed = cockpit
        .http
        .put(cockpit.url(&format!("/api/sessions/{first}/title")))
        .bearer_auth(TOKEN)
        .json(&json!({"title":"Guide"}))
        .send()
        .await
        .unwrap();
    assert!(renamed.status().is_success());
    assert_eq!(chats().await[0].title, "Guide");

    let clusters = json!({"type":"delete_clusters","id":id});
    let refused = post(&cockpit, clusters.clone()).await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    action(&cockpit, json!({"type":"set_done","id":id,"done":true})).await;
    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    let busy = post(&cockpit, clusters.clone()).await;
    assert!(
        busy.text()
            .await
            .unwrap()
            .contains("Guide is still working")
    );
    assert_eq!(chats().await.len(), 1);
    fs::write(cockpit.path("go"), "").unwrap();
    whole_run(&mut ws).await;

    let task = action(&cockpit, clusters).await;
    assert!(task.members.is_empty() && task.done);
    assert!(chats().await.is_empty());
    action(&cockpit, json!({"type":"delete","id":id})).await;
    assert!(
        cockpit
            .json::<Vec<BrainTask>>("/api/brain")
            .await
            .is_empty()
    );
}
