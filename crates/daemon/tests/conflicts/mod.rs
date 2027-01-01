//! Merges, rebases and the like that stop at conflicts.

use protocol::{
    Conflict, ConflictRequest, Conflicted, Discarding, FinishRequest, KeptWhen, MergeKind, Merging,
    Side, Solution, SolveRequest,
};

use super::*;

type Answer<T> = Result<T, (StatusCode, String)>;

impl Cockpit {
    async fn conflict(&self, path: &str) -> Answer<Conflict> {
        let path = path.to_owned();
        self.post("app/changes/conflict", &ConflictRequest { path })
            .await
    }

    async fn solve(&self, file: &Conflicted, how: Solution) -> Answer<Discarding> {
        let wanted = SolveRequest {
            path: file.path.clone(),
            fingerprint: file.fingerprint.clone(),
            how,
        };
        self.post("app/changes/solve", &wanted).await
    }

    async fn finish(&self, shown: &Changes, stop: bool) -> Answer<Discarding> {
        let wanted = FinishRequest {
            anyway: None,
            kind: merging(shown).kind,
            head: shown.head.clone(),
            stop,
        };
        self.post("app/changes/finish", &wanted).await
    }
}

fn merging(changes: &Changes) -> &Merging {
    changes.merging.as_ref().expect("a merge")
}

fn in_conflict<'a>(changes: &'a Changes, path: &str) -> &'a Conflicted {
    let mut files = merging(changes).files.iter();
    files.find(|file| file.path == path).unwrap()
}

/// `side` and `main` have both changed the first and the last line of `a.txt`.
fn apart() -> (Cockpit, Work) {
    let (cockpit, app) = Cockpit::with_commit();
    app.write("a.txt", "1\n2\n3\n4\n5\n6\n7\n");
    app.write("image", b"\0base");
    app.write("gone here", "x\n");
    app.write("gone there", "x\n");
    app.git(&["add", "."]);
    app.git(&["commit", "-qm", "Base"]);
    app.git(&["checkout", "-qb", "side"]);
    app.write("a.txt", "side 1\n2\n3\n4\n5\n6\nside 7\n");
    app.write("c.txt", "side only\n");
    app.git(&["commit", "-qam", "Side"]);
    app.git(&["checkout", "-q", "main"]);
    app.write("a.txt", "main 1\n2\n3\n4\n5\n6\nmain 7\n");
    app.git(&["commit", "-qam", "Main"]);
    (cockpit, app)
}

#[tokio::test]
async fn solves_and_finishes_a_merge() {
    let (cockpit, app) = apart();
    app.write("untracked", "mine\n");
    assert!(!app.try_git(&["merge", "side"]).0);
    let shown = cockpit.changes().await;
    let state = merging(&shown);
    assert_eq!((state.kind, state.solved), (MergeKind::Merge, 0));
    assert_eq!((&state.this[..], &state.incoming[..]), ("main", "side"));
    let conflict = cockpit.conflict("a.txt").await.unwrap();
    assert_eq!(conflict.pieces.len(), 2);
    let first = &conflict.pieces[0];
    assert_eq!(first.this, ["main 1"]);
    assert_eq!(first.incoming, ["side 1"]);
    assert_eq!(first.after, ["2", "3", "4"]);

    let refused = cockpit.finish(&shown, false).await.unwrap_err();
    assert!(refused.1.contains("still in conflict"));
    let refused = cockpit.solve(&conflict.file, Solution::AsItIs).await;
    assert!(refused.unwrap_err().1.contains("marks"));

    let (with_marks, index) = (app.read("a.txt"), app.index());
    let how = Solution::Pieces(vec![Side::Both, Side::Incoming]);
    let done = cockpit.solve(&conflict.file, how.clone()).await.unwrap();
    assert_eq!(app.read("a.txt"), "main 1\nside 1\n2\n3\n4\n5\n6\nside 7\n");
    let state = merging(&done.changes);
    assert_eq!((state.files.len(), state.solved), (0, 1));

    // Taking that back makes it a conflict again.
    cockpit.bring_back(&done.id.unwrap(), false).await.unwrap();
    assert_eq!((app.read("a.txt"), app.index()), (with_marks, index));
    let conflict = cockpit.conflict("a.txt").await.unwrap();
    let done = cockpit.solve(&conflict.file, how).await.unwrap();

    let done = cockpit.finish(&done.changes, false).await.unwrap();
    assert_eq!(done.changes.merging, None);
    assert_eq!(names(&done.changes), ["untracked"]);
    let parents = app.git(&["log", "-1", "--format=%p"]);
    assert_eq!(parents.split_whitespace().count(), 2);
    let merged = app.git(&["show", "HEAD:a.txt"]);
    assert!(merged.starts_with("main 1\nside 1\n"));
    app.has_no_leftovers();
}

#[tokio::test]
async fn refuses_when_the_file_has_changed() {
    let (cockpit, app) = apart();
    app.try_git(&["merge", "side"]);
    let conflict = cockpit.conflict("a.txt").await.unwrap();
    let by_hand = app.read("a.txt").replace("3\n", "three\n");
    app.write("a.txt", &by_hand);
    let how = Solution::Pieces(vec![Side::This, Side::This]);
    let refused = cockpit.solve(&conflict.file, how.clone()).await;
    assert_eq!(refused.unwrap_err().0, StatusCode::CONFLICT);
    assert_eq!(app.read("a.txt"), by_hand);
    // Edits between the conflicts stay.
    let conflict = cockpit.conflict("a.txt").await.unwrap();
    cockpit.solve(&conflict.file, how).await.unwrap();
    assert_eq!(app.read("a.txt"), "main 1\n2\nthree\n4\n5\n6\nmain 7\n");
    let refused = cockpit.conflict("b.txt").await.unwrap_err();
    assert_eq!(refused.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn edited_by_hand_and_broken_marks() {
    let (cockpit, app) = apart();
    app.try_git(&["merge", "side"]);
    app.write("a.txt", "<<<<<<< HEAD\nonly a start\n");
    let conflict = cockpit.conflict("a.txt").await.unwrap();
    assert!(conflict.broken);
    let refused = cockpit.solve(&conflict.file, Solution::AsItIs).await;
    assert!(refused.is_err());
    app.write("a.txt", "by hand\n");
    let conflict = cockpit.conflict("a.txt").await.unwrap();
    assert!(!conflict.broken && !conflict.whole_only && conflict.pieces.is_empty());
    let done = cockpit.solve(&conflict.file, Solution::AsItIs).await;
    cockpit.finish(&done.unwrap().changes, false).await.unwrap();
    assert_eq!(app.git(&["show", "HEAD:a.txt"]), "by hand\n");
}

#[tokio::test]
async fn files_that_one_side_deleted_and_binary_ones() {
    let (cockpit, app) = apart();
    app.write("image", b"\0main");
    app.write("gone there", "changed here\n");
    app.git(&["rm", "-q", "gone here"]);
    app.git(&["commit", "-qam", "More here"]);
    app.git(&["checkout", "-q", "side"]);
    app.write("image", b"\0side");
    app.write("gone here", "changed there\n");
    app.git(&["rm", "-q", "gone there"]);
    app.git(&["commit", "-qam", "More there"]);
    app.git(&["checkout", "-q", "main"]);
    app.try_git(&["merge", "side"]);

    let shown = cockpit.changes().await;
    let sides = |path: &str| {
        let file = in_conflict(&shown, path);
        (file.this, file.incoming)
    };
    assert_eq!(sides("gone here"), (false, true));
    assert_eq!(sides("gone there"), (true, false));
    assert_eq!(sides("image"), (true, true));
    assert!(cockpit.conflict("image").await.unwrap().whole_only);
    for path in ["gone here", "gone there", "image"] {
        let file = in_conflict(&shown, path);
        let how = Solution::File(Side::Incoming);
        cockpit.solve(file, how).await.unwrap();
    }
    assert_eq!(app.read("gone here"), "changed there\n");
    assert!(!app.dir.join("gone there").exists());
    assert_eq!(fs::read(app.dir.join("image")).unwrap(), b"\0side");
    // What was deleted can be brought back as well.
    let kept = cockpit.kept().await;
    let deleted = kept.iter().find(|kept| kept.files == ["gone there"]);
    let id = &deleted.unwrap().id;
    cockpit.bring_back(id, false).await.unwrap();
    assert_eq!(app.read("gone there"), "changed here\n");
}

#[tokio::test]
async fn in_a_rebase_this_is_still_the_users_branch() {
    let (cockpit, app) = apart();
    app.git(&["checkout", "-q", "side"]);
    app.write("a.txt", "side again\n2\n3\n4\n5\n6\nside 7\n");
    app.git(&["commit", "-qam", "Again"]);
    app.try_git(&["rebase", "main"]);
    let shown = cockpit.changes().await;
    let state = merging(&shown);
    assert_eq!(state.kind, MergeKind::Rebase);
    assert_eq!(state.incoming, "main");
    assert!(state.this.starts_with("side: ") && state.this.ends_with(" Side"));
    let conflict = cockpit.conflict("a.txt").await.unwrap();
    assert_eq!(conflict.pieces[0].this, ["side 1"]);
    let how = Solution::Pieces(vec![Side::Incoming, Side::This]);
    let done = cockpit.solve(&conflict.file, how).await.unwrap();
    assert_eq!(app.read("a.txt"), "main 1\n2\n3\n4\n5\n6\nside 7\n");

    // The next commit is in conflict too, which is no failure.
    let next = cockpit.finish(&done.changes, false).await.unwrap().changes;
    assert!(merging(&next).this.ends_with(" Again"));
    let file = in_conflict(&next, "a.txt");
    let done = cockpit.solve(file, Solution::File(Side::This)).await;
    let done = cockpit.finish(&done.unwrap().changes, false).await.unwrap();
    assert_eq!(done.changes.merging, None);
    assert_eq!(done.changes.branch.as_deref(), Some("side"));
    assert_eq!(app.read("a.txt"), "side again\n2\n3\n4\n5\n6\nside 7\n");
}

#[tokio::test]
async fn stopping_goes_back_and_keeps_the_work() {
    let (cockpit, app) = apart();
    app.write("b.txt", "not committed\n");
    app.write("untracked", "mine\n");
    let index = app.index();
    app.try_git(&["merge", "side"]);
    let half = app.read("a.txt").replace("3\n", "half done\n");
    app.write("a.txt", &half);
    let shown = cockpit.changes().await;
    let done = cockpit.finish(&shown, true).await.unwrap();
    assert_eq!(done.changes.merging, None);
    assert_eq!(app.read("a.txt"), "main 1\n2\n3\n4\n5\n6\nmain 7\n");
    assert_eq!(app.index(), index);
    assert_eq!(app.read("b.txt"), "not committed\n");
    assert_eq!(app.read("untracked"), "mine\n");
    let kept = cockpit.kept().await;
    assert_eq!(kept[0].when, KeptWhen::Stopped);
    assert_eq!(done.id.as_ref(), Some(&kept[0].id));
    cockpit.bring_back(&kept[0].id, false).await.unwrap();
    // The text comes back, but not a conflict of a merge that is no more.
    assert_eq!((app.read("a.txt"), app.index()), (half, index));
}

#[tokio::test]
async fn cherry_picks_and_reverts() {
    let (cockpit, app) = apart();
    app.try_git(&["cherry-pick", "side"]);
    let shown = cockpit.changes().await;
    assert_eq!(merging(&shown).kind, MergeKind::CherryPick);
    assert!(merging(&shown).incoming.ends_with(" Side"));
    let conflict = cockpit.conflict("a.txt").await.unwrap();
    let how = Solution::Pieces(vec![Side::This, Side::This]);
    let done = cockpit.solve(&conflict.file, how).await.unwrap();
    cockpit.finish(&done.changes, false).await.unwrap();
    assert_eq!(app.git(&["log", "-1", "--format=%s"]), "Side\n");

    app.write("a.txt", "other\n2\n3\n4\n5\n6\nother\n");
    app.git(&["commit", "-qam", "Other"]);
    app.try_git(&["revert", "--no-edit", "HEAD~2"]);
    let shown = cockpit.changes().await;
    assert_eq!(merging(&shown).kind, MergeKind::Revert);
    // With this branch's side everywhere, nothing is left of it.
    app.write("b.txt", "not staged\n");
    let file = in_conflict(&shown, "a.txt");
    let done = cockpit.solve(file, Solution::File(Side::This)).await;
    let done = cockpit.finish(&done.unwrap().changes, false).await.unwrap();
    assert_eq!(done.changes.merging, None);
    assert_eq!(done.changes.head, shown.head);
    assert_eq!(app.read("b.txt"), "not staged\n");
}

#[tokio::test]
async fn conflicts_after_a_stash_and_no_discarding_in_a_merge() {
    let (cockpit, app) = apart();
    app.write("a.txt", "stashed\n2\n3\n4\n5\n6\n7\n");
    app.git(&["stash", "-q"]);
    app.write("a.txt", "newer\n2\n3\n4\n5\n6\n7\n");
    app.git(&["commit", "-qam", "Newer"]);
    app.try_git(&["stash", "pop"]);
    let shown = cockpit.changes().await;
    assert_eq!(merging(&shown).kind, MergeKind::Loose);
    let conflict = cockpit.conflict("a.txt").await.unwrap();
    assert_eq!(conflict.pieces[0].incoming, ["stashed"]);
    let how = Solution::Pieces(vec![Side::Incoming; conflict.pieces.len()]);
    let done = cockpit.solve(&conflict.file, how).await.unwrap();
    assert_eq!(done.changes.merging, None);
    assert!(app.read("a.txt").starts_with("stashed\n"));
    app.git(&["reset", "-q", "--hard"]);

    app.write("b.txt", "mine\n");
    app.try_git(&["merge", "side"]);
    let shown = cockpit.changes().await;
    let files = request(&shown, &["b.txt"]).files;
    let wanted = json!({"branch": shown.branch, "head": shown.head, "files": files});
    let refused = cockpit
        .post::<Discarding>("app/changes/discard", &wanted)
        .await;
    assert!(refused.unwrap_err().1.contains("A merge is in progress"));
}

#[tokio::test]
async fn merges_what_the_remote_has() {
    let (cockpit, app) = apart();
    app.add_remote();
    app.git(&["push", "-q", "origin", "side:main"]);
    app.git(&["fetch", "-q"]);
    app.git(&["branch", "-q", "--set-upstream-to=origin/main"]);
    let shown = cockpit.changes().await;
    assert_eq!((shown.push.ahead, shown.push.behind), (1, 1));
    let wanted = at(&shown, "", None);
    app.write("c.txt", "in the way\n");
    let refused = cockpit.post::<Changes>("app/changes/merge", &wanted).await;
    assert!(refused.unwrap_err().1.contains("c.txt"));
    assert_eq!(app.read("c.txt"), "in the way\n");
    app.git(&["checkout", "-q", "c.txt"]);
    let merged = cockpit.post::<Changes>("app/changes/merge", &wanted).await;
    let merged = merged.unwrap();
    assert_eq!(merging(&merged).incoming, "origin/main");
    assert_eq!(merging(&merged).files.len(), 1);
}

#[tokio::test]
async fn going_on_never_drops_what_is_not_staged() {
    let (cockpit, app) = apart();
    // Stopped by the user, with nothing in conflict and nothing staged.
    app.git(&[
        "-c",
        "sequence.editor=perl -i -pe 's/^pick/edit/'",
        "rebase",
        "-qi",
        "HEAD~1",
    ]);
    app.write("b.txt", "not staged\n");
    let shown = cockpit.changes().await;
    assert_eq!(merging(&shown).kind, MergeKind::Rebase);
    let refused = cockpit.finish(&shown, false).await;
    assert_eq!(app.read("b.txt"), "not staged\n");
    assert!(refused.is_err());
    app.git(&["checkout", "-q", "b.txt"]);
    let done = cockpit.finish(&shown, false).await.unwrap();
    assert_eq!(done.changes.merging, None);
    assert_eq!(app.git(&["log", "-1", "--format=%s"]), "Main\n");
}

#[tokio::test]
async fn nothing_left_of_a_commit_in_a_rebase() {
    let (cockpit, app) = apart();
    app.git(&["checkout", "-q", "side"]);
    app.git(&["reset", "-q", "--hard", "HEAD~1"]);
    app.write("a.txt", "side 1\n2\n3\n4\n5\n6\n7\n");
    app.git(&["commit", "-qam", "Only a"]);
    app.try_git(&["rebase", "main"]);
    let shown = cockpit.changes().await;
    let file = in_conflict(&shown, "a.txt");
    let done = cockpit.solve(file, Solution::File(Side::Incoming)).await;
    let done = cockpit.finish(&done.unwrap().changes, false).await.unwrap();
    assert_eq!(done.changes.merging, None);
    assert_eq!(app.git(&["log", "-1", "--format=%s"]), "Main\n");
}

#[tokio::test]
async fn staged_with_marks_is_not_committed() {
    let (cockpit, app) = apart();
    app.try_git(&["merge", "side"]);
    app.git(&["add", "a.txt"]);
    let shown = cockpit.changes().await;
    let refused = cockpit.finish(&shown, false).await.unwrap_err();
    assert!(refused.1.contains("a.txt still has marks"));
    app.write("a.txt", "solved\n");
    app.git(&["add", "a.txt"]);
    cockpit.finish(&shown, false).await.unwrap();
}

#[tokio::test]
async fn a_deleted_file_that_was_edited_can_stay() {
    let (cockpit, app) = apart();
    app.git(&["rm", "-q", "a.txt"]);
    app.git(&["commit", "-qm", "Without a"]);
    app.try_git(&["merge", "side"]);
    assert!(!cockpit.conflict("a.txt").await.unwrap().edited);
    app.write("a.txt", "put together by hand\n");
    let conflict = cockpit.conflict("a.txt").await.unwrap();
    assert!(conflict.edited);
    let done = cockpit.solve(&conflict.file, Solution::AsItIs).await;
    cockpit.finish(&done.unwrap().changes, false).await.unwrap();
    assert_eq!(app.git(&["show", "HEAD:a.txt"]), "put together by hand\n");
}

#[tokio::test]
async fn solving_much_does_not_push_out_what_was_discarded() {
    let (cockpit, app) = apart();
    app.write("b.txt", "discarded\n");
    let shown = cockpit.changes().await;
    let files = request(&shown, &["b.txt"]).files;
    let wanted = json!({"branch": shown.branch, "head": shown.head, "files": files});
    let done = cockpit
        .post::<Discarding>("app/changes/discard", &wanted)
        .await
        .unwrap();
    app.try_git(&["merge", "side"]);
    for _ in 0..32 {
        let shown = cockpit.changes().await;
        let file = in_conflict(&shown, "a.txt");
        let how = Solution::File(Side::This);
        cockpit.solve(file, how).await.unwrap();
        app.git(&["checkout", "-q", "--merge", "a.txt"]);
    }
    let kept = cockpit.kept().await;
    assert!(kept.iter().any(|kept| Some(&kept.id) == done.id.as_ref()));
}

#[tokio::test]
async fn lines_that_look_like_marks_are_not_split_wrongly() {
    let (cockpit, app) = apart();
    app.write("a.txt", "Title here\n=======\ntext\n");
    app.git(&["commit", "-qam", "A heading"]);
    app.try_git(&["merge", "side"]);
    let conflict = cockpit.conflict("a.txt").await.unwrap();
    assert!(conflict.broken, "{conflict:?}");
}

#[tokio::test]
async fn a_large_file_with_marks_is_not_solved() {
    let (cockpit, app) = apart();
    app.try_git(&["merge", "side"]);
    let large = app.read("a.txt") + &"a line\n".repeat(200_000);
    app.write("a.txt", &large);
    let conflict = cockpit.conflict("a.txt").await.unwrap();
    assert!(conflict.whole_only);
    let refused = cockpit.solve(&conflict.file, Solution::AsItIs).await;
    assert!(refused.unwrap_err().1.contains("marks"));
}

#[tokio::test]
async fn names_with_accents_in_either_form() {
    let (cockpit, app) = Cockpit::with_commit();
    let name = "u\u{308}ber.txt";
    app.write(name, "1\n");
    app.git(&["add", "."]);
    app.git(&["commit", "-qm", "Base"]);
    app.git(&["checkout", "-qb", "side"]);
    app.write(name, "side\n");
    app.git(&["commit", "-qam", "Side"]);
    app.git(&["checkout", "-q", "main"]);
    app.write(name, "main\n");
    app.git(&["commit", "-qam", "Main"]);
    app.try_git(&["merge", "side"]);
    let shown = cockpit.changes().await;
    let path = merging(&shown).files[0].path.clone();
    let conflict = cockpit.conflict(&path).await.unwrap();
    assert_eq!(conflict.pieces.len(), 1, "{conflict:?}");
}

#[tokio::test]
async fn a_merge_with_a_new_secret_waits_for_a_word_of_the_user() {
    let (cockpit, app) = apart();
    // What the other branch has is committed already.
    app.git(&["checkout", "-q", "side"]);
    app.write("there.txt", &token());
    app.git(&["add", "."]);
    app.git(&["commit", "-qm", "There"]);
    app.git(&["checkout", "-q", "main"]);
    assert!(!app.try_git(&["merge", "side"]).0);
    app.write("a.txt", &format!("solved\n{}\n", token()));
    app.git(&["add", "a.txt"]);
    let shown = cockpit.changes().await;
    let refused = cockpit.finish(&shown, false).await.unwrap_err();
    assert!(
        refused.1.contains("a.txt:2 (GitHub token)"),
        "{}",
        refused.1
    );
    assert!(!refused.1.contains("there.txt"), "{}", refused.1);

    let mut wanted = FinishRequest {
        anyway: Some("another".into()),
        kind: MergeKind::Merge,
        head: shown.head.clone(),
        stop: false,
    };
    let url = cockpit.url("app/changes/finish");
    let asked = cockpit.http.post(url).bearer_auth(TOKEN).json(&wanted);
    let stopped: CommitStopped = asked.send().await.unwrap().json().await.unwrap();
    wanted.anyway = Some(stopped.secrets.unwrap().seen);
    let done: Discarding = cockpit.post("app/changes/finish", &wanted).await.unwrap();
    assert_eq!(done.changes.merging, None);
}
