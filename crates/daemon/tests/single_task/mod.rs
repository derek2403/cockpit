use super::*;

async fn stop(cockpit: &Cockpit, id: &str, key: &str) -> StatusCode {
    cockpit
        .http
        .post(cockpit.url(&format!("/api/sessions/{id}/tasks/stop")))
        .bearer_auth(TOKEN)
        .json(key)
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn claude_stops_an_agent_and_a_command_separately() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "separate").await;
    assert!(at_work(&mut ws, "t1 t2").await.iter().all(|t| t.can_stop));
    assert!(stop(&cockpit, ID, "a1").await.is_client_error());
    assert!(stop(&cockpit, ID, "t1").await.is_success());
    at_work(&mut ws, "t2").await;
    assert!(stop(&cockpit, ID, "t1").await.is_client_error());
    assert!(stop(&cockpit, ID, "t2").await.is_success());
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
}

#[tokio::test]
async fn codex_interrupts_only_the_child_turn() {
    let cockpit = Cockpit::with_codex();
    let (id, mut ws) = cockpit.codex_chat().await;
    prompt(&mut ws, "app", "agents").await;
    while !at_work(&mut ws, "child second").await[0].can_stop {}
    assert!(stop(&cockpit, &id, "second").await.is_client_error());
    assert!(stop(&cockpit, &id, "child").await.is_success());
    at_work(&mut ws, "second").await;
    send(&mut ws, json!({"type":"abort"})).await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, true));
}

async fn tell(c: &Cockpit, id: &str, key: &str, text: &str) -> StatusCode {
    c.http
        .post(c.url(&format!("/api/sessions/{id}/child")))
        .bearer_auth(TOKEN)
        .json(&json!({"key":key,"text":text}))
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn codex_child_has_its_own_turn_and_parent_approvals() {
    let c = Cockpit::with_codex();
    let (id, mut ws) = c.codex_chat().await;
    prompt(&mut ws, "app", "agents").await;
    while !at_work(&mut ws, "child second").await[0].can_stop {}
    let url = format!("/api/sessions/{id}/child?folder=app&key=");
    assert!(
        c.get(&format!("{url}unrelated"))
            .await
            .status()
            .is_client_error()
    );
    assert!(
        tell(&c, &id, "unrelated", "ignored")
            .await
            .is_client_error()
    );
    assert!(tell(&c, &id, "child", "one\ntwo").await.is_success());
    let q = question(&mut ws).await;
    assert_eq!(q.agent.unwrap().key.as_deref(), Some("child"));
    answer(&mut ws, &q.id, json!({"decision":"allow"})).await;
    assert_eq!(closed(&mut ws).await.0, q.id);
    let child: protocol::ChildPage = c.json(&format!("{url}child")).await;
    assert!(child.can_send);
    assert!(
        matches!(&child.items[2].body, HistoryBody::ToolResult{content,..} if content=="folder")
    );
    assert!(matches!(&child.items[3].body, HistoryBody::User{text,..} if text=="one\ntwo"));
    assert!(matches!(&child.items[4].body, HistoryBody::Assistant{text} if text=="Child answer"));
    assert!(stop(&c, &id, "child").await.is_success());
    at_work(&mut ws, "second").await;
    assert!(tell(&c, &id, "child", "wake up").await.is_success());
    at_work(&mut ws, "child second").await;
    send(&mut ws, json!({"type":"abort"})).await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, true));
    let old: protocol::ChildPage = c.json(&format!("{url}child")).await;
    assert!(!old.can_send);
    assert_eq!(old.items, child.items);
    assert!(
        c.history(&id).await.items.iter().all(
            |item| !matches!(&item.body, HistoryBody::Assistant{text} if text=="Child answer")
        )
    );
}

#[tokio::test]
async fn claude_child_reads_its_sidechain_and_gets_the_exact_message() {
    let c = Cockpit::start();
    let mut ws = c.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "child").await;
    at_work(&mut ws, "t1").await;
    let url = format!("/api/sessions/{ID}/child?folder=app&key=t1");
    let page: protocol::ChildPage = c.json(&url).await;
    assert!(page.can_send);
    assert!(matches!(&page.items[0].body,HistoryBody::User{text,..} if text=="Check it"));
    let text = "Keep this \n and that.";
    assert!(tell(&c, ID, "t1", text).await.is_success());
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    let escaped = fs::read_to_string(c.path("relay")).unwrap();
    let sent: String = serde_json::from_str(&format!("\"{escaped}\"")).unwrap();
    let message = cockpit::messages::unwrap(&sent).unwrap();
    assert_eq!(message.text, text);
    assert_eq!(message.to.as_deref(), Some("t1"));
    let page: protocol::ChildPage = c.json(&url).await;
    assert!(!page.can_send);
    assert!(matches!(&page.items[1].body, HistoryBody::Assistant{text} if text=="Child answer"));
}

#[tokio::test]
async fn activity_alone_routes_descendants_and_keeps_their_history_links() {
    let c = Cockpit::with_codex();
    let (id, mut ws) = c.codex_chat().await;
    prompt(&mut ws, "app", "activities").await;
    let tasks = loop {
        let tasks = at_work(&mut ws, "child nested").await;
        if tasks.iter().all(|task| task.can_stop) {
            break tasks;
        }
    };
    assert_eq!(tasks[0].task.title, "scout");
    assert_eq!(tasks[0].task.model.as_deref(), Some("small"));
    assert_eq!(tasks[1].task.title, "reader");
    let mut late = c.chat(&id).await;
    assert_eq!(at_work(&mut late, "child nested").await, tasks);

    assert!(tell(&c, &id, "nested", "read this").await.is_success());
    let q = question(&mut ws).await;
    let agent = q.agent.unwrap();
    assert_eq!(agent.key.as_deref(), Some("nested"));
    assert_eq!(agent.title, "reader");
    answer(&mut ws, &q.id, json!({"decision":"allow"})).await;
    assert_eq!(closed(&mut ws).await.0, q.id);
    let path = format!("/api/sessions/{id}/child?folder=app&key=");
    let nested: protocol::ChildPage = c.json(&format!("{path}nested")).await;
    assert!(nested.can_send);
    assert!(
        matches!(&nested.items.last().unwrap().body,HistoryBody::User{text,..} if text=="read this")
    );

    // Neither end sends a turn/completed notification. The parent keeps running.
    assert!(stop(&c, &id, "nested").await.is_success());
    at_work(&mut ws, "child").await;
    say(&mut ws, "finish activity", None).await;
    let message = next_list(&mut ws).await.0.remove(0);
    change(&mut ws, "send_now", &message.id).await;
    at_work(&mut ws, "").await;
    assert!(stop(&c, &id, "child").await.is_client_error());

    send(&mut ws, json!({"type":"abort"})).await;
    let frames = whole_run(&mut late).await;
    assert_eq!(done(&frames), (false, true));
    assert!(text_of(&frames).is_empty());
    let root = c.history(&id).await;
    let links = |items: &[protocol::HistoryItem]| {
        items
            .iter()
            .filter_map(|row| match &row.body {
                HistoryBody::ToolUse { name, input, .. } if name == "subAgentActivity" => {
                    Some(input["children"].clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(links(&root.items), [json!(["child"])]);
    assert!(root.items.iter().any(|row|matches!(&row.body,HistoryBody::Task{task} if task.key=="child" && task.title=="scout")));
    let page: protocol::ChildPage = c.json(&format!("{path}child")).await;
    assert_eq!(links(&page.items), [json!(["nested"])]);
    let saved: protocol::ChildPage = c.json(&format!("{path}nested")).await;
    assert!(!saved.can_send);
    assert_eq!(saved.items, nested.items);
    assert!(
        c.get(&format!("{path}unrelated"))
            .await
            .status()
            .is_client_error()
    );
}

async fn snapshot(c: &Cockpit, id: &str) -> protocol::AgentSnapshot {
    let rows: Vec<protocol::AgentSnapshot> = c.json("/api/agents").await;
    rows.into_iter().find(|a| a.session_id == id).unwrap()
}

#[tokio::test]
async fn brain_keeps_nested_claude_transcripts_after_the_run() {
    let c = Cockpit::start();
    let mut events = c.ws("/ws/events").await;
    let mut ws = c.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "tree").await;
    at_work(&mut ws, "t1 t2").await;
    while !matches!(next_event(&mut events).await, DashboardEvent::AgentsChanged) {}
    let tree = snapshot(&c, ID).await;
    assert_eq!(tree.state, TaskState::Running);
    assert_eq!(tree.model.as_deref(), Some("claude-test-1"));
    assert_eq!(tree.children[1].parent.as_deref(), Some("t1"));
    fs::write(c.path("done"), "").unwrap();
    assert_eq!(done(&whole_run(&mut ws).await), (false, false));
    while !matches!(next_event(&mut events).await, DashboardEvent::AgentsChanged) {}
    let tree = snapshot(&c, ID).await;
    assert_eq!(tree.state, TaskState::Completed);
    assert!(
        tree.children
            .iter()
            .all(|c| c.task.state == TaskState::Completed && c.task.ended_at_ms.is_some())
    );
    let url = format!("/api/sessions/{ID}/child?folder=app&key=");
    let child: protocol::ChildPage = c.json(&format!("{url}t2")).await;
    assert!(!child.can_send);
    assert!(matches!(&child.items[0].body,HistoryBody::User{text,..} if text=="Inside job"));
    assert!(
        c.get(&format!("{url}inner"))
            .await
            .status()
            .is_client_error()
    );
}

#[tokio::test]
async fn brain_tracks_a_codex_grandchild_waiting_then_stopped() {
    let c = Cockpit::with_codex();
    let (id, mut ws) = c.codex_chat().await;
    prompt(&mut ws, "app", "activities").await;
    while !at_work(&mut ws, "child nested").await[1].can_stop {}
    assert!(tell(&c, &id, "nested", "check").await.is_success());
    let q = question(&mut ws).await;
    let tree = snapshot(&c, &id).await;
    assert!(tree.waiting);
    assert_eq!(tree.activity.as_deref(), Some("Working with subagents"));
    let nested = tree
        .children
        .iter()
        .find(|c| c.task.key == "nested")
        .unwrap();
    assert!(nested.waiting);
    assert_eq!(nested.parent.as_deref(), Some("child"));
    assert_eq!(
        tree.children
            .iter()
            .find(|c| c.task.key == "child")
            .unwrap()
            .task
            .model
            .as_deref(),
        Some("small")
    );
    answer(&mut ws, &q.id, json!({"decision":"allow"})).await;
    closed(&mut ws).await;
    assert!(stop(&c, &id, "nested").await.is_success());
    at_work(&mut ws, "child").await;
    let tree = snapshot(&c, &id).await;
    assert!(!tree.waiting);
    assert_eq!(
        tree.children
            .iter()
            .find(|c| c.task.key == "nested")
            .unwrap()
            .task
            .state,
        TaskState::Stopped
    );
    send(&mut ws, json!({"type":"abort"})).await;
    assert_eq!(done(&whole_run(&mut ws).await), (false, true));
}
