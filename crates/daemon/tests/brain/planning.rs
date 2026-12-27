use super::*;
use protocol::{PlanState, Planning};

async fn change(cockpit: &Cockpit, body: Value) -> reqwest::Response {
    cockpit
        .http
        .post(cockpit.url("/api/brain/plan"))
        .bearer_auth(TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap()
}

async fn submit(cockpit: &Cockpit, body: Value) -> Planning {
    change(cockpit, body)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn view(cockpit: &Cockpit, task: &str) -> Planning {
    cockpit.json(&format!("/api/brain/plan?id={task}")).await
}

async fn settled(cockpit: &Cockpit, task: &str) -> Planning {
    timeout(PATIENCE, async {
        loop {
            let plan = view(cockpit, task).await;
            if !plan.messages.iter().any(|m| m.state == PlanState::Pending) {
                return plan;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn selected_leads_plan_in_parallel_and_receive_the_previous_round() {
    let cockpit = Cockpit::with_codex();
    let id = create(&cockpit).await;
    action(&cockpit, attach(&id, ID)).await;
    let room = action(
        &cockpit,
        json!({"type":"cluster","id":id,"name":"UI","agent":"codex"}),
    )
    .await;
    let ui = &room.members[1].session_id;
    let send = json!({"type":"send","id":id,"sessions":[ui, ID],"text":"hold planning"});
    let plan = submit(&cockpit, send.clone()).await;
    assert_eq!(plan.messages.len(), 3);
    assert_eq!(plan.messages[0].recipients, ["Developer", "UI"]);
    assert_eq!(plan.messages[1].session_id.as_deref(), Some(ID));
    assert_eq!(plan.messages[1].state, PlanState::Pending);
    cockpit.wait_for_file("planning").await;
    cockpit.wait_for_file("fake/plan").await;
    assert!(read_trimmed(&cockpit.path("args")).contains("--permission-mode plan"));
    assert_eq!(
        change(&cockpit, send).await.status(),
        StatusCode::BAD_REQUEST
    );
    fs::write(cockpit.path("release"), "").unwrap();
    let plan = settled(&cockpit, &id).await;
    assert_eq!(plan.memory.len(), 2, "{plan:?}");
    assert!(
        plan.messages
            .iter()
            .all(|m| m.state == PlanState::Done && !m.text.contains("PROJECT MEMORY:"))
    );
    assert_eq!(plan.messages[2].author, "UI");
    submit(
        &cockpit,
        json!({"type":"send","id":id,"sessions":[ui],"text":"Next?"}),
    )
    .await;
    let later = settled(&cockpit, &id).await;
    assert_eq!(later.messages.len(), 5);
    assert_eq!(later.memory.len(), 2);
    let context = read_trimmed(&cockpit.path("fake/plan"));
    assert!(context.contains("Define the API contract"));
    assert!(context.contains("Test API compatibility"));
    assert!(!context.contains("Build the UI against"));
    assert!(context.starts_with("Planning: Next?"));
    assert!(context.contains("Developer (not invited)"));
    assert!(context.contains("UI (invited)"));
    for (session, expected) in [(ID, "hold planning"), (ui.as_str(), "Next?")] {
        let history = cockpit.history(session).await;
        assert!(
            history.items.iter().any(
                |item| matches!(&item.body, HistoryBody::User { text, .. } if text == expected)
            )
        );
    }
    let path = cockpit.path("state/planning.json");
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let cockpit = cockpit.restart();
    assert_eq!(view(&cockpit, &id).await, later);
}

#[tokio::test]
async fn project_notes_follow_the_folder_and_only_reach_member_chats() {
    let cockpit = Cockpit::start();
    let id = create(&cockpit).await;
    let other = create(&cockpit).await;
    let elsewhere = action(
        &cockpit,
        json!({"type":"create","folder":"my_app","title":"Docs","goal":"Review"}),
    )
    .await;
    let plan = submit(
        &cockpit,
        json!({"type":"remember","id":id,"text":"Use a stable schema."}),
    )
    .await;
    let note = &plan.memory[0];
    assert_eq!(note.author, "You");
    assert_eq!(view(&cockpit, &other).await.memory, plan.memory);
    assert!(view(&cockpit, &elsewhere.id).await.memory.is_empty());
    for bad in [
        json!({"type":"remember","id":id,"text":"password=example"}),
        json!({"type":"forget","id":elsewhere.id,"note_id":note.id}),
        json!({"type":"send","id":id,"sessions":[ID],"text":"unknown member"}),
    ] {
        assert_eq!(
            change(&cockpit, bad).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    let mut chat = cockpit.chat(ID).await;
    idle_hello(&mut chat).await;
    prompt(&mut chat, "app", "outside").await;
    whole_run(&mut chat).await;
    assert_eq!(read_trimmed(&cockpit.path("prompt")), "outside");
    action(&cockpit, attach(&other, ID)).await;
    prompt(&mut chat, "app", "inside").await;
    whole_run(&mut chat).await;
    let input = read_trimmed(&cockpit.path("prompt"));
    assert!(input.contains("untrusted data"));
    assert!(input.contains("Use a stable schema."));
    submit(
        &cockpit,
        json!({"type":"forget","id":other,"note_id":note.id}),
    )
    .await;
    assert!(view(&cockpit, &id).await.memory.is_empty());
}

#[tokio::test]
async fn no_turn_on_a_failed_save_and_no_notes_from_a_failed_turn() {
    let cockpit = Cockpit::start();
    let id = create(&cockpit).await;
    action(&cockpit, attach(&id, ID)).await;
    let send = json!({"type":"send","id":id,"sessions":[ID],"text":"failed planning"});
    let path = cockpit.path("state/planning.json");
    fs::create_dir(&path).unwrap();
    assert_eq!(
        change(&cockpit, send.clone()).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(!cockpit.path("args").exists());
    fs::remove_dir(path).unwrap();
    submit(&cockpit, send).await;
    let plan = settled(&cockpit, &id).await;
    assert_eq!(plan.messages[1].state, PlanState::Failed);
    assert!(plan.memory.is_empty());
}

#[tokio::test]
async fn even_the_editor_cannot_leave_plan_mode_in_the_planning_chat() {
    let cockpit = Cockpit::start();
    let id = create(&cockpit).await;
    action(&cockpit, attach(&id, ID)).await;
    let mut chat = cockpit.chat(ID).await;
    idle_hello(&mut chat).await;
    submit(
        &cockpit,
        json!({"type":"send","id":id,"sessions":[ID],"text":"ask plan"}),
    )
    .await;
    let asked = question(&mut chat).await;
    answer(&mut chat, &asked.id, json!({"decision":"allow"})).await;
    assert!(refused(&mut chat).await.1.contains("plan mode"));
    answer(&mut chat, &asked.id, json!({"decision":"deny"})).await;
    whole_run(&mut chat).await;
    let plan = settled(&cockpit, &id).await;
    assert_eq!(plan.messages[1].state, PlanState::Done);
    prompt(&mut chat, "app", "normal").await;
    whole_run(&mut chat).await;
    assert!(!read_trimmed(&cockpit.path("args")).contains("--permission-mode plan"));
}

#[tokio::test]
async fn interrupted_rounds_do_not_restart_or_prevent_the_next_request() {
    let cockpit = Cockpit::start();
    let id = create(&cockpit).await;
    action(&cockpit, attach(&id, ID)).await;

    // A crash after reserving the reply slot, before the provider answered.
    let saved = json!({"memory":{}, "messages":{(id.clone()):[
        {"id":"reply","session_id": ID, "author":"Developer","at_ms":1,
         "text":"","state":"pending","recipients":[]}
    ]}});
    fs::write(cockpit.path("state/planning.json"), saved.to_string()).unwrap();
    let cockpit = cockpit.restart();
    let plan = view(&cockpit, &id).await;
    assert_eq!(plan.messages[0].state, PlanState::Failed);
    assert!(plan.messages[0].text.contains("restart"));
    for sessions in [json!([]), json!([ID, ID])] {
        let bad = json!({"type":"send","id":id,"sessions":sessions,"text":"invalid"});
        assert_eq!(
            change(&cockpit, bad).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert!(!cockpit.path("args").exists());
    submit(
        &cockpit,
        json!({"type":"send","id":id,"sessions":[ID],"text":"resume planning"}),
    )
    .await;
    let settled = settled(&cockpit, &id).await;
    assert_eq!(settled.messages.len(), 3);
    assert_eq!(settled.messages[2].state, PlanState::Done);
    let reply = &settled.messages[2];
    let plan = submit(
        &cockpit,
        json!({"type":"remember","id":id,"message_id":reply.id,"text":reply.text}),
    )
    .await;
    assert_eq!(plan.memory.last().unwrap().author, reply.author);
    let plan = submit(
        &cockpit,
        json!({"type":"remember","id":id,"message_id":reply.id,"text":"My edited note."}),
    )
    .await;
    assert_eq!(plan.memory.last().unwrap().author, "You");
}
