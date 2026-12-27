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
