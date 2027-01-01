//! What the daemon notes for a device that was away, and what it leaves out.

use super::*;
use protocol::{Happened, JournalEntry, RunEnd};

impl Cockpit {
    async fn journal(&self, since: u64) -> Vec<JournalEntry> {
        self.json(&format!("/api/journal?since={since}")).await
    }

    /// The entries, once there are this many.
    async fn journal_of(&self, count: usize) -> Vec<JournalEntry> {
        let start = Instant::now();
        loop {
            let entries = self.journal(0).await;
            if entries.len() == count {
                return entries;
            }
            assert!(start.elapsed() < PATIENCE, "{count} wanted: {entries:#?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The file, once it has this text.
    async fn journal_file(&self, wanted: &str) -> String {
        let path = self.path("state/journal.json");
        eventually(|| fs::read_to_string(&path).is_ok_and(|text| text.contains(wanted))).await;
        fs::read_to_string(path).unwrap()
    }

    async fn run(&self, ws: &mut Ws, text: &str) {
        prompt(ws, "app", text).await;
        whole_run(ws).await;
    }
}

fn ended(entry: &JournalEntry) -> (RunEnd, Option<&str>, bool) {
    let Happened::Run { chat, end, .. } = &entry.what else {
        panic!("{entry:?}")
    };
    assert_eq!(
        (chat.folder.as_str(), chat.session_id.as_str()),
        ("app", ID)
    );
    (*end, chat.title.as_deref(), entry.needs_you)
}

#[tokio::test]
async fn runs_that_end_by_themselves_are_noted_without_their_words() {
    let cockpit = Cockpit::start();
    assert!(cockpit.journal(0).await.is_empty());
    let mut events = cockpit.ws("/ws/events").await;
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;

    cockpit.run(&mut ws, "PRIVATE words\nof a prompt").await;
    let first = cockpit.journal_of(1).await;
    // Named as in the list of chats, and nobody has looked yet.
    assert_eq!(
        ended(&first[0]),
        (RunEnd::Finished, Some("PRIVATE words"), true)
    );
    cockpit.run(&mut ws, "crash").await;
    cockpit.run(&mut ws, "usage exhausted").await;
    let three = cockpit.journal_of(3).await;
    let ends: Vec<_> = three.iter().map(|entry| ended(entry).0).collect();
    assert_eq!(ends, [RunEnd::Limit, RunEnd::Failed, RunEnd::Finished]);
    // The flag is about the last run only.
    let waiting: Vec<_> = three.iter().map(|entry| entry.needs_you).collect();
    assert_eq!(waiting, [true, false, false]);
    assert!(three.windows(2).all(|pair| pair[0].at_ms >= pair[1].at_ms));

    // Only what came after.
    let later = cockpit.journal(three[2].at_ms).await;
    assert!(later.len() <= 2 && later.iter().all(|entry| entry.at_ms > three[2].at_ms));
    assert!(cockpit.journal(three[0].at_ms).await.is_empty());
    let bad = cockpit.get("/api/journal?since=yesterday").await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let without = cockpit.http.get(cockpit.url("/api/journal")).send().await;
    assert_eq!(without.unwrap().status(), StatusCode::UNAUTHORIZED);

    // A run that the user stopped is no news.
    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;
    send(&mut ws, json!({"type":"abort"})).await;
    whole_run(&mut ws).await;
    // Once somebody has opened the chat, nothing in it waits any more.
    send(&mut events, json!({"type":"viewing","session_id":ID})).await;
    eventually_async(async || !cockpit.journal(0).await[0].needs_you).await;
    assert_eq!(cockpit.journal(0).await.len(), 3);

    let file = cockpit.journal_file("limit").await;
    assert!(
        !file.contains("PRIVATE") && !file.contains("of a prompt"),
        "{file}"
    );
    assert!(!file.contains("usage exhausted") && !file.contains("Hello there"));
    let mode = fs::metadata(cockpit.path("state/journal.json")).unwrap();
    assert_eq!(mode.permissions().mode() & 0o777, 0o600);

    // A name that Claude gave the chat is one, and is kept.
    let transcript = cockpit.path("cc/projects");
    let transcript = fs::read_dir(transcript).unwrap().next().unwrap().unwrap();
    let transcript = transcript.path().join(format!("{ID}.jsonl"));
    let mut lines = fs::read_to_string(&transcript).unwrap();
    lines += &format!("{}\n", json!({"type":"ai-title","aiTitle":"Shop checkout"}));
    fs::write(&transcript, lines).unwrap();
    cockpit.run(&mut ws, "hi").await;
    let named = cockpit.journal_of(4).await;
    assert_eq!(ended(&named[0]).1, Some("Shop checkout"));
    // Also the earlier runs are called what the chat is called now.
    assert_eq!(ended(&named[3]).1, Some("Shop checkout"));
    assert!(
        cockpit
            .journal_file("Shop checkout")
            .await
            .contains("finished")
    );

    // It is there after a restart, and gone with its folder.
    drop((ws, events));
    let cockpit = cockpit.restart();
    assert_eq!(cockpit.journal(0).await.len(), 4);
    let closed = cockpit
        .job_request(Method::DELETE, "/api/folders/app", json!(null))
        .await;
    assert_eq!(closed.0, StatusCode::OK);
    assert!(cockpit.journal(0).await.is_empty());
}

async fn eventually_async(check: impl AsyncFn() -> bool) {
    let start = Instant::now();
    while !check().await {
        assert!(start.elapsed() < PATIENCE, "timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_waiting_chat_is_noted_and_when_it_was_answered() {
    let cockpit = Cockpit::start();
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    let asked_at = |entry: &JournalEntry| match &entry.what {
        Happened::Question {
            chat,
            question_id,
            closed_ms,
            answered,
        } => {
            assert_eq!(
                (chat.folder.as_str(), chat.session_id.as_str()),
                ("app", ID)
            );
            (question_id.clone(), *closed_ms, *answered, entry.needs_you)
        }
        other => panic!("{other:?}"),
    };

    prompt(&mut ws, "app", "ask").await;
    let asked = question(&mut ws).await;
    let waits = cockpit.journal_of(1).await;
    assert_eq!(asked_at(&waits[0]), (asked.id.clone(), None, false, true));
    answer(&mut ws, &asked.id, json!({"decision":"allow"})).await;
    whole_run(&mut ws).await;
    let both = cockpit.journal_of(2).await;
    assert!(matches!(both[0].what, Happened::Run { .. }));
    let (_, closed_ms, answered, needs_you) = asked_at(&both[1]);
    assert!(closed_ms.is_some_and(|at| at >= both[1].at_ms) && answered && !needs_you);

    // Taken back by Claude: nobody answered, and nothing waits.
    fs::remove_file(cockpit.path("started")).unwrap();
    prompt(&mut ws, "app", "ask cancel").await;
    let asked = question(&mut ws).await;
    cockpit.wait_for_file("started").await;
    assert!(asked_at(&cockpit.journal_of(3).await[0]).3);
    fs::write(cockpit.path("go"), "").unwrap();
    whole_run(&mut ws).await;
    let all = cockpit.journal_of(4).await;
    let (id, closed_ms, answered, needs_you) = asked_at(&all[1]);
    assert_eq!((id, answered, needs_you), (asked.id, false, false));
    assert!(closed_ms.is_some());
    // What was asked is nowhere in the file.
    let file = cockpit.journal_file("closed_ms").await;
    assert!(
        !file.contains("rm -rf") && !file.contains("Empty the folder"),
        "{file}"
    );
}

async fn brain(cockpit: &Cockpit, path: &str, body: Value) -> Value {
    let (status, answer) = cockpit.job_request(Method::POST, path, body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    answer
}

/// Applies a change to the steps of a task, whatever their revision is by now.
async fn steps(cockpit: &Cockpit, task: &str, mut action: Value) -> Value {
    let board: Value = cockpit.json(&format!("/api/brain/board?id={task}")).await;
    action["id"] = json!(task);
    action["revision"] = board["revision"].clone();
    brain(cockpit, "/api/brain/board", action).await
}

async fn step_becomes(cockpit: &Cockpit, task: &str, step: &str, wanted: &str) {
    eventually_async(async || {
        let board: Value = cockpit.json(&format!("/api/brain/board?id={task}")).await;
        let mut cards = board["cards"].as_array().unwrap().iter();
        cards.any(|card| card["id"] == step && card["state"] == wanted)
    })
    .await;
}

#[tokio::test]
async fn steps_of_a_task_are_noted_with_its_name_and_not_as_runs() {
    let cockpit = Cockpit::start();
    cockpit.git_in_app(&["init", "-q", "-b", "main"]);
    cockpit.git_in_app(&["config", "user.name", "Test"]);
    cockpit.git_in_app(&["config", "user.email", "test@example.invalid"]);
    fs::write(cockpit.path("Developer/app/README.md"), "fixture\n").unwrap();
    cockpit.git_in_app(&["add", "-A"]);
    cockpit.git_in_app(&["commit", "-qm", "fixture"]);
    let create = json!({"type":"create","folder":"app","title":"Checkout","goal":"PRIVATE goal"});
    let task = brain(&cockpit, "/api/brain", create).await;
    let task = task["id"].as_str().unwrap();
    let attach = json!({"type":"attach","id":task,"session_id":ID,"name":"Backend"});
    brain(&cockpit, "/api/brain", attach).await;
    let add = async |title: &str, details: &str, pause: bool| {
        let draft = json!({"title":title,"details":details,"session_id":ID,"pause":pause});
        let board = steps(
            &cockpit,
            task,
            json!({"type":"save","card":null,"draft":draft}),
        )
        .await;
        let card = board["cards"].as_array().unwrap().last().unwrap();
        card["id"].as_str().unwrap().to_owned()
    };
    let step = |entry: &JournalEntry| match &entry.what {
        Happened::Step {
            folder,
            task,
            step_id,
            title,
            end,
        } => {
            assert_eq!(folder, "app");
            assert_eq!(
                (task.title.as_str(), task.cluster.as_str()),
                ("Checkout", "Backend")
            );
            (step_id.clone(), title.clone(), *end, entry.needs_you)
        }
        other => panic!("{other:?}"),
    };

    // One that the user is to look at.
    let paused = add("API contract", "PRIVATE details", true).await;
    steps(&cockpit, task, json!({"type":"start","cards":[paused]})).await;
    step_becomes(&cockpit, task, &paused, "review").await;
    let noted = cockpit.journal_of(1).await;
    let title = "API contract".to_owned();
    assert_eq!(
        step(&noted[0]),
        (paused.clone(), title, protocol::StepEnd::Review, true)
    );
    // Accepting it is what the user did, and then it waits no more.
    steps(&cockpit, task, json!({"type":"accept","card":paused})).await;
    assert!(!step(&cockpit.journal_of(1).await[0]).3);

    // One that is done by itself.
    let plain = add("Form", "", false).await;
    steps(&cockpit, task, json!({"type":"start","cards":[plain]})).await;
    step_becomes(&cockpit, task, &plain, "done").await;
    let noted = cockpit.journal_of(2).await;
    let (id, _, end, needs_you) = step(&noted[0]);
    assert_eq!(
        (id, end, needs_you),
        (plain, protocol::StepEnd::Finished, false)
    );

    // One that the user stops is no news.
    let held = add("Tests", "brain hold", false).await;
    steps(&cockpit, task, json!({"type":"start","cards":[held]})).await;
    cockpit.wait_for_file("brain-started").await;
    steps(&cockpit, task, json!({"type":"stop","card":held})).await;
    step_becomes(&cockpit, task, &held, "interrupted").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(cockpit.journal(0).await.len(), 2);

    // A run of the cluster that is no step names the task.
    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    cockpit.run(&mut ws, "hi").await;
    let noted = cockpit.journal_of(3).await;
    let Happened::Run { chat, .. } = &noted[0].what else {
        panic!("{noted:?}")
    };
    let place = chat.task.as_ref().unwrap();
    assert_eq!(
        (place.title.as_str(), place.cluster.as_str()),
        ("Checkout", "Backend")
    );
    assert_eq!(chat.title.as_deref(), Some("Backend"));
    let file = cockpit.journal_file("Backend").await;
    assert!(!file.contains("PRIVATE"), "{file}");
}

#[tokio::test]
async fn scheduled_prompts_are_noted_when_their_time_has_come() {
    let home = prepare();
    let hour_ago = now_ms() - 3_600_000;
    let missed = due(once("PRIVATE missed", hour_ago));
    // Nothing here can run it.
    let mut other = due(once("PRIVATE other", hour_ago));
    other["agent"] = json!("codex");
    leave_jobs(home.path(), &[missed, other]);
    let cockpit = Cockpit::start_in(home);
    // Both prompts, and the run of the one that was sent.
    let noted = cockpit.journal_of(3).await;
    let prompt = |id: u64| {
        let found = noted.iter().find_map(|entry| match &entry.what {
            Happened::Scheduled {
                job_id,
                folder,
                session_id,
                outcome,
                due_ms,
                ..
            } if *job_id == id => {
                assert_eq!(folder, "app");
                // Long after its time, which tells that it was missed.
                assert!(entry.at_ms - due_ms >= 3_600_000);
                Some((session_id.clone(), *outcome))
            }
            _ => None,
        });
        found.unwrap()
    };
    let (chat, outcome) = prompt(1);
    assert_eq!(outcome, protocol::Scheduled::Sent);
    assert_eq!(prompt(2), (None, protocol::Scheduled::NotSent));
    let run = noted.iter().find_map(|entry| match &entry.what {
        Happened::Run { chat, .. } => Some(chat.session_id.clone()),
        _ => None,
    });
    assert_eq!(run, chat);
    let file = cockpit.journal_file("not_sent").await;
    assert!(!file.contains("PRIVATE"), "{file}");

    // One that the user sends by hand is known to them.
    let later = cockpit
        .save_job(once("PRIVATE later", now_ms() + 3_600_000))
        .await;
    let path = format!("/api/jobs/{}/run", later.id);
    let (status, _) = cockpit.job_request(Method::POST, &path, json!(null)).await;
    assert_eq!(status, StatusCode::OK);
    let sent = cockpit.job(later.id).await.last.unwrap();
    let mut ws = cockpit.chat(&sent.session_id).await;
    whole_run(&mut ws).await;
    let noted = cockpit.journal_of(4).await;
    assert!(matches!(noted[0].what, Happened::Run { .. }));
}
