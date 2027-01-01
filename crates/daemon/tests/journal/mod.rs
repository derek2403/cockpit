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
