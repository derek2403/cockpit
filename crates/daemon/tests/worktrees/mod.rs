use super::{Cockpit, StatusCode, Work, fs, json};
use protocol::{Agent, NewSession, Worktree};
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
