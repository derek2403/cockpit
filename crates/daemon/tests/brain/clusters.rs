use super::*;

#[tokio::test]
async fn claude_roles_are_private_and_settings_survive_a_restart() {
    let cockpit = Cockpit::start();
    let id = create(&cockpit).await;
    let room = action(
        &cockpit,
        json!({"type":"cluster","id":id,"name":"API","agent":"claude",
            "options":{"model":"opus","effort":"high"},
            "roles":[{"name":"Writer","instructions":"Write unit tests","options":{"model":"sonnet","effort":"medium"}}]}),
    ).await;
    let lead = &room.members[0].session_id;
    assert!(!cockpit.path("args").exists());
    let cockpit = cockpit.restart();
    assert_eq!(
        cockpit.json::<Vec<BrainTask>>("/api/brain").await,
        std::slice::from_ref(&room)
    );
    let mut chat = cockpit.chat(lead).await;
    idle_hello(&mut chat).await;
    prompt(&mut chat, "app", "check").await;
    assert_eq!(done(&whole_run(&mut chat).await), (false, false));
    let args = fs::read_to_string(cockpit.path("args")).unwrap();
    assert!(args.contains("--model opus --effort high"));
    assert!(args.contains("--agents ") && !args.contains("Write unit tests"));
    let path = cockpit.path("roles.json");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let roles: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let writer = &roles["cockpit-role-1"];
    assert_eq!(writer["model"], "sonnet");
    assert!(
        writer["prompt"]
            .as_str()
            .unwrap()
            .contains("Write unit tests")
    );
    assert!(
        fs::read_to_string(cockpit.path("prompt"))
            .unwrap()
            .contains("cockpit-role-1")
    );
    let saved = action(
        &cockpit,
        json!({"type":"configure","id":id,"session_id":lead,"name":"Backend",
            "options":{"model":"haiku"},"roles":[]}),
    )
    .await;
    assert_eq!(&saved.members[0].session_id, lead);
    assert_eq!(saved.members[0].name, "Backend");
    prompt(&mut chat, "app", "again").await;
    assert_eq!(done(&whole_run(&mut chat).await), (false, false));
    let args = fs::read_to_string(cockpit.path("args")).unwrap();
    assert!(args.contains("--model haiku") && !args.contains("--agents"));
    let role_path = fs::read_to_string(cockpit.path("role-path")).unwrap();
    assert!(!std::path::Path::new(&role_path).exists());
}

#[tokio::test]
async fn server_refuses_a_codex_lead_with_a_read_only_role() {
    let cockpit = Cockpit::with_codex_settings(&[
        ("COCKPIT_HOST", "server"),
        ("CLAUDE_PERMISSION_MODE", "bypassPermissions"),
    ]);
    let id = create(&cockpit).await;
    let task = action(
        &cockpit,
        json!({
            "type":"cluster","id":id,"name":"Lead","agent":"codex",
            "roles":[{"name":"Reviewer","instructions":"Check the tests","may_edit":false}]
        }),
    )
    .await;
    let mut chat = cockpit.chat(&task.members[0].session_id).await;
    idle_hello(&mut chat).await;
    prompt(&mut chat, "app", "report access").await;
    sandbox_refused(&mut chat).await;
    assert!(!cockpit.path("fake/access").exists());
    assert!(!cockpit.path("fake/brain-tools").exists());
}

#[tokio::test]
async fn codex_turn_uses_the_lead_defaults_and_role_preferences() {
    let cockpit = Cockpit::with_codex();
    let id = create(&cockpit).await;
    let room = action(
        &cockpit,
        json!({"type":"cluster","id":id,"name":"UI","agent":"codex",
            "options":{"model":"large","effort":"xhigh"},
            "roles":[{"name":"Reviewer","instructions":"Check the tests","options":{"model":"small","effort":"medium"}}]}),
    ).await;
    let mut chat = cockpit.chat(&room.members[0].session_id).await;
    idle_hello(&mut chat).await;
    prompt(&mut chat, "app", "cluster settings test").await;
    assert_eq!(done(&whole_run(&mut chat).await), (false, false));
    assert!(cockpit.path("fake/roles-seen").exists());
}

#[tokio::test]
async fn invalid_roles_or_saves_for_another_task_leave_the_roster_unchanged() {
    let cockpit = Cockpit::start();
    let id = create(&cockpit).await;
    let other = create(&cockpit).await;
    let saved = action(&cockpit, attach(&id, ID)).await;
    for roles in [
        json!([{"name":" ","instructions":""}]),
        json!([{"name":"Tester","instructions":""},{"name":" tester ","instructions":""}]),
        json!([{"name":"Tester","instructions":"","options":{"model":"--unsafe"}}]),
        json!([{"name":"Tester","instructions":"x".repeat(1001)}]),
    ] {
        let bad = json!({"type":"configure","id":id,"session_id":ID,"name":"Bad","options":{},"roles":roles});
        assert_eq!(post(&cockpit, bad).await.status(), StatusCode::BAD_REQUEST);
    }
    let wrong =
        json!({"type":"configure","id":other,"session_id":ID,"name":"Bad","options":{},"roles":[]});
    assert_eq!(
        post(&cockpit, wrong).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(cockpit.json::<Vec<BrainTask>>("/api/brain").await[0], saved);
    assert!(!cockpit.path("args").exists());
}
