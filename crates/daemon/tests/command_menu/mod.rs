use super::*;

#[tokio::test]
async fn a_limit_needs_an_explicit_cancellable_job_in_the_same_chat() {
    let cockpit = Cockpit::with_codex();
    for agent in ["claude", "codex"] {
        let (id, mut ws) = if agent == "codex" {
            cockpit.codex_chat().await
        } else {
            let mut ws = cockpit.chat(ID).await;
            idle_hello(&mut ws).await;
            (ID.to_owned(), ws)
        };
        prompt(
            &mut ws,
            "app",
            if agent == "codex" {
                "fail"
            } else {
                "usage exhausted"
            },
        )
        .await;
        let frames = whole_run(&mut ws).await;
        assert_eq!(done(&frames), (true, false));
        assert!(frames.iter().any(
            |f| matches!(&f.event,ChatEvent::Error{message} if message.contains("usage limit"))
        ));
        assert!(cockpit.jobs().await.is_empty());
        let mut wanted = once("Continue", now_ms() + 600_000);
        wanted["agent"] = json!(agent);
        wanted["session_id"] = json!(id);
        let job = cockpit.save_job(wanted).await;
        assert_eq!(job.session_id.as_deref(), Some(id.as_str()));
        cockpit
            .job_request(
                Method::DELETE,
                &format!("/api/jobs/{}", job.id),
                Value::Null,
            )
            .await;
        assert!(cockpit.jobs().await.is_empty());
    }
}

#[tokio::test]
async fn claude_advertises_commands_and_compacts_with_instructions() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "/context").await;
    let frames = whole_run(&mut ws).await;
    assert!(text_of(&frames).contains("Files 200 tokens"));
    let list: Value = cockpit.json("/api/folders/app/commands/claude").await;
    assert!(list["my-skill"].is_string() && list["clear"].is_string());
    assert!(list["shell"].is_null() && list["__internal"].is_null());
    prompt(&mut ws, "app", "/compact keep tests").await;
    let frames = whole_run(&mut ws).await;
    assert_eq!(contexts(&frames)[0].0, 333);
}

#[tokio::test]
async fn codex_skill_errors_can_be_retried_without_restarting_the_chat() {
    let cockpit = Cockpit::with_codex();
    let path = "/api/folders/app/commands/codex";
    let unavailable = cockpit.path("fake/skills-unavailable");
    fs::create_dir_all(unavailable.parent().unwrap()).unwrap();
    fs::write(&unavailable, "").unwrap();
    assert!(cockpit.get(path).await.status().is_client_error());
    fs::remove_file(unavailable).unwrap();
    let list: Value = cockpit.json(path).await;
    for &(name, label) in protocol::CHAT_COMMANDS {
        assert_eq!(list[name], label);
    }
    assert_eq!(list["audit"], "Check the tree");
}

#[tokio::test]
async fn codex_commands_attach_enabled_skills_and_compact_the_same_chat() {
    let cockpit = Cockpit::with_codex();
    let list: Value = cockpit.json("/api/folders/app/commands/codex").await;
    assert_eq!(list["audit"], "Check the tree");
    assert!(list["off"].is_null());
    let (_, mut ws) = cockpit.codex_chat().await;
    for text in ["/audit folder", "/not-here", "/compact"] {
        prompt(&mut ws, "app", text).await;
        let frames = whole_run(&mut ws).await;
        assert_eq!(done(&frames), (false, false));
        if text == "/compact" {
            assert_eq!(contexts(&frames), [(345, Some(2000))]);
        }
    }
}

#[tokio::test]
async fn review_choices_are_checked_and_sent_to_both_agents() {
    let cockpit = Cockpit::with_codex();
    cockpit.write_chat("app", ID);
    cockpit.git_in_app(&["init", "-q", "-b", "main"]);
    cockpit.git_in_app(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=test@example.org",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "base",
    ]);
    let sha = read_trimmed(&cockpit.path("Developer/app/.git/refs/heads/main"));
    let post = |value: Value| {
        cockpit
            .http
            .post(cockpit.url(&format!("/api/folders/app/sessions/{ID}/review")))
            .bearer_auth(TOKEN)
            .json(&value)
            .send()
    };
    for target in [
        json!({"type":"baseBranch","branch":"unknown"}),
        json!({"type":"commit","sha":"--help"}),
    ] {
        assert_eq!(
            post(json!({"agent":"codex","target":target}))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    let mut events = cockpit.ws("/ws/events").await;
    next(&mut events).await;
    for (agent, target, focus) in [
        ("codex", json!({"type":"baseBranch","branch":"main"}), ""),
        ("codex", json!({"type":"commit","sha":sha}), ""),
        (
            "codex",
            json!({"type":"baseBranch","branch":"main"}),
            "logging",
        ),
        (
            "claude",
            json!({"type":"commit","sha":&sha[..8]}),
            "logging",
        ),
    ] {
        let review: NewSession = post(json!({"agent":agent,"target":target,"focus":focus}))
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        loop {
            if let DashboardEvent::RunFinished {
                session_id,
                is_error,
                aborted,
                ..
            } = next_event(&mut events).await
            {
                assert_eq!(session_id, review.session_id);
                assert!(!is_error && !aborted);
                break;
            }
        }
        if agent == "codex" {
            let sent: Value =
                serde_json::from_str(&read_trimmed(&cockpit.path("fake/review-target"))).unwrap();
            if focus.is_empty() {
                assert_eq!(target, sent)
            } else {
                assert_eq!(sent["type"], "custom");
                let line = sent["instructions"].as_str().unwrap();
                assert!(line.contains("logging") && line.contains("main"));
            }
        } else {
            let sent = read_trimmed(&cockpit.path("prompt"));
            assert!(
                sent.starts_with("/code-review ")
                    && sent.contains(&sha)
                    && sent.contains("logging")
            );
        }
    }
}

#[tokio::test]
async fn collected_comments_remain_a_single_prompt_for_each_agent() {
    let cockpit = Cockpit::with_codex();
    let mut claude = cockpit.chat(ID).await;
    idle_hello(&mut claude).await;
    let codex = cockpit.codex_chat().await;
    let notes = "Please address these review comments:\n\n- dir/a:8 — one\n\n- dir/a:3 (removed) at abc123 — two";
    for (id, mut ws) in [(ID.to_string(), claude), codex] {
        prompt(&mut ws, "app", notes).await;
        assert_eq!(done(&whole_run(&mut ws).await), (false, false));
        let page = cockpit.history(&id).await;
        let prompts: Vec<_> = page
            .items
            .iter()
            .filter_map(|row| match &row.body {
                HistoryBody::User { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(prompts, [notes]);
    }
}
