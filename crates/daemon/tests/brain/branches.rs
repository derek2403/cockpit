//! The branches of clusters: what the review says before they are merged.
use std::collections::BTreeMap;

use protocol::{BranchReview, Forecast};

use super::{
    board::{apply_latest, git_in, in_app, init_repo, ready},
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
