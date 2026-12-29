use super::{Cockpit, StatusCode, Work, fs, json};
use protocol::{Agent, NewSession, Worktree};

async fn brain_post<T: serde::de::DeserializeOwned>(
    cockpit: &super::Cockpit,
    body: &serde_json::Value,
) -> Result<T, (StatusCode, String)> {
    let response = cockpit
        .http
        .post(format!("http://{}/api/brain", cockpit.address))
        .bearer_auth(super::TOKEN)
        .json(body)
        .send()
        .await
        .unwrap();
    super::answer(response).await
}
const ENDPOINT: &str = "app/changes/worktrees";

async fn start(cockpit: &Cockpit, app: &Work, agent: Agent) -> (NewSession, Work) {
    let request = json!({"action":"create","branch":"main","head":cockpit.changes().await.head,"agent":agent,"name":"topic/search"});
    let chat = cockpit
        .post::<NewSession>(ENDPOINT, &request)
        .await
        .unwrap();
    assert_eq!(chat.agent, agent);
    let child = app.at(&app.home.join("Cockpit Worktrees").join(&chat.folder));
    assert_eq!(
        child.git(&["branch", "--show-current"]).trim(),
        "topic/search"
    );
    assert_eq!(app.git(&["branch", "--show-current"]).trim(), "main");
    (chat, child)
}

#[tokio::test]
async fn brain_checkout_assignment_requires_the_exact_managed_and_trusted_folder() {
    let (cockpit, app) = Cockpit::with_commit();
    let (checkout, _) = start(&cockpit, &app, Agent::Claude).await;
    let base: NewSession = cockpit
        .post("app/sessions", &json!({"agent":"claude"}))
        .await
        .unwrap();
    let created: protocol::BrainTask = brain_post(
        &cockpit,
        &json!({
            "type":"create","folder":"app","title":"Checkout","goal":"Work independently"
        }),
    )
    .await
    .unwrap();
    let attached: protocol::BrainTask = brain_post(
        &cockpit,
        &json!({
            "type":"attach","id":created.id,"session_id":base.session_id,"name":"Lead"
        }),
    )
    .await
    .unwrap();
    let assign = |folder: &str| {
        json!({
            "type":"assign_checkout","id":created.id,
            "session_id":base.session_id,
            "checkout_session_id":checkout.session_id,
            "folder":folder
        })
    };
    assert_eq!(
        brain_post::<protocol::BrainTask>(&cockpit, &assign("app"))
            .await
            .unwrap_err()
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        brain_post::<protocol::BrainTask>(&cockpit, &assign(&checkout.folder))
            .await
            .unwrap_err()
            .0,
        StatusCode::BAD_REQUEST
    );
    let trusted: protocol::FolderInfo = cockpit
        .post(&format!("{}/trust", checkout.folder), &json!({}))
        .await
        .unwrap();
    assert!(trusted.trusted);
    let assigned: protocol::BrainTask = brain_post(&cockpit, &assign(&checkout.folder))
        .await
        .unwrap();
    assert_eq!(attached.members[0].session_id, base.session_id);
    assert_eq!(assigned.members[0].session_id, checkout.session_id);
    assert_eq!(
        assigned.members[0].folder.as_deref(),
        Some(checkout.folder.as_str())
    );
    assert_ne!(assigned.members[0].session_id, base.session_id);
    let other: protocol::BrainTask = brain_post(
        &cockpit,
        &json!({
            "type":"create","folder":"app","title":"Follow-up","goal":"Keep the original chat"
        }),
    )
    .await
    .unwrap();
    let retained: protocol::BrainTask = brain_post(
        &cockpit,
        &json!({
            "type":"attach","id":other.id,"session_id":base.session_id,"name":"Original lead"
        }),
    )
    .await
    .unwrap();
    assert_eq!(retained.members[0].session_id, base.session_id);
}

#[tokio::test]
async fn branch_chat_uses_an_existing_branch_and_leaves_the_busy_folder_alone() {
    let (cockpit, app) = Cockpit::with_commit();
    app.git(&["branch", "topic/existing"]);
    app.write("local", "keep");
    let mut request = json!({"action":"checkout","branch":"main","head":cockpit.changes().await.head,
        "agent":"codex","name":"topic/existing"});
    let chat = cockpit
        .post::<NewSession>(ENDPOINT, &request)
        .await
        .unwrap();
    let child = app.at(&app.home.join("Cockpit Worktrees").join(&chat.folder));
    assert_eq!(
        child.git(&["branch", "--show-current"]).trim(),
        "topic/existing"
    );
    assert_eq!(app.git(&["branch", "--show-current"]).trim(), "main");
    assert_eq!(chat.agent, Agent::Codex);
    assert!(
        cockpit
            .post::<NewSession>(ENDPOINT, &request)
            .await
            .is_err()
    );
    request["name"] = json!("missing");
    assert!(
        cockpit
            .post::<NewSession>(ENDPOINT, &request)
            .await
            .is_err()
    );
    app.git(&["remote", "add", "origin", "."]);
    app.git(&["update-ref", "refs/remotes/origin/upstream", "HEAD"]);
    request["name"] = json!("upstream");
    request["remote"] = json!("origin");
    let chat = cockpit
        .post::<NewSession>(ENDPOINT, &request)
        .await
        .unwrap();
    let linked = app.at(&app.home.join("Cockpit Worktrees").join(&chat.folder));
    assert_eq!(linked.git(&["branch", "--show-current"]).trim(), "upstream");
    assert_eq!(
        linked.git(&["rev-parse", "--abbrev-ref", "@{u}"]).trim(),
        "origin/upstream"
    );
}

#[tokio::test]
async fn worktree_starts_a_chat_and_merges_commits_without_switching_branches() {
    let (cockpit, app) = Cockpit::with_commit();
    let (chat, child) = start(&cockpit, &app, Agent::Codex).await;
    child.write("change", "committed");
    child.git(&["add", "."]);
    child.git(&["commit", "-qm", "Second"]);
    let head = cockpit.changes().await.head;
    let open = json!({"action":"open","branch":"main","head":head,"folder":chat.folder});
    assert_eq!(
        cockpit.post::<NewSession>(ENDPOINT, &open).await.unwrap(),
        chat
    );
    let trees: Vec<Worktree> = cockpit.get(ENDPOINT).await.unwrap();
    assert_eq!(trees.len(), 1);
    assert_eq!(trees[0].ahead, 1);
    assert!(trees[0].clean);
    let merge = json!({"action":"merge","branch":"main","head":head,"tree":trees[0]});
    app.write("local", "keep this");
    assert!(
        cockpit
            .post::<Option<NewSession>>(ENDPOINT, &merge)
            .await
            .is_err()
    );
    assert!(!app.dir.join("change").exists());
    fs::remove_file(app.dir.join("local")).unwrap();
    cockpit
        .post::<Option<NewSession>>(ENDPOINT, &merge)
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(app.dir.join("change")).unwrap(),
        "committed"
    );
    assert_eq!(
        cockpit
            .post::<Option<NewSession>>(ENDPOINT, &merge)
            .await
            .unwrap_err()
            .0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn worktree_removal_checks_even_ignored_files_and_preserves_the_branch() {
    let (cockpit, app) = Cockpit::with_commit();
    let (_, child) = start(&cockpit, &app, Agent::Claude).await;
    let trees: Vec<Worktree> = cockpit.get(ENDPOINT).await.unwrap();
    let head = cockpit.changes().await.head;
    let wanted = json!({"action":"remove","branch":"main","head":head,"tree":trees[0]});
    child.write("new", "unsaved");
    let remove = || cockpit.post::<Option<NewSession>>(ENDPOINT, &wanted);
    assert!(remove().await.is_err());
    app.write(".git/info/exclude", "new\n");
    assert!(remove().await.is_err());
    assert_eq!(
        fs::read_to_string(child.dir.join("new")).unwrap(),
        "unsaved"
    );
    fs::remove_file(child.dir.join("new")).unwrap();
    let mut forged = wanted.clone();
    forged["tree"]["folder"] = json!("../app");
    assert_eq!(
        cockpit
            .post::<Option<NewSession>>(ENDPOINT, &forged)
            .await
            .unwrap_err()
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        cockpit
            .get::<Vec<Worktree>>("unsafe/changes/worktrees")
            .await
            .unwrap_err()
            .0,
        StatusCode::FORBIDDEN
    );
    remove().await.unwrap();
    assert!(!child.dir.exists());
    assert!(
        app.git(&["branch", "--list", "topic/search"])
            .contains("topic/search")
    );
    assert!(
        cockpit
            .get::<Vec<Worktree>>(ENDPOINT)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn parallel_worktrees_merge_cleanly_and_refuse_conflicts_before_changing_files() {
    let (cockpit, app) = Cockpit::with_commit();
    let (_, child) = start(&cockpit, &app, Agent::Claude).await;
    for work in [&app, &child] {
        work.write("a.txt", if work.dir == app.dir { "main" } else { "topic" });
        work.git(&["commit", "-qam", "Diverge"]);
    }
    let head = cockpit.changes().await.head;
    let merge = |tree: &Worktree| json!({"action":"merge","branch":"main","head":head,"tree":tree});
    let trees: Vec<Worktree> = cockpit.get(ENDPOINT).await.unwrap();
    assert!(
        cockpit
            .post::<Option<NewSession>>(ENDPOINT, &merge(&trees[0]))
            .await
            .is_err()
    );
    assert_eq!(app.git(&["status", "--porcelain"]), "");
    assert_eq!(fs::read_to_string(app.dir.join("a.txt")).unwrap(), "main");
    child.git(&["restore", "--source=HEAD~", "a.txt"]);
    child.write("b.txt", "worktree");
    child.git(&["commit", "-qam", "Resolve"]);
    let trees: Vec<Worktree> = cockpit.get(ENDPOINT).await.unwrap();
    cockpit
        .post::<Option<NewSession>>(ENDPOINT, &merge(&trees[0]))
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(app.dir.join("a.txt")).unwrap(), "main");
    assert_eq!(
        fs::read_to_string(app.dir.join("b.txt")).unwrap(),
        "worktree"
    );
}

#[tokio::test]
async fn overview_separates_git_checkouts_and_explains_merge_and_removal_state() {
    let (cockpit, app) = Cockpit::with_commit();
    let (_, child) = start(&cockpit, &app, Agent::Codex).await;
    let outside = app.home.join("other checkout");
    app.git(&[
        "worktree",
        "add",
        "-q",
        "--detach",
        outside.to_str().unwrap(),
    ]);
    app.write(".git/info/exclude", "ignored.txt\n");
    child.write("ignored.txt", "do not remove");
    child.write("b.txt", "branch");
    child.git(&["commit", "-qam", "Branch"]);
    app.write("c.txt", "parent");
    app.git(&["commit", "-qam", "Parent"]);
    let page: protocol::WorktreeOverview =
        cockpit.get("app/changes/worktrees/overview").await.unwrap();
    assert_eq!(page.managed.len(), 1);
    let tree = &page.managed[0];
    assert_eq!((tree.ahead, tree.behind), (1, 1));
    assert_eq!(tree.agent, Agent::Codex);
    assert!(tree.clean && tree.ignored);
    assert_eq!(page.other.len(), 1);
    assert_eq!(page.other[0].branch, None);
    assert_eq!(page.other[0].folder, None);
    assert!(!page.other[0].primary);
    assert!(
        !serde_json::to_string(&page)
            .unwrap()
            .contains(outside.to_str().unwrap())
    );
    assert!(
        cockpit
            .get::<protocol::WorktreeOverview>("unsafe/changes/worktrees/overview")
            .await
            .is_err()
    );
}
