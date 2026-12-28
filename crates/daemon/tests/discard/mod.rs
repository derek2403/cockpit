//! Discarding, bringing back, and committing parts of a file.

use std::collections::BTreeMap;

use protocol::{BringBack, BroughtBack, DiscardRequest, Discarding, Kept, KeptWhen};

use super::*;

const LONG: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n";

type Answer<T> = Result<T, (StatusCode, String)>;

impl Cockpit {
    async fn discard(&self, shown: &Changes, files: Vec<PickedFile>) -> Answer<Discarding> {
        let wanted = DiscardRequest {
            branch: shown.branch.clone(),
            head: shown.head.clone(),
            files,
        };
        self.post("app/changes/discard", &wanted).await
    }

    async fn discard_whole(&self, shown: &Changes, paths: &[&str]) -> Answer<Discarding> {
        self.discard(shown, request(shown, paths).files).await
    }

    pub async fn bring_back(&self, id: &str, replace: bool) -> Answer<BroughtBack> {
        let id = id.to_owned();
        self.post("app/changes/bring-back", &BringBack { id, replace })
            .await
    }

    pub async fn kept(&self) -> Vec<Kept> {
        self.get("app/changes/discarded").await.unwrap()
    }

    /// A file with only these of its blocks.
    async fn blocks(&self, shown: &Changes, path: &str, wanted: &[usize]) -> PickedFile {
        let file = file(shown, path);
        let diff = self.diff(file).await.unwrap();
        PickedFile {
            path: path.to_owned(),
            fingerprint: file.fingerprint.clone(),
            blocks: Some(wanted.iter().map(|&n| diff.blocks[n].clone()).collect()),
        }
    }
}

impl Work {
    pub fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.join(name)).unwrap()
    }

    /// Everything in the folder but `.git`, with modes and links.
    fn all(&self) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
        fn walk(dir: &Path, all: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                if path.ends_with(".git") {
                    continue;
                }
                if meta.is_dir() {
                    walk(&path, all);
                    continue;
                }
                let bytes = match meta.is_symlink() {
                    true => fs::read_link(&path)
                        .unwrap()
                        .into_os_string()
                        .into_encoded_bytes(),
                    false => fs::read(&path).unwrap(),
                };
                all.insert(path, (meta.permissions().mode(), bytes));
            }
        }
        let mut all = BTreeMap::new();
        walk(&self.dir, &mut all);
        all
    }

    pub fn index(&self) -> String {
        self.git(&["ls-files", "--stage"])
    }

    pub fn has_no_leftovers(&self) {
        let left = fs::read_dir(self.dir.join(".git")).unwrap();
        let mut left = left.map(|entry| entry.unwrap().file_name());
        assert!(!left.any(|name| name.to_str().unwrap().starts_with("cockpit-")));
    }

    fn mode(&self, name: &str, mode: u32) {
        fs::set_permissions(self.dir.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
}

#[tokio::test]
async fn discards_all_kinds_and_brings_them_back() {
    let (cockpit, app) = Cockpit::with_commit();
    app.write(".gitignore", "ignored\n");
    app.write("moved.txt", LONG);
    app.write("was-file", "x\n");
    app.write("folder/one", "1\n");
    app.write("run.sh", "#!/bin/sh\n");
    app.write("image", b"\0\x01\xff");
    app.git(&["add", "."]);
    app.git(&["commit", "-qm", "More"]);
    let clean = app.all();

    app.write("a.txt", "one\nchanged\nthree");
    app.mode("a.txt", 0o600);
    fs::remove_file(app.dir.join("b.txt")).unwrap();
    app.git(&["mv", "moved.txt", "new name.txt"]);
    app.write("new name.txt", format!("{LONG}13\n"));
    app.mode("run.sh", 0o755);
    app.write("image", b"\0\x02\xfe\r\n");
    app.write("sub/dir/untracked", b"\0bin");
    app.write("ignored", "mine\n");
    // A link for a file, a folder for a file and the other way round.
    fs::remove_file(app.dir.join("c.txt")).unwrap();
    symlink("/nowhere\nelse", app.dir.join("c.txt")).unwrap();
    fs::remove_file(app.dir.join("was-file")).unwrap();
    app.write("was-file/inside", "y\n");
    fs::remove_dir_all(app.dir.join("folder")).unwrap();
    app.write("folder", "now a file\n");
    for name in ODD_NAMES {
        app.write(name, name);
    }
    app.git(&["add", "a.txt", "tab\there"]);
    app.git(&["add", "-N", "--", "-rf"]);
    let (dirty, index) = (app.all(), app.index());

    let shown = cockpit.changes().await;
    assert!(shown.can_discard);
    let all = names(&shown);
    let mut done = cockpit.discard_whole(&shown, &all).await.unwrap();
    // What these had hidden.
    let hidden = done.changes.clone();
    assert_eq!(names(&hidden), ["folder/one", "was-file"]);
    let first = done.id;
    done = cockpit
        .discard_whole(&hidden, &names(&hidden))
        .await
        .unwrap();
    assert_eq!(names(&done.changes), Vec::<&str>::new());
    assert_eq!(done.warning, None);
    let mut expected = clean.clone();
    let ignored = app.dir.join("ignored");
    expected.insert(ignored.clone(), dirty[&ignored].clone());
    let mut now = app.all();
    // Only the owner could read it, and that is still so.
    let a = app.dir.join("a.txt");
    assert_eq!(now[&a].0 & 0o777, 0o600);
    now.get_mut(&a).unwrap().0 = expected[&a].0;
    assert_eq!(now, expected);
    assert!(!app.dir.join("sub").exists());
    assert_eq!(app.git(&["status", "--porcelain"]), "");
    app.has_no_leftovers();

    let kept = cockpit.kept().await;
    assert_eq!(kept.len(), 2);
    assert_eq!(kept[0].when, KeptWhen::Discarded);
    let ids = [&kept[0].id, &kept[1].id];
    assert_eq!(ids.map(Some), [done.id.as_ref(), first.as_ref()]);
    assert!(kept[1].files.contains(&"a.txt".to_owned()));
    // Lists of commits do not show it, and git finds nothing wrong with it.
    assert_eq!(app.git(&["log", "--all", "--format=%s"]), "More\nFirst\n");
    app.git(&["gc", "-q", "--prune=now"]);
    app.git(&["fsck", "--strict"]);

    // A folder is in the way of the file, so that nothing happens before the later one is back.
    let clean = app.all();
    let refused = cockpit.bring_back(&kept[1].id, false).await.unwrap_err();
    assert!(refused.1.contains("in the way"), "{refused:?}");
    assert_eq!(app.all(), clean);
    cockpit.bring_back(&kept[0].id, false).await.unwrap();
    let back = cockpit.bring_back(&kept[1].id, false).await.unwrap();
    assert_eq!(back.newer, Vec::<String>::new());
    assert_eq!(app.all(), dirty);
    assert_eq!(back.changes.total, shown.total);
    // Only what `add -N` had noted is not staged again.
    let index: Vec<&str> = index.lines().filter(|l| !l.ends_with("-rf")).collect();
    assert_eq!(app.index().lines().collect::<Vec<_>>(), index);
    assert_eq!(cockpit.kept().await, []);
    app.has_no_leftovers();
}

#[tokio::test]
async fn other_files_and_the_index_stay() {
    let (cockpit, app) = Cockpit::with_commit();
    app.write("a.txt", "mine\n");
    app.write("b.txt", "staged\n");
    app.git(&["add", "b.txt"]);
    app.write("b.txt", "staged\nand more\n");
    app.write("new", "n\n");
    let index = app.index();
    let shown = cockpit.changes().await;
    cockpit.discard_whole(&shown, &["a.txt"]).await.unwrap();
    assert_eq!(app.read("a.txt"), "one\ntwo\nthree\n");
    assert_eq!(app.read("b.txt"), "staged\nand more\n");
    assert_eq!((app.read("new").as_str(), app.index()), ("n\n", index));
}

#[tokio::test]
async fn refuses_what_is_stale_or_not_its_own() {
    let (cockpit, app) = Cockpit::with_commit();
    app.write("a.txt", "mine\n");
    app.write("b.txt", "mine\n");
    let inner = app.at(&app.dir.join("inner"));
    fs::create_dir(&inner.dir).unwrap();
    inner.git(&["init", "-q"]);
    inner.write("x", "1");
    let shown = cockpit.changes().await;
    let refused = cockpit.discard_whole(&shown, &["inner"]).await;
    assert!(refused.unwrap_err().1.contains("cannot be discarded"));
    app.write("a.txt", "newer\n");
    let refused = cockpit.discard_whole(&shown, &["b.txt", "a.txt"]).await;
    assert_eq!(refused.unwrap_err().0, StatusCode::CONFLICT);
    assert_eq!(app.read("a.txt"), "newer\n");
    assert_eq!(app.read("b.txt"), "mine\n");
    let mut wanted = request(&cockpit.changes().await, &["a.txt"]).files;
    wanted[0].path = "../../.gitconfig".into();
    let refused = cockpit.discard(&shown, wanted).await;
    assert_eq!(refused.unwrap_err().0, StatusCode::CONFLICT);
    assert_eq!(cockpit.kept().await, []);
}

#[tokio::test]
async fn never_through_a_link() {
    let (cockpit, app) = Cockpit::with_commit();
    app.write("dir/x", "1\n");
    app.git(&["add", "dir"]);
    app.git(&["commit", "-qm", "dir"]);
    fs::remove_dir_all(app.dir.join("dir")).unwrap();
    let outside = app.home.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("x"), "precious\n").unwrap();
    symlink(&outside, app.dir.join("dir")).unwrap();
    let is_safe = || fs::read_to_string(outside.join("x")).unwrap() == "precious\n";

    let shown = cockpit.changes().await;
    let link = cockpit.discard_whole(&shown, &["dir"]).await.unwrap();
    let file = cockpit.discard_whole(&link.changes, &["dir/x"]).await;
    assert_eq!(app.read("dir/x"), "1\n");
    assert!(is_safe());

    // With the link back in place, the deletion must not reach through it.
    fs::remove_dir_all(app.dir.join("dir")).unwrap();
    symlink(&outside, app.dir.join("dir")).unwrap();
    let id = file.unwrap().id.unwrap();
    let _ = cockpit.bring_back(&id, true).await;
    assert_eq!(fs::read_link(app.dir.join("dir")).unwrap(), outside);
    assert!(is_safe());
    app.has_no_leftovers();
}

#[tokio::test]
async fn bringing_back_never_replaces_newer_work_silently() {
    let (cockpit, app) = Cockpit::with_commit();
    app.write("a.txt", "first\n");
    app.write("b.txt", "first b\n");
    let shown = cockpit.changes().await;
    let done = cockpit.discard_whole(&shown, &["a.txt", "b.txt"]).await;
    let id = done.unwrap().id.unwrap();
    app.write("a.txt", "second\n");
    let asked = cockpit.bring_back(&id, false).await.unwrap();
    assert_eq!(asked.newer, ["a.txt"]);
    assert_eq!(app.read("a.txt"), "second\n");
    assert_eq!(app.read("b.txt"), "one\ntwo\nthree\n");

    cockpit.bring_back(&id, true).await.unwrap();
    assert_eq!(app.read("a.txt"), "first\n");
    assert_eq!(app.read("b.txt"), "first b\n");
    let kept = cockpit.kept().await;
    assert_eq!((kept.len(), kept[0].when), (1, KeptWhen::Replaced));
    cockpit.bring_back(&kept[0].id, false).await.unwrap();
    assert_eq!(app.read("a.txt"), "second\n");
    assert!(cockpit.bring_back("gone", false).await.is_err());
}

#[tokio::test]
async fn keeps_the_last_ones() {
    let (cockpit, app) = Cockpit::with_commit();
    for n in 0..32 {
        app.write("a.txt", format!("{n}\n"));
        let shown = cockpit.changes().await;
        cockpit.discard_whole(&shown, &["a.txt"]).await.unwrap();
    }
    let kept = cockpit.kept().await;
    assert_eq!(kept.len(), 30);
    cockpit.bring_back(&kept[0].id, false).await.unwrap();
    assert_eq!(app.read("a.txt"), "31\n");
}

#[tokio::test]
async fn commits_and_discards_blocks() {
    let (cockpit, app) = Cockpit::with_commit();
    app.write("long", LONG);
    app.write("dos", "a\r\nb\r\nc\r\nd");
    app.git(&["add", "."]);
    app.git(&["commit", "-qm", "Long"]);
    app.write("long", "0\n1\n2\n3\nfour\n5\n6\n7\n8\n9\n10\n11\n12");
    app.write("dos", "A\r\nb\r\nc\r\nD\r\n");
    app.write("new", "n\nm");
    app.write("a.txt", "staged\n");
    app.git(&["add", "a.txt"]);

    let shown = cockpit.changes().await;
    let mut wanted = request(&shown, &["new"]);
    wanted.files = vec![
        cockpit.blocks(&shown, "long", &[1]).await,
        cockpit.blocks(&shown, "dos", &[1]).await,
        cockpit.blocks(&shown, "new", &[0]).await,
    ];
    let disk = app.all();
    let done: Committed = cockpit.post("app/changes/commit", &wanted).await.unwrap();
    assert_eq!(app.all(), disk);
    let long = app.git(&["show", "HEAD:long"]);
    assert_eq!(long, LONG.replace("4\n", "four\n"));
    assert_eq!(app.git(&["show", "HEAD:dos"]), "a\r\nb\r\nc\r\nD\r\n");
    assert_eq!(app.git(&["show", "HEAD:new"]), "n\nm");
    assert_eq!(names(&done.changes), ["a.txt", "dos", "long"]);
    let staged = app.git(&["diff", "--cached", "--name-only"]);
    assert_eq!(staged, "a.txt\n");

    // The rest, one block at a time.
    let shown = done.changes;
    app.git(&["add", "long"]);
    let first = cockpit.blocks(&shown, "long", &[0]).await;
    let done = cockpit.discard(&shown, vec![first.clone()]).await.unwrap();
    let without = "1\n2\n3\nfour\n5\n6\n7\n8\n9\n10\n11\n12";
    assert_eq!(app.read("long"), without);
    // It was staged as a whole, and is so without the block.
    assert_eq!(app.git(&["show", ":long"]), without);
    assert_eq!(app.read("dos"), "A\r\nb\r\nc\r\nD\r\n");
    let refused = cockpit.discard(&shown, vec![first]).await;
    assert_eq!(refused.unwrap_err().0, StatusCode::CONFLICT);
    cockpit.bring_back(&done.id.unwrap(), false).await.unwrap();
    assert_eq!(app.all(), disk);
}

#[tokio::test]
async fn a_block_has_to_be_as_it_was_shown() {
    let (cockpit, app) = Cockpit::with_commit();
    app.write("a.txt", "ONE\ntwo\nTHREE\n");
    let shown = cockpit.changes().await;
    let mut wanted = request(&shown, &["a.txt"]);
    wanted.files = vec![cockpit.blocks(&shown, "a.txt", &[1]).await];
    app.write("a.txt", "ONE\ntwo\nother\n");
    let commit = async |wanted: &CommitRequest| {
        let done = cockpit.post::<Committed>("app/changes/commit", wanted);
        done.await.map_err(|e| e.0)
    };
    // Even with the present file.
    let now = cockpit.changes().await;
    wanted.files[0].fingerprint = file(&now, "a.txt").fingerprint.clone();
    assert_eq!(commit(&wanted).await.unwrap_err(), StatusCode::CONFLICT);
    wanted.files[0].blocks = Some(Vec::new());
    assert_eq!(commit(&wanted).await.unwrap_err(), StatusCode::BAD_REQUEST);
    // The same block, though something else has changed.
    wanted.files = vec![cockpit.blocks(&now, "a.txt", &[0]).await];
    app.write("a.txt", "ONE\ntwo\nthree\nfour\n");
    let now = cockpit.changes().await;
    wanted.files[0].fingerprint = file(&now, "a.txt").fingerprint.clone();
    commit(&wanted).await.unwrap();
    assert_eq!(app.git(&["show", "HEAD:a.txt"]), "ONE\ntwo\nthree\n");
}

#[tokio::test]
async fn line_ends_that_git_converts() {
    let (cockpit, app) = Cockpit::with_commit();
    app.write(".gitattributes", "*.crlf text eol=crlf\n*.lf text\n");
    app.write("x.crlf", "1\r\n2\r\n3\r\n");
    app.write("x.lf", "1\n2\n3\n");
    app.git(&["add", "."]);
    app.git(&["commit", "-qm", "Ends"]);
    app.write("x.crlf", "one\r\n2\r\nthree\r\n");
    app.write("x.lf", "one\r\n2\nthree\r\n");
    let shown = cockpit.changes().await;
    let crlf = cockpit.blocks(&shown, "x.crlf", &[0]).await;
    let mixed = cockpit.blocks(&shown, "x.lf", &[0]).await;
    cockpit.discard(&shown, vec![crlf]).await.unwrap();
    assert_eq!(app.read("x.crlf"), "1\r\n2\r\nthree\r\n");
    let refused = cockpit.discard(&shown, vec![mixed]).await.unwrap_err();
    assert!(refused.1.contains("line ends"), "{refused:?}");
    assert_eq!(app.read("x.lf"), "one\r\n2\nthree\r\n");
    cockpit.discard_whole(&shown, &["x.lf"]).await.unwrap();
    assert_eq!(app.read("x.lf"), "1\n2\n3\n");
}

#[tokio::test]
async fn only_in_the_open_folder() {
    let cockpit = Cockpit::start();
    let (big, web) = (cockpit.work("big"), cockpit.work("big/apps/web"));
    big.git(&["init", "-q"]);
    big.write("top.txt", "1\n");
    web.write("in.txt", "1\n");
    big.git(&["add", "."]);
    big.git(&["commit", "-qm", "First"]);
    big.write("top.txt", "2\n");
    web.write("new/in.txt", "2\n");
    fs::remove_file(web.dir.join("in.txt")).unwrap();
    let shown = cockpit.changes_of("web").await;
    let wanted = DiscardRequest {
        branch: shown.branch.clone(),
        head: shown.head.clone(),
        files: request(&shown, &["apps/web/new/in.txt"]).files,
    };
    let done: Discarding = cockpit.post("web/changes/discard", &wanted).await.unwrap();
    // The folder itself stays, even without a file in it.
    assert!(web.dir.exists() && !web.dir.join("new").exists());
    assert_eq!(names(&done.changes), ["apps/web/in.txt"]);
    assert_eq!(big.read("top.txt"), "2\n");
    let refused = async |folder: &str| {
        let path = format!("{folder}/changes/discard");
        let answer = cockpit.post::<Discarding>(&path, &wanted).await;
        answer.unwrap_err().0
    };
    assert_eq!(refused("unsafe").await, StatusCode::FORBIDDEN);
    assert_eq!(refused("closed").await, StatusCode::NOT_FOUND);
    let without = cockpit.http.post(cockpit.url("web/changes/discard"));
    let without = without.json(&wanted).send().await.unwrap();
    assert_eq!(without.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn many_files_at_once() {
    let (cockpit, app) = Cockpit::with_commit();
    for n in 0..300 {
        app.write(&format!("many/{n}"), "x\n");
    }
    app.git(&["add", "."]);
    app.git(&["commit", "-qm", "Many"]);
    let clean = app.all();
    for n in 0..300 {
        app.write(&format!("many/{n}"), format!("changed {n}\n"));
    }
    let changed = app.all();
    let shown = cockpit.changes().await;
    let done = cockpit.discard_whole(&shown, &names(&shown)).await.unwrap();
    assert_eq!(app.all(), clean);
    let id = done.id.unwrap();
    let back = cockpit.bring_back(&id, false).await.unwrap();
    assert!(back.newer.is_empty());
    assert_eq!(app.all(), changed);
}
