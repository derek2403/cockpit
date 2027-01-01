//! The branches of clusters: what the review says before they are merged, and what
//! becomes of their folders when the task is over.
use std::collections::BTreeMap;

use protocol::{BrainSaved, BranchReview, Forecast, LeftCopy, NewSession, PlanState, Planning};

use super::{
    board::{apply_latest, checkout, git_in, in_app, init_repo, project_post, ready},
    *,
};

async fn review(c: &Cockpit, task: &str) -> BranchReview {
    c.json(&format!("/api/brain/branches?id={task}")).await
}

fn copy_dir(c: &Cockpit, folder: &str) -> PathBuf {
    c.path("Cockpit Worktrees").join(folder)
}

/// Every file below `dir`, with what is in it, and where every link leads.
fn files(dir: &Path, found: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let kind = fs::symlink_metadata(&path).unwrap().file_type();
        if kind.is_dir() {
            files(&path, found);
        } else if kind.is_symlink() {
            let target = fs::read_link(&path).unwrap();
            found.insert(path, target.to_string_lossy().into_owned().into_bytes());
        } else {
            let content = fs::read(&path).unwrap();
            found.insert(path, content);
        }
    }
}

/// What git says of one checkout, without letting it write anything.
fn told(c: &Cockpit, dir: &Path) -> Vec<String> {
    let ask = |args: &[&str]| {
        let out = Command::new("git")
            .env_clear()
            .env("HOME", c.home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    vec![
        ask(&["for-each-ref", "--format=%(refname) %(objectname)"]),
        ask(&["rev-parse", "HEAD"]),
        ask(&["symbolic-ref", "HEAD"]),
        ask(&["ls-files", "--stage"]),
        ask(&[
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=all",
        ]),
        // What `git stash list` shows.
        ask(&["log", "-g", "--format=%H %gd %gs", "refs/stash"]),
        ask(&["worktree", "list", "--porcelain"]),
        ask(&["count-objects", "-v"]),
    ]
}

/// The project and the copies of its clusters as they are on disk, `.git` and all, and
/// what git makes of them.
fn everything(c: &Cockpit, folders: &[String]) -> (BTreeMap<PathBuf, Vec<u8>>, Vec<String>) {
    let mut dirs = vec![c.path("Developer/app")];
    dirs.extend(folders.iter().map(|folder| copy_dir(c, folder)));
    let said: Vec<String> = dirs.iter().flat_map(|dir| told(c, dir)).collect();
    let mut found = BTreeMap::new();
    for dir in &dirs {
        files(dir, &mut found);
    }
    (found, said)
}

fn commit(c: &Cockpit, folder: &str, changes: &[(&str, &str)], subject: &str) {
    for (name, text) in changes {
        fs::write(copy_dir(c, folder).join(name), text).unwrap();
    }
    git_in(c, folder, &["add", "-A"]);
    git_in(c, folder, &["commit", "-qm", subject]);
}

/// Three clusters with a branch each and a step each that is ready to run.
async fn three_branches(c: &Cockpit) -> (String, protocol::BrainTask, Vec<String>) {
    init_repo(c);
    fs::write(c.path("Developer/app/notes.txt"), "a\nb\nc\nd\ne\n").unwrap();
    fs::write(c.path("Developer/app/.gitignore"), ".env\nnode_modules/\n").unwrap();
    c.git_in_app(&["add", "-A"]);
    c.git_in_app(&["commit", "-qm", "notes"]);
    let id = create(c).await;
    action(c, attach(&id, ID)).await;
    for name in ["Web", "Docs & help"] {
        let cluster = json!({"type":"cluster","id":id,"name":name,"agent":"claude"});
        action(c, cluster).await;
    }
    let rooms: Vec<BrainTask> = c.json("/api/brain").await;
    let mut cards = vec![];
    for member in &rooms[0].members {
        cards.push(ready(c, &id, &member.session_id, "brain hold").await);
    }
    let room = action(c, json!({"type":"separate","id":id})).await;
    (id, room, cards)
}

fn folders_of(room: &BrainTask) -> Vec<String> {
    let folders = room.members.iter().map(|m| m.folder.clone().unwrap());
    folders.collect()
}

/// The first changes two files, the second a file of the first in another place, and the
/// third a line that the first changed too.
fn diverge(c: &Cockpit, folders: &[String]) {
    commit(c, &folders[0], &[("README.md", "one\n")], "Say one");
    commit(
        c,
        &folders[0],
        &[("notes.txt", "A\nb\nc\nd\ne\n")],
        "Upper a",
    );
    let web = [("web.txt", "two\n"), ("notes.txt", "a\nb\nc\nd\nE\n")];
    commit(c, &folders[1], &web, "Add web");
    commit(c, &folders[2], &[("README.md", "three\n")], "Say three");
}

fn forecasts(review: &BranchReview) -> Vec<Forecast> {
    let clusters = review.clusters.iter();
    clusters.map(|cluster| cluster.forecast.clone()).collect()
}

fn conflict(files: &[&str]) -> Forecast {
    Forecast::Conflicts {
        files: files.iter().map(|file| (*file).to_owned()).collect(),
    }
}

#[tokio::test]
async fn the_review_tells_what_a_merge_would_do_and_changes_nothing() {
    let c = Cockpit::start();
    let (id, room, cards) = three_branches(&c).await;
    let folders = folders_of(&room);
    // A stash of the user, which is a reference with a log like any other.
    let head = in_app(&c, &["rev-parse", "HEAD"]);
    let stash = [
        "update-ref",
        "--create-reflog",
        "-m",
        "On main: mine",
        "refs/stash",
        head.trim(),
    ];
    c.git_in_app(&stash);

    let fresh = review(&c, &id).await;
    assert_eq!((fresh.into.as_str(), &fresh.blocked), ("main", &None));
    assert_eq!(fresh.clusters.len(), 3);
    assert!(fresh.shared.is_empty() && fresh.no_forecast.is_none());
    for (cluster, member) in fresh.clusters.iter().zip(&room.members) {
        assert_eq!(cluster.session_id, member.session_id);
        assert_eq!(cluster.folder, member.folder.clone().unwrap());
        assert_eq!((cluster.ahead, cluster.file_count), (0, 0));
        assert_eq!(cluster.forecast, Forecast::Nothing);
    }
    let names: Vec<_> = fresh.clusters.iter().map(|c| c.branch.as_str()).collect();
    assert_eq!(
        names,
        [
            "brain/checkout-developer",
            "brain/checkout-web",
            "brain/checkout-docs-help"
        ]
    );

    apply_latest(&c, &id, json!({"type":"start","cards":cards})).await;
    for card in &cards {
        super::board::wait_state(&c, &id, card, "running").await;
    }
    diverge(&c, &folders);
    let running = review(&c, &id).await;
    let blocked = running.blocked.clone().unwrap();
    assert!(blocked.contains("steps that run"), "{blocked}");
    assert_eq!(forecasts(&running), vec![Forecast::Busy; 3]);
    fs::write(c.path("brain-release"), "").unwrap();
    for card in &cards {
        super::board::wait_state(&c, &id, card, "review").await;
    }
    let waiting = review(&c, &id).await;
    assert_eq!(waiting.blocked, None);
    assert_eq!(forecasts(&waiting), vec![Forecast::HeldBack; 3]);
    for cluster in &waiting.clusters {
        assert_eq!(cluster.held_back.as_deref(), Some("brain hold"));
    }
    for card in &cards {
        apply_latest(&c, &id, json!({"type":"accept","card":card})).await;
    }

    let before = everything(&c, &folders);
    let seen = review(&c, &id).await;
    let after = everything(&c, &folders);
    assert_eq!(
        before.0.keys().collect::<Vec<_>>(),
        after.0.keys().collect::<Vec<_>>()
    );
    for (path, content) in &before.0 {
        assert!(after.0[path] == *content, "{} changed", path.display());
    }
    assert_eq!(before.1, after.1);
    assert!(before.1.iter().any(|said| said.contains("On main: mine")));

    assert_eq!(seen.blocked, None);
    assert_eq!(seen.no_forecast, None);
    assert_eq!(
        forecasts(&seen),
        [Forecast::Clean, Forecast::Clean, conflict(&["README.md"])]
    );
    let [developer, web, docs] = &seen.clusters[..] else {
        panic!("{seen:?}");
    };
    assert_eq!(developer.name, "Developer");
    assert_eq!(developer.ahead, 2);
    let subjects: Vec<_> = developer.commits.iter().map(|c| &c.subject).collect();
    assert_eq!(subjects, ["Upper a", "Say one"]);
    let changed = |cluster: &protocol::ClusterBranch| -> Vec<(String, Option<u32>, Option<u32>)> {
        let files = cluster.files.iter();
        files
            .map(|f| (f.path.clone(), f.added, f.removed))
            .collect()
    };
    let file = |path: &str, added, removed| (path.to_owned(), Some(added), Some(removed));
    assert_eq!(
        changed(developer),
        [file("README.md", 1, 1), file("notes.txt", 1, 1)]
    );
    assert_eq!(
        (developer.file_count, developer.added, developer.removed),
        (2, 2, 2)
    );
    assert_eq!(
        changed(web),
        [file("notes.txt", 1, 1), file("web.txt", 1, 0)]
    );
    assert_eq!((web.ahead, web.added, web.removed), (1, 2, 1));
    assert_eq!((docs.name.as_str(), docs.ahead), ("Docs & help", 1));
    assert_eq!(changed(docs), [file("README.md", 1, 1)]);
    assert!(seen.clusters.iter().all(|c| c.uncommitted == 0 && !c.cut));
    let shared: Vec<_> = seen
        .shared
        .iter()
        .map(|file| (file.path.as_str(), file.clusters.join(", ")))
        .collect();
    assert_eq!(
        shared,
        [
            ("README.md", "Developer, Docs & help".to_owned()),
            ("notes.txt", "Developer, Web".to_owned())
        ]
    );
    assert_eq!(seen.shared_count, 2);

    // What is not committed keeps a branch out, and so the next one meets another project.
    let web_dir = copy_dir(&c, &folders[1]);
    fs::write(web_dir.join("draft.txt"), "draft").unwrap();
    fs::write(web_dir.join("web.txt"), "changed\n").unwrap();
    fs::write(c.path("Developer/app/open.txt"), "open").unwrap();
    let dirty = review(&c, &id).await;
    let blocked = dirty.blocked.clone().unwrap();
    assert!(blocked.contains("not committed"), "{blocked}");
    assert_eq!(dirty.clusters[1].uncommitted, 2);
    assert_eq!(
        forecasts(&dirty),
        [
            Forecast::Clean,
            Forecast::NotCommitted,
            conflict(&["README.md"])
        ]
    );
    fs::remove_file(web_dir.join("draft.txt")).unwrap();
    fs::write(web_dir.join("web.txt"), "two\n").unwrap();
    fs::remove_file(c.path("Developer/app/open.txt")).unwrap();
    assert_eq!(review(&c, &id).await, seen);

    // And so it goes.
    let merged = post(&c, json!({"type":"combine","id":id})).await;
    assert_eq!(merged.status(), StatusCode::BAD_REQUEST);
    let why = merged.text().await.unwrap();
    assert!(
        why.contains("Merged into main: Developer, Web.")
            && why.contains("Docs & help: It changed"),
        "{why}"
    );
    let read = |name: &str| fs::read_to_string(c.path("Developer/app").join(name)).unwrap();
    assert_eq!(
        (read("README.md"), read("notes.txt"), read("web.txt")),
        ("one\n".into(), "A\nb\nc\nd\nE\n".into(), "two\n".into())
    );
    let then = review(&c, &id).await;
    assert_eq!(
        forecasts(&then),
        [
            Forecast::Nothing,
            Forecast::Nothing,
            conflict(&["README.md"])
        ]
    );
    assert_eq!(then.clusters[0].ahead + then.clusters[1].ahead, 0);
    assert!(then.shared.is_empty());
}

#[tokio::test]
async fn a_branch_that_has_the_work_of_another_brings_it_along() {
    let c = Cockpit::start();
    let (id, room, _) = three_branches(&c).await;
    let folders = folders_of(&room);
    diverge(&c, &folders);
    // The second has taken in the first, as a step does that builds on another.
    git_in(
        &c,
        &folders[1],
        &["merge", "-q", "--no-edit", "brain/checkout-developer"],
    );
    let head = |folder: &str| git_in(&c, folder, &["rev-parse", "HEAD"]);
    fs::remove_dir_all(copy_dir(&c, &folders[2])).unwrap();
    let seen = review(&c, &id).await;
    // Forward both times, and then there is nothing left of the first in the second.
    assert_eq!(
        forecasts(&seen),
        [Forecast::Clean, Forecast::Clean, Forecast::Gone]
    );
    assert_eq!(seen.clusters[1].ahead, 4);
    assert_eq!(seen.clusters[2].branch, "");
    let shared: Vec<_> = seen.shared.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(shared, ["README.md", "notes.txt"]);

    let merged = post(&c, json!({"type":"combine","id":id})).await;
    let why = merged.text().await.unwrap();
    assert!(
        why.contains("Merged into main: Developer, Web.") && why.contains("Docs & help is gone"),
        "{why}"
    );
    assert_eq!(in_app(&c, &["rev-parse", "HEAD"]), head(&folders[1]));
}

/// A git from before trial merges, which is the real one for everything else.
fn old_git(home: &Path) -> String {
    let bin = home.join("bin");
    fs::create_dir(&bin).unwrap();
    let script = "#!/bin/sh\n\
        for arg in \"$@\"; do\n\
        case \"$arg\" in\n\
        merge-tree) echo 'usage: git merge-tree <base-tree> <branch1> <branch2>' >&2; exit 129 ;;\n\
        version) echo 'git version 2.30.1'; exit 0 ;;\n\
        esac\n\
        done\n\
        PATH=/usr/bin:/bin exec git \"$@\"\n";
    fs::write(bin.join("git"), script).unwrap();
    fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:/usr/bin:/bin", bin.to_str().unwrap())
}

#[tokio::test]
async fn without_a_forecast_the_rest_is_still_shown() {
    let home = prepare();
    let path = old_git(home.path());
    let c = Cockpit::start_with(home, &[("PATH", &path)]);
    let (id, room, _) = three_branches(&c).await;
    let folders = folders_of(&room);
    diverge(&c, &folders);
    let seen = review(&c, &id).await;
    // Moving forward needs no trial.
    assert_eq!(
        forecasts(&seen),
        [Forecast::Clean, Forecast::Unknown, Forecast::Unknown]
    );
    let why = seen.no_forecast.clone().unwrap();
    assert!(why.contains("2.30") && why.contains("2.38"), "{why}");
    assert_eq!(seen.clusters[1].ahead, 1);
    assert_eq!(seen.clusters[1].file_count, 2);
    assert_eq!(seen.clusters[2].commits[0].subject, "Say three");
    assert_eq!(seen.shared_count, 2);
}

#[tokio::test]
async fn the_review_is_for_tasks_that_are_there() {
    let c = Cockpit::start();
    let unknown = c.get("/api/brain/branches?id=nothing").await;
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
    let id = create(&c).await;
    // Not a repository.
    let plain = c.get(&format!("/api/brain/branches?id={id}")).await;
    assert_eq!(plain.status(), StatusCode::BAD_REQUEST);
    init_repo(&c);
    action(&c, attach(&id, ID)).await;
    // Nobody has a branch of its own.
    let seen = review(&c, &id).await;
    assert!(seen.clusters.is_empty() && seen.blocked.is_none());
    let guest = c
        .http
        .get(c.url(&format!("/api/brain/branches?id={id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(guest.status(), StatusCode::UNAUTHORIZED);
}

async fn saved(c: &Cockpit, body: Value) -> BrainSaved {
    let reply = post(c, body).await;
    let status = reply.status();
    let text = reply.text().await.unwrap();
    assert!(status.is_success(), "{text}");
    serde_json::from_str(&text).unwrap()
}

fn registry(c: &Cockpit) -> Vec<Value> {
    let raw = fs::read(c.path("state/worktrees.json")).unwrap();
    serde_json::from_slice(&raw).unwrap()
}

fn has_branch(c: &Cockpit, name: &str) -> bool {
    !in_app(c, &["branch", "--list", name]).is_empty()
}

/// Whether the copy, its branch, its line in the registry and its open folder are there.
async fn is_there(c: &Cockpit, copy: &NewSession, branch: &str) -> [bool; 4] {
    let open: Vec<FolderInfo> = c.json("/api/folders").await;
    [
        copy_dir(c, &copy.folder).exists(),
        has_branch(c, branch),
        registry(c)
            .iter()
            .any(|tree| tree["chat"]["folder"] == copy.folder.as_str()),
        open.iter().any(|folder| folder.name == copy.folder),
    ]
}

fn fate<'a>(copies: &'a [LeftCopy], name: &str) -> &'a LeftCopy {
    let mut found = copies.iter().filter(|copy| copy.name == name);
    let copy = found.next().unwrap_or_else(|| panic!("{name}: {copies:?}"));
    assert!(found.next().is_none());
    copy
}

#[tokio::test]
async fn copies_go_with_their_clusters_only_if_nothing_is_lost() {
    let c = Cockpit::start();
    init_repo(&c);
    fs::write(c.path("Developer/app/.gitignore"), ".env\nnode_modules/\n").unwrap();
    c.git_in_app(&["add", "-A"]);
    c.git_in_app(&["commit", "-qm", "ignore"]);
    let id = create(&c).await;
    action(&c, attach(&id, ID)).await;
    let names = [
        "merged",
        "unmerged",
        "changed",
        "new-file",
        "hidden",
        "ignored",
        "busy",
        "moved",
        "other-chat",
        "unlisted",
    ];
    let mut copies = BTreeMap::new();
    for name in names {
        copies.insert(name, checkout(&c, &id, name).await);
    }
    let dir = |name: &str| copy_dir(&c, &copies[name].folder);
    // Work that the project has, from a chat that was used.
    let mut ws = c.chat(&copies["merged"].session_id).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, &copies["merged"].folder, "hello").await;
    whole_run(&mut ws).await;
    commit(
        &c,
        &copies["merged"].folder,
        &[("done.txt", "done")],
        "Done",
    );
    c.git_in_app(&["merge", "-q", "--ff-only", "merged"]);
    // Work that it lacks.
    commit(
        &c,
        &copies["unmerged"].folder,
        &[("more.txt", "more")],
        "More",
    );
    fs::write(dir("changed").join("README.md"), "changed\n").unwrap();
    fs::write(dir("new-file").join("new.txt"), "new").unwrap();
    // A change that the status does not show.
    let hide = ["update-index", "--assume-unchanged", "README.md"];
    git_in(&c, &copies["hidden"].folder, &hide);
    fs::write(dir("hidden").join("README.md"), "mine\n").unwrap();
    fs::write(dir("ignored").join(".env"), "KEY=value").unwrap();
    fs::create_dir(dir("ignored").join("node_modules")).unwrap();
    fs::write(dir("ignored").join("node_modules/a.js"), "a").unwrap();
    let busy = format!("/ws/terminal?folder={}", copies["busy"].folder);
    let mut terminal = c.ws(&busy).await;
    expect_output(&mut terminal, "ready> ").await;
    git_in(&c, &copies["moved"].folder, &["switch", "-qc", "elsewhere"]);
    // What the registry no longer holds for this cluster is not ours to remove.
    let mut trees = registry(&c);
    trees.retain(|tree| tree["chat"]["folder"] != copies["unlisted"].folder.as_str());
    for tree in &mut trees {
        if tree["chat"]["folder"] == copies["other-chat"].folder.as_str() {
            tree["chat"]["session_id"] = json!(uuid::Uuid::new_v4().to_string());
        }
    }
    fs::write(
        c.path("state/worktrees.json"),
        serde_json::to_vec(&trees).unwrap(),
    )
    .unwrap();

    // Done alone, with the clusters still there, removes nothing.
    let task = saved(&c, json!({"type":"set_done","id":id,"done":true})).await;
    assert!(task.copies.is_empty() && task.task.members.len() == 11);
    for name in names {
        assert!(dir(name).exists() && has_branch(&c, name), "{name}");
    }

    let left = saved(&c, json!({"type":"delete_clusters","id":id})).await;
    assert!(left.task.members.is_empty());
    assert_eq!(left.copies.len(), 10);
    let copies_left = &left.copies;
    let why = |name: &str| {
        let copy = fate(copies_left, name);
        assert!(!copy.removed, "{copy:?}");
        copy.why.clone()
    };
    for name in ["merged", "ignored"] {
        let copy = fate(copies_left, name);
        assert_eq!((copy.removed, copy.why.as_str()), (true, ""), "{name}");
        assert_eq!(copy.branch, name);
        assert_eq!(
            is_there(&c, &copies[name], name).await,
            [false; 4],
            "{name}"
        );
    }
    assert_eq!(why("unmerged"), "1 commit is not merged into main");
    assert_eq!(why("changed"), "files in it are not committed");
    assert_eq!(why("new-file"), "files in it are not committed");
    assert!(why("hidden").contains("not to look"));
    assert!(why("busy").contains("still at work"));
    assert!(why("moved").contains("another branch"));
    assert!(why("other-chat").contains("did not make it"));
    assert!(why("unlisted").contains("did not make it"));
    for name in ["unmerged", "changed", "new-file", "hidden", "busy", "moved"] {
        assert_eq!(is_there(&c, &copies[name], name).await, [true; 4], "{name}");
        assert!(fate(copies_left, name).words().contains("Source control"));
    }
    for name in ["other-chat", "unlisted"] {
        let there = is_there(&c, &copies[name], name).await;
        assert_eq!((there[0], there[1], there[3]), (true, true, true), "{name}");
    }
    assert_eq!(registry(&c).len(), 7);
    let read = |name: &str, file: &str| fs::read_to_string(dir(name).join(file)).unwrap();
    assert_eq!(read("changed", "README.md"), "changed\n");
    assert_eq!(read("new-file", "new.txt"), "new");
    assert_eq!(read("hidden", "README.md"), "mine\n");
    assert_eq!(read("unmerged", "more.txt"), "more");
    assert_eq!(
        git_in(&c, &copies["moved"].folder, &["branch", "--show-current"]),
        "elsewhere\n"
    );
    // The project itself is as it was.
    assert_eq!(in_app(&c, &["status", "--porcelain"]), "");
    assert_eq!(in_app(&c, &["branch", "--show-current"]), "main\n");
    assert!(c.path("Developer/app/done.txt").exists());
    drop(terminal);
}

#[tokio::test]
async fn a_worktree_made_by_hand_is_never_removed() {
    let c = Cockpit::start();
    init_repo(&c);
    let id = create(&c).await;
    action(&c, attach(&id, ID)).await;
    // Beside the copies and like one of them, but made without cockpit.
    let beside = c.path("Cockpit Worktrees");
    fs::create_dir_all(&beside).unwrap();
    for (name, path) in [
        ("hand", beside.join("hand-0123456789")),
        ("apart", c.path("Developer/apart")),
    ] {
        c.git_in_app(&["worktree", "add", "-q", "-b", name, path.to_str().unwrap()]);
    }
    let mut members = vec![];
    for (name, path) in [
        ("hand", beside.join("hand-0123456789")),
        ("apart", c.path("Developer/apart")),
    ] {
        let opened = c.post_folder(json!({"path": path})).await;
        let folder: FolderInfo = opened.error_for_status().unwrap().json().await.unwrap();
        project_post(&c, &format!("{}/trust", folder.name), json!({})).await;
        let chat = uuid::Uuid::new_v4().to_string();
        members.push((name, path, folder.name, chat));
    }
    action(&c, json!({"type":"set_done","id":id,"done":true})).await;
    // Nothing offers to make them members, so the files say it. One is even listed as a copy.
    let mut rooms: Value =
        serde_json::from_slice(&fs::read(c.path("state/brain.json")).unwrap()).unwrap();
    let mut trees = vec![];
    for (name, path, folder, chat) in &members {
        let member =
            json!({"session_id":chat,"name":name,"agent":"claude","options":{},"folder":folder});
        rooms[0]["members"].as_array_mut().unwrap().push(member);
        let chat = json!({"folder":folder,"agent":"claude","session_id":chat});
        trees.push(json!({"owner":"app","path":path,"chat":chat,"branch":name,"new_branch":true}));
    }
    fs::write(c.path("state/brain.json"), rooms.to_string()).unwrap();
    fs::write(
        c.path("state/worktrees.json"),
        serde_json::to_vec(&trees[1..]).unwrap(),
    )
    .unwrap();
    let c = c.restart();
    let before: Vec<BrainTask> = c.json("/api/brain").await;
    assert_eq!(before[0].members.len(), 3);

    let left = saved(&c, json!({"type":"delete","id":id})).await;
    assert_eq!(left.copies.len(), 2);
    for (name, path, folder, _) in &members {
        let copy = fate(&left.copies, name);
        assert!(!copy.removed, "{copy:?}");
        assert!(path.join("README.md").exists(), "{name}");
        assert!(has_branch(&c, name), "{name}");
        let open: Vec<FolderInfo> = c.json("/api/folders").await;
        assert!(open.iter().any(|f| &f.name == folder), "{name}");
    }
    assert!(fate(&left.copies, "hand").why.contains("did not make it"));
    assert!(fate(&left.copies, "apart").why.contains("no longer as"));
    assert_eq!(registry(&c).len(), 1);
    assert!(c.json::<Vec<BrainTask>>("/api/brain").await.is_empty());
}

#[tokio::test]
async fn what_lies_or_works_below_a_copy_keeps_it() {
    let c = Cockpit::start();
    init_repo(&c);
    fs::write(c.path("Developer/app/.gitignore"), ".claude/\n").unwrap();
    fs::create_dir(c.path("Developer/app/web")).unwrap();
    fs::write(c.path("Developer/app/web/a.txt"), "a\n").unwrap();
    c.git_in_app(&["add", "-A"]);
    c.git_in_app(&["commit", "-qm", "web"]);
    let id = create(&c).await;
    action(&c, attach(&id, ID)).await;
    let names = ["nested", "below", "outside", "base"];
    let mut copies = BTreeMap::new();
    for name in names {
        copies.insert(name, checkout(&c, &id, name).await);
    }
    let dir = |name: &str| copy_dir(&c, &copies[name].folder);
    // An agent made a worktree of its own in an ignored folder, with work in it.
    let own = ".claude/worktrees/helper";
    let add = ["worktree", "add", "-q", "-b", "helper", own];
    git_in(&c, &copies["nested"].folder, &add);
    fs::write(dir("nested").join(own).join("draft.txt"), "draft").unwrap();
    // A terminal in a folder of the copy that is open by itself, or was.
    let opened = c
        .post_folder(json!({"path": dir("below").join("web")}))
        .await;
    let web: FolderInfo = opened.error_for_status().unwrap().json().await.unwrap();
    let mut terminal = c.ws(&format!("/ws/terminal?folder={}", web.name)).await;
    expect_output(&mut terminal, "ready> ").await;
    // Claude Code in a terminal that is not ours. This test stands for its process.
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    let me = std::process::id();
    fs::create_dir_all(c.path("cc/sessions")).unwrap();
    let session = json!({"pid":me,"sessionId":uuid::Uuid::new_v4(),"status":"idle",
        "cwd":dir("outside").join("web"),"startedAt":now});
    fs::write(
        c.path(&format!("cc/sessions/{me}.json")),
        crate::session_file(session),
    )
    .unwrap();
    // The project of another task.
    let other =
        json!({"type":"create","folder":copies["base"].folder,"title":"Other","goal":"More"});
    action(&c, other).await;

    action(&c, json!({"type":"set_done","id":id,"done":true})).await;
    let left = saved(&c, json!({"type":"delete_clusters","id":id})).await;
    assert_eq!(left.copies.len(), 4);
    for (name, why) in [
        ("nested", "another worktree"),
        ("below", "still at work"),
        ("outside", "still at work"),
        ("base", "another task"),
    ] {
        let copy = fate(&left.copies, name);
        assert!(!copy.removed && copy.why.contains(why), "{copy:?}");
        assert_eq!(is_there(&c, &copies[name], name).await, [true; 4], "{name}");
    }
    let draft = dir("nested").join(own).join("draft.txt");
    assert_eq!(fs::read_to_string(draft).unwrap(), "draft");
    drop(terminal);
}

#[tokio::test]
async fn a_failed_deletion_still_says_what_became_of_the_first_copies() {
    let c = Cockpit::start();
    init_repo(&c);
    let id = create(&c).await;
    let first = checkout(&c, &id, "first").await;
    let second = checkout(&c, &id, "second").await;
    let mut ws = c.chat(&second.session_id).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, &second.folder, "hello").await;
    whole_run(&mut ws).await;
    action(&c, json!({"type":"set_done","id":id,"done":true})).await;
    // The second chat is open in Claude Code elsewhere, for which this test stands.
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    let me = std::process::id();
    fs::create_dir_all(c.path("cc/sessions")).unwrap();
    let session = json!({"pid":me,"sessionId":second.session_id,"status":"idle",
        "cwd":copy_dir(&c, &second.folder),"startedAt":now});
    fs::write(
        c.path(&format!("cc/sessions/{me}.json")),
        crate::session_file(session),
    )
    .unwrap();
    let failed = post(&c, json!({"type":"delete","id":id})).await;
    assert!(!failed.status().is_success());
    let why = failed.text().await.unwrap();
    assert!(why.contains("second is still there."), "{why}");
    assert!(why.contains("The copy of first is deleted"), "{why}");
    assert_eq!(why.matches("The copy of").count(), 1, "{why}");
    assert_eq!(is_there(&c, &first, "first").await, [false; 4]);
    assert_eq!(is_there(&c, &second, "second").await, [true; 4]);
    let rooms: Vec<BrainTask> = c.json("/api/brain").await;
    assert_eq!(rooms[0].members.len(), 1);
}

#[tokio::test]
async fn only_a_branch_that_came_with_the_copy_goes_with_it() {
    let c = Cockpit::start();
    init_repo(&c);
    let id = create(&c).await;
    action(&c, attach(&id, ID)).await;
    // A branch of the user, checked out into a copy.
    c.git_in_app(&["branch", "release"]);
    let changes: Value = c.json("/api/folders/app/changes").await;
    let request = json!({"action":"checkout","branch":"main","head":changes["head"],
        "agent":"claude","name":"release","remote":null});
    let made = project_post(&c, "app/changes/worktrees", request).await;
    let release: NewSession = serde_json::from_value(made).unwrap();
    project_post(&c, &format!("{}/trust", release.folder), json!({})).await;
    let join = json!({"type":"attach","id":id,"name":"release",
        "session_id":release.session_id,"folder":release.folder});
    action(&c, join).await;
    let named = checkout(&c, &id, "brain/named").await;
    let plain = checkout(&c, &id, "feature").await;
    // As the registry was before it kept the branch.
    let mut trees = registry(&c);
    assert!(trees.iter().all(|tree| tree["branch"].is_string()));
    assert_eq!(trees[0]["new_branch"], Value::Null);
    assert_eq!(trees[1]["new_branch"], true);
    for tree in &mut trees[1..] {
        let tree = tree.as_object_mut().unwrap();
        tree.remove("branch");
        tree.remove("new_branch");
    }
    fs::write(
        c.path("state/worktrees.json"),
        serde_json::to_vec(&trees).unwrap(),
    )
    .unwrap();

    action(&c, json!({"type":"set_done","id":id,"done":true})).await;
    let left = saved(&c, json!({"type":"delete_clusters","id":id})).await;
    assert_eq!(left.copies.len(), 3);
    assert!(left.copies.iter().all(|copy| copy.removed), "{left:?}");
    assert!(
        fate(&left.copies, "release")
            .why
            .contains("before the copy")
    );
    assert_eq!(fate(&left.copies, "brain/named").why, "");
    assert!(fate(&left.copies, "feature").why.contains("not known"));
    assert_eq!(
        is_there(&c, &release, "release").await,
        [false, true, false, false]
    );
    assert_eq!(is_there(&c, &named, "brain/named").await, [false; 4]);
    assert_eq!(
        is_there(&c, &plain, "feature").await,
        [false, true, false, false]
    );
    assert!(registry(&c).is_empty());
}

#[tokio::test]
async fn closing_a_task_removes_the_copies_whose_work_is_merged() {
    let c = Cockpit::start();
    init_repo(&c);
    let id = create(&c).await;
    action(&c, attach(&id, ID)).await;
    let merged = checkout(&c, &id, "merged").await;
    let open = checkout(&c, &id, "open").await;
    let unused = checkout(&c, &id, "unused").await;
    for copy in [&merged, &open] {
        let mut ws = c.chat(&copy.session_id).await;
        idle_hello(&mut ws).await;
        prompt(&mut ws, &copy.folder, "hello").await;
        whole_run(&mut ws).await;
    }
    commit(&c, &merged.folder, &[("done.txt", "done")], "Done");
    c.git_in_app(&["merge", "-q", "--ff-only", "merged"]);
    commit(&c, &open.folder, &[("more.txt", "more")], "More");
    commit(&c, &open.folder, &[("most.txt", "most")], "Most");

    // The one that was never asked anything leaves at once.
    let closed = saved(&c, json!({"type":"close","id":id})).await;
    assert!(closed.task.done && closed.task.members.len() == 2);
    assert_eq!(closed.copies.len(), 1);
    let copy = fate(&closed.copies, "unused");
    assert_eq!((copy.removed, copy.why.as_str()), (true, ""));
    assert_eq!(is_there(&c, &unused, "unused").await, [false; 4]);

    let gone = async || {
        let tasks: Vec<BrainTask> = c.json("/api/brain").await;
        tasks[0].members.is_empty()
    };
    for _ in 0..200 {
        if gone().await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(gone().await);
    // Each summary says what became of the copy, once that is known.
    let said = async || {
        let plan: Planning = c.json(&format!("/api/brain/plan?id={id}")).await;
        let closing = plan.messages.into_iter().filter(|m| m.closing);
        closing
            .map(|m| (m.author, m.state, m.text))
            .collect::<Vec<_>>()
    };
    let mut summaries = said().await;
    for _ in 0..200 {
        if summaries
            .iter()
            .all(|(_, _, text)| text.contains("The copy of"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        summaries = said().await;
    }
    assert_eq!(summaries.len(), 2, "{summaries:?}");
    for (author, state, text) in &summaries {
        assert_eq!(*state, PlanState::Done);
        let wanted = match author.as_str() {
            "merged" => {
                "*The copy of merged is deleted with its branch merged: \
                         the project has all of its work.*"
            }
            _ => {
                "*The copy of open stays: 2 commits are not merged into main. \
                  You find it under Source control, Worktrees.*"
            }
        };
        assert!(text.ends_with(wanted), "{text}");
    }
    assert_eq!(is_there(&c, &merged, "merged").await, [false; 4]);
    assert_eq!(is_there(&c, &open, "open").await, [true; 4]);
    assert_eq!(
        fs::read_to_string(copy_dir(&c, &open.folder).join("most.txt")).unwrap(),
        "most"
    );
}
