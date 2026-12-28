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
        plan.memory
            .iter()
            .all(|note| note.unread && note.author_session.is_some())
    );
    assert!(
        plan.memory
            .iter()
            .all(|note| note.source.contains("session "))
    );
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
    assert!(cockpit.path("fake/brain-tools").exists());
    assert!(cockpit.path("fake/brain-unloaded").exists());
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
    let deleted = view(&cockpit, &id).await;
    assert!(deleted.memory.is_empty());
    assert_eq!(deleted.deleted_memory.len(), 1);
    submit(
        &cockpit,
        json!({"type":"forget","id":id,"scope":"project","note_id":note.id,"deleted":false}),
    )
    .await;
    assert_eq!(view(&cockpit, &id).await.memory.len(), 1);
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
async fn task_rules_and_notes_keep_history_and_scope() {
    let cockpit = Cockpit::start();
    let id = create(&cockpit).await;
    let added = submit(
        &cockpit,
        json!({"type":"add","id":id,"scope":"task","kind":"contract","text":"Task contract v1"}),
    )
    .await;
    let note = added.task_memory[0].clone();
    assert_eq!(note.kind, protocol::PlanNoteKind::Contract);
    assert!(!note.unread);
    let edited = submit(&cockpit, json!({"type":"edit","id":id,"scope":"task","note_id":note.id,"kind":"problem","text":"Task contract v2"})).await;
    assert_eq!(edited.task_memory[0].history.len(), 1);
    assert_eq!(edited.task_memory[0].history[0].text, "Task contract v1");
    let reverted = submit(
        &cockpit,
        json!({"type":"revert","id":id,"scope":"task","note_id":note.id,"revision":0}),
    )
    .await;
    assert_eq!(reverted.task_memory[0].text, "Task contract v1");
    let rules = submit(
        &cockpit,
        json!({"type":"rule","id":id,"text":"Ask before publishing."}),
    )
    .await;
    assert_eq!(rules.rules.len(), 1);
    let pushed = submit(
        &cockpit,
        json!({"type":"push_blocked","id":id,"blocked":true}),
    )
    .await;
    assert!(pushed.push_blocked);
    assert_eq!(view(&cockpit, &id).await, pushed);
}

#[tokio::test]
async fn claude_project_notes_are_previewed_then_approved_one_at_a_time() {
    let cockpit = Cockpit::start();
    let id = create(&cockpit).await;
    let project = cockpit.path("Developer/app");
    fs::create_dir_all(&project).unwrap();
    let encoded: String = project
        .to_string_lossy()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    let memory = cockpit.path(&format!("cc/projects/{encoded}/memory"));
    fs::create_dir_all(&memory).unwrap();
    fs::write(
        memory.join("MEMORY.md"),
        "Keep API changes backward compatible.",
    )
    .unwrap();
    fs::write(memory.join("secret.txt"), "skip this").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(memory.join("MEMORY.md"), memory.join("linked.md")).unwrap();

    let candidates: Vec<serde_json::Value> = cockpit
        .json(&format!("/api/brain/claude-notes?id={id}"))
        .await;
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0]["name"], "MEMORY.md");
    assert_eq!(
        candidates[0]["text"],
        "Keep API changes backward compatible."
    );
    let imported = submit(&cockpit, json!({"type":"add","id":id,"scope":"project","text":candidates[0]["text"],"source":"Claude Code · MEMORY.md"})).await;
    assert_eq!(imported.memory.len(), 1);
    assert_eq!(imported.memory[0].source, "Claude Code · MEMORY.md");
    assert_eq!(imported.memory[0].author, "You");
}

#[tokio::test]
async fn restoring_global_rules_still_obeys_the_size_limit() {
    let cockpit = Cockpit::start();
    let id = create(&cockpit).await;
    let first = "a".repeat(500);
    let second = "b".repeat(300);
    submit(&cockpit, json!({"type":"rule","id":id,"text":first})).await;
    let plan = submit(&cockpit, json!({"type":"rule","id":id,"text":second})).await;
    let first_id = plan.rules[0].id.clone();
    submit(
        &cockpit,
        json!({"type":"forget","id":id,"scope":"rules","note_id":first_id,"deleted":true}),
    )
    .await;
    submit(
        &cockpit,
        json!({"type":"rule","id":id,"text":"c".repeat(500)}),
    )
    .await;
    assert_eq!(
        change(
            &cockpit,
            json!({"type":"forget","id":id,"scope":"rules","note_id":first_id,"deleted":false})
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST,
    );
}

#[tokio::test]
async fn a_planning_round_never_waits_for_an_approval() {
    let cockpit = Cockpit::start();
    let id = create(&cockpit).await;
    action(&cockpit, attach(&id, ID)).await;
    let mut chat = cockpit.chat(ID).await;
    idle_hello(&mut chat).await;
    for (at, text) in ["ask plan", "ask edit"].into_iter().enumerate() {
        submit(
            &cockpit,
            json!({"type":"send","id":id,"sessions":[ID],"text":text}),
        )
        .await;
        assert_eq!(done(&whole_run(&mut chat).await), (false, false));
        assert!(read_trimmed(&cockpit.path("args")).contains("--permission-mode plan"));
        let plan = settled(&cockpit, &id).await;
        assert_eq!(plan.messages[2 * at + 1].state, PlanState::Done);
    }
    let answers = read_trimmed(&cockpit.path("answers"));
    assert!(answers.contains("Nobody approves a plan") && answers.contains("only plans"));
    assert!(!answers.contains("allow"));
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

#[tokio::test]
async fn clusters_of_a_finished_task_leave_a_summary_and_their_chats_go() {
    let cockpit = Cockpit::with_codex();
    cockpit.write_chat("app", ID);
    let id = create(&cockpit).await;
    action(&cockpit, attach(&id, ID)).await;
    let codex = cockpit.external_chat().await.session_id;
    let api = json!({"type":"attach","id":id,"session_id":codex,"name":"API"});
    action(&cockpit, api).await;
    let unused = json!({"type":"cluster","id":id,"name":"Unused","agent":"claude"});
    action(&cockpit, unused).await;
    let chats = async || {
        let all: Vec<SessionSummary> = cockpit.json("/api/folders/app/sessions").await;
        all.into_iter().filter(|c| c.in_task).count()
    };
    assert_eq!(chats().await, 2);

    // Without a summary nothing is lost.
    let pause = |provider: &str, enabled: bool| json!({"type":"set_provider_enabled","provider":provider,"enabled":enabled});
    for provider in ["claude", "codex"] {
        super::board::usage(&cockpit, pause(provider, false)).await;
    }
    let close = json!({"type":"close","id":id});
    let task = action(&cockpit, close.clone()).await;
    assert!(task.done && task.done_at_ms.is_some() && task.members.len() == 2);
    let plan = settled(&cockpit, &id).await;
    assert_eq!(plan.messages.len(), 3);
    assert!(
        plan.messages[1..]
            .iter()
            .all(|m| m.state == PlanState::Failed)
    );
    assert_eq!(chats().await, 2);

    for provider in ["claude", "codex"] {
        super::board::usage(&cockpit, pause(provider, true)).await;
    }
    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    action(&cockpit, close.clone()).await;
    let mut ended = 0;
    while ended < 2 {
        if let DashboardEvent::RunFinished { quiet, .. } = next_event(&mut events).await {
            assert!(quiet);
            ended += 1;
        }
    }
    let gone = async || {
        let tasks: Vec<BrainTask> = cockpit.json("/api/brain").await;
        tasks[0].done && tasks[0].members.is_empty()
    };
    for _ in 0..100 {
        if gone().await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(gone().await, "{:?}", view(&cockpit, &id).await);
    assert_eq!(chats().await, 0);
    let plan = view(&cockpit, &id).await;
    assert_eq!(plan.messages.len(), 6);
    assert!(
        plan.messages[4..]
            .iter()
            .all(|m| m.state == PlanState::Done && m.closing && !m.text.is_empty())
    );
    // Again, with nobody left to ask.
    action(&cockpit, close).await;
    assert_eq!(view(&cockpit, &id).await, plan);
}
