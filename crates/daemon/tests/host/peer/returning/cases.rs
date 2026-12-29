//! The cases of docs/FALLBACK.md, from the outage to the confirmed return. The real copy scripts
//! run through a stand-in for ssh that can cut the connection. Homes are compared by hash.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const JOURNAL: &str = ".cockpit/standby/return.json";
const COPIED: [&str; 6] = [
    "Developer",
    "Cockpit Worktrees",
    "Cockpit Returned",
    ".claude/projects",
    ".codex",
    ".cockpit/state",
];

type Tree = BTreeMap<String, String>;

fn walk(root: &Path, rel: &str, out: &mut Tree) {
    let path = root.join(rel);
    let Ok(meta) = path.symlink_metadata() else {
        return;
    };
    let mode = meta.mode() & 0o777;
    let what = if meta.is_symlink() {
        format!("link {}", fs::read_link(&path).unwrap().display())
    } else if meta.is_dir() {
        for entry in fs::read_dir(&path).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            walk(root, &format!("{rel}/{name}"), out);
        }
        "folder".into()
    } else {
        format!("{mode:o} {:x}", Sha256::digest(fs::read(&path).unwrap()))
    };
    out.insert(rel.to_owned(), what);
}

/// Every copied file of a home with its hash. Databases are compared by their rows instead.
fn tree(home: &Path) -> Tree {
    let mut out = Tree::new();
    for root in COPIED {
        walk(home, root, &mut out);
    }
    // Nor what the copy leaves out: the sign-in, and settings that may hold a key.
    out.retain(|path, _| {
        !path.contains(".sqlite") && !matches!(&**path, ".codex/auth.json" | ".codex/config.toml")
    });
    out
}

/// Fails with the paths that differ.
#[track_caller]
fn same(now: &Tree, want: &Tree) {
    let differ: Vec<_> = now
        .keys()
        .chain(want.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|path| now.get(*path) != want.get(*path))
        .map(|path| format!("{path}: {:?}, not {:?}", now.get(path), want.get(path)))
        .collect();
    assert!(differ.is_empty(), "{differ:#?}");
}

/// The part of a tree below a folder, with paths relative to it.
fn below(tree: &Tree, folder: &str) -> Tree {
    tree.iter()
        .filter_map(|(path, what)| {
            let rest = path.strip_prefix(folder)?.strip_prefix('/')?;
            Some((rest.to_owned(), what.clone()))
        })
        .collect()
}

/// Without what git may rewrite or what an import adds.
fn plain(mut tree: Tree) -> Tree {
    tree.retain(|path, _| !path.starts_with(".git/") && path != ".git");
    tree
}

struct Pair {
    mac: Cockpit,
    server: Cockpit,
}

impl Pair {
    /// Both hosts with one complete copy. `fill` adds to the Mac before it is made.
    fn new(fill: impl FnOnce(&Path)) -> Self {
        let (mac, server) = prepared(false);
        let home = mac.path("");
        // The copy gives it this mode in any case.
        let env = home.join("Developer/app/.env");
        fs::set_permissions(env, fs::Permissions::from_mode(0o600)).unwrap();
        fill(&home);
        let base = server.path("");
        let base = base.to_str().unwrap().trim_end_matches('/');
        let scripts = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../deploy/standby")
            .canonicalize()
            .unwrap();
        let scripts = scripts.display();
        let settings =
            json!({"hosts":["server"],"skip":[],"base":base,"history":format!("{base}/history")});
        put(
            &home,
            ".cockpit/standby/settings.json",
            &settings.to_string(),
        );
        put(&server.path(""), "settings.json", &settings.to_string());
        // `cut` holds what goes wrong: the upload ends early, the answer is lost, or the download ends.
        for (path, text) in [
            (
                home.join("bin/ssh"),
                r#"#!/bin/sh
for command; do :; done
read -r how bytes 2>/dev/null <"$HOME/cut"
case $how in
    # As ssh does, let go of the stream when it ends early.
    up | answer | down)
        exec 3<&0 4>&1 <&- >&-
        case $how in
            up) head -c "$bytes" <&3 3<&- 4>&- | /bin/sh -c "$command" >&4 3<&- 4>&- & ;;
            answer) /bin/sh -c "$command" <&3 3<&- 4>&- | head -n 1 >&4 3<&- 4>&- & ;;
            down) /bin/sh -c "$command" <&3 3<&- 4>&- | head -c "$bytes" >&4 3<&- 4>&- & ;;
        esac
        exec 3<&- 4>&-
        wait
        exit 255
        ;;
    gone) exit 255 ;;
    *) exec /bin/sh -c "$command" ;;
esac
"#
                .to_owned(),
            ),
            (
                server.path("receive.sh"),
                format!(
                    "#!/bin/sh\nexec {scripts}/receive.sh --settings '{base}/settings.json' \"$@\"\n"
                ),
            ),
            // In use, the container mounts home at the path it has on the Mac. Here it has another.
            (
                home.join(".cockpit/standby/copy.sh"),
                format!(
                    r#"#!/bin/sh
PATH="$HOME/bin:$PATH" {scripts}/copy.sh --settings "$HOME/.cockpit/standby/settings.json" "$@"
status=$?
case "$*" in *return*) exit $status ;; esac
/usr/bin/python3 -I - '{base}' <<'END'
import json, os, sys
path = sys.argv[1] + "/control/home.json"
note = json.load(open(path))
note["home"] = os.path.realpath(sys.argv[1] + "/home")
open(path + ".new", "w").write(json.dumps(note))
os.replace(path + ".new", path)
END
exit $status
"#
                ),
            ),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let pair = Self { mac, server };
        assert!(pair.copy(&[]));
        same(&tree(&pair.mac.path("")), &tree(&pair.server.path("home")));
        pair
    }

    fn copy(&self, args: &[&str]) -> bool {
        Command::new(self.mac.path(".cockpit/standby/copy.sh"))
            .args(args)
            .env_clear()
            .env("HOME", self.mac.path(""))
            .env("PATH", "/usr/bin:/bin")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    fn cut(&self, how: &str) {
        put(&self.mac.path(""), "cut", how);
    }

    fn homes(&self) -> (PathBuf, PathBuf) {
        (self.mac.path(""), self.server.path("home"))
    }

    fn crash_mac(&mut self) {
        let _ = self.mac.process.kill();
        let _ = self.mac.process.wait();
    }

    async fn press(&self) -> (u16, Value) {
        self.server.call(TOKEN, Method::POST, TAKE, json!({})).await
    }

    /// The Mac is off. The user confirms on the server.
    async fn take_over_offline(&mut self) {
        let (status, first) = self.press().await;
        assert_eq!(status, 200, "{first}");
        let (status, reply) = self
            .server
            .call(
                TOKEN,
                Method::POST,
                TAKE,
                json!({"confirm":first["confirm"]}),
            )
            .await;
        assert_eq!(
            (status, &reply["active"]),
            (200, &json!("server")),
            "{reply}"
        );
        self.server_restarts().await;
    }

    async fn server_restarts(&mut self) {
        stopped(&mut self.server).await;
        restart(&mut self.server, false, &self.mac);
    }

    /// Both hosts are on. The Mac stops and sends its last copy.
    async fn take_over_live(&mut self) {
        let (status, reply) = self.press().await;
        assert_eq!(
            (status, &reply["active"]),
            (200, &json!("server")),
            "{reply}"
        );
        stopped(&mut self.mac).await;
        self.server_restarts().await;
        restart(&mut self.mac, true, &self.server);
        self.settled().await;
    }

    async fn outage(&mut self) {
        self.crash_mac();
        self.take_over_offline().await;
    }

    async fn mac_returns(&mut self) {
        restart(&mut self.mac, true, &self.server);
        self.settled().await;
    }

    /// The Mac adopts what the server decided, which can take a restart, and stays on standby.
    async fn settled(&mut self) {
        let want = read(self.server.path(ROLE));
        let start = Instant::now();
        loop {
            assert!(
                start.elapsed() < PATIENCE,
                "the Mac did not adopt the server's role"
            );
            if self.mac.process.try_wait().unwrap().is_some() {
                restart(&mut self.mac, true, &self.server);
            } else if self.mac.path(MAC_ROLE).exists() && read(self.mac.path(MAC_ROLE)) == want {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
        if self.mac.process.try_wait().unwrap().is_some() {
            restart(&mut self.mac, true, &self.server);
        }
        assert_eq!(self.mac.get("/api/folders").await.status(), 409);
        assert_eq!(self.server.get("/api/folders").await.status(), 200);
    }

    async fn go_home(&mut self) {
        freeze(&self.mac, &mut self.server, false).await;
        self.review().await;
    }

    /// Until the results page. Whatever either home held before is still on the Mac.
    async fn review(&mut self) {
        let (left, right) = self.homes();
        let before = [tree(&left), tree(&right)];
        wait_for_review(&mut self.mac, &mut self.server).await;
        let mut all = Tree::new();
        walk(&left, "Developer", &mut all);
        walk(&left, "Cockpit Returned", &mut all);
        walk(&left, "Cockpit Worktrees", &mut all);
        for hidden in [".claude", ".codex", ".cockpit"] {
            walk(&left, hidden, &mut all);
        }
        let hash = |what: &String| what.rsplit(' ').next().unwrap().to_owned();
        let kept: BTreeSet<_> = all.values().map(hash).collect();
        for (path, what) in before.iter().flatten() {
            // Git's own notes of the last command hold no work.
            let ours = !path.contains("/.git/") || path.contains("/objects/");
            assert!(!ours || kept.contains(&hash(what)), "{path} was lost");
        }
        same(&tree(&right), &before[1]);
    }

    async fn confirm(&self) {
        action(&self.mac, "confirm").await;
        assert_eq!(read(self.mac.path(JOURNAL))["confirmed"], true);
        assert!(self.copy(&[]), "copies did not resume");
        same(
            &plain_parts(&tree(&self.mac.path(""))),
            &plain_parts(&tree(&self.server.path("home"))),
        );
    }

    fn returned(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.mac.path("Cockpit Returned"))
            .into_iter()
            .flatten()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn result(&self, part: &str) -> String {
        read(self.mac.path(JOURNAL))["results"][part]["action"]
            .as_str()
            .unwrap_or("none")
            .to_owned()
    }
}

/// What the copy carries: no backups beside chats or state.
fn plain_parts(tree: &Tree) -> Tree {
    tree.iter()
        .filter(|(path, _)| !path.contains(".backup") && !path.ends_with(".md"))
        .filter(|(path, _)| !path.contains("/.git/"))
        .map(|(path, what)| (path.clone(), what.clone()))
        .collect()
}

fn rows(home: &Path) -> String {
    let out = Command::new("/usr/bin/python3")
        .args(["-I", "-c", "import sqlite3; print(sqlite3.connect('.codex/thread_history_1.sqlite').execute('select id from turns order by id').fetchall())"])
        .env_clear()
        .current_dir(home)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[tokio::test]
async fn a_server_that_did_nothing_changes_nothing() {
    let mut p = Pair::new(|_| ());
    let (left, _) = p.homes();
    let before = tree(&left);
    let app = left.join("Developer/app").metadata().unwrap().ino();
    p.outage().await;
    p.mac_returns().await;
    p.go_home().await;
    same(&tree(&left), &before);
    assert_eq!(left.join("Developer/app").metadata().unwrap().ino(), app);
    assert_eq!(read(p.mac.path(JOURNAL))["finished"], json!([]));
    p.confirm().await;
    same(&tree(&left), &before);
}

#[tokio::test]
async fn b_work_of_the_server_alone_returns_whole() {
    let mut p = Pair::new(|_| ());
    let (left, right) = p.homes();
    p.outage().await;
    put(&right, "Developer/app/code", "server");
    git(&right, &["commit", "-qam", "server"]);
    put(&right, "Developer/app/new/deep/file", "new");
    put(&right, "Developer/fresh/code", "a new project");
    put(&right, CHAT, "{}\n{\"server\":1}\n");
    put(&right, ".claude/projects/app/second.jsonl", "{\"new\":1}\n");
    put(&right, THREAD, "{}\n{\"server\":1}\n");
    put(&right, DATA, r#"{"server":1}"#);
    sqlite(&right, "db.execute('insert into turns values (7)')");
    let done = tree(&right);
    p.mac_returns().await;
    p.go_home().await;
    same(&tree(&left), &done);
    assert_eq!(rows(&left), "[(7,)]");
    assert!(p.returned().is_empty());
    p.confirm().await;
}

#[tokio::test]
async fn c_work_of_the_mac_alone_stays() {
    let mut p = Pair::new(|_| ());
    let (left, _) = p.homes();
    // Made after the last copy, just before the Mac went down.
    put(&left, "Developer/app/code", "Mac");
    git(&left, &["commit", "-qam", "Mac"]);
    put(&left, "Developer/fresh/code", "a new project");
    put(&left, CHAT, "{}\n{\"mac\":1}\n");
    put(&left, THREAD, "{}\n{\"mac\":1}\n");
    put(&left, DATA, r#"{"mac":1}"#);
    sqlite(&left, "db.execute('insert into turns values (8)')");
    let before = tree(&left);
    p.outage().await;
    p.mac_returns().await;
    p.go_home().await;
    same(&tree(&left), &before);
    assert_eq!(rows(&left), "[(8,)]");
    p.confirm().await;
}

#[tokio::test]
async fn d_commits_on_both_hosts_are_kept_apart() {
    let mut p = Pair::new(|_| ());
    let (left, right) = p.homes();
    put(&left, "Developer/app/code", "Mac");
    git(&left, &["commit", "-qam", "Mac"]);
    p.outage().await;
    put(&right, "Developer/app/code", "server");
    git(&right, &["commit", "-qam", "server"]);
    let (mine, theirs) = (tree(&left), tree(&right));
    let heads = [&left, &right].map(|home| git(home, &["rev-parse", "HEAD"]));
    p.mac_returns().await;
    p.go_home().await;
    let after = tree(&left);
    assert_eq!(p.returned().len(), 1);
    let other = format!("Cockpit Returned/{}", p.returned()[0]);
    same(
        &plain(below(&after, "Developer/app")),
        &plain(below(&mine, "Developer/app")),
    );
    same(&below(&after, &other), &below(&theirs, "Developer/app"));
    assert_eq!(git(&left, &["rev-parse", "HEAD"]), heads[0]);
    let id = read(p.mac.path(JOURNAL))["copy"]
        .as_str()
        .unwrap()
        .to_owned();
    let name = format!("refs/cockpit/server/{id}/heads/main");
    assert_eq!(git(&left, &["rev-parse", &name]), heads[1]);
    p.confirm().await;
}

#[tokio::test]
async fn e_one_file_edited_on_both_hosts_exists_twice() {
    let mut p = Pair::new(|_| ());
    let (left, right) = p.homes();
    put(&left, "Developer/app/code", "Mac edit");
    p.outage().await;
    put(&right, "Developer/app/code", "server edit");
    let (mine, theirs) = (tree(&left), tree(&right));
    p.mac_returns().await;
    p.go_home().await;
    let after = tree(&left);
    let other = format!("Cockpit Returned/{}", p.returned()[0]);
    assert_eq!(p.returned().len(), 1);
    same(
        &plain(below(&after, "Developer/app")),
        &plain(below(&mine, "Developer/app")),
    );
    same(&below(&after, &other), &below(&theirs, "Developer/app"));
    same(
        &below(&after, "Developer/my_app"),
        &below(&mine, "Developer/my_app"),
    );
    p.confirm().await;
}

#[tokio::test]
async fn f_a_chat_continued_on_both_hosts_keeps_both_ends() {
    let mut p = Pair::new(|_| ());
    let (left, right) = p.homes();
    let line = |text: &str| {
        format!("{{}}\n{{\"type\":\"user\",\"message\":{{\"content\":\"{text}\"}}}}\n")
    };
    put(&left, CHAT, &line("Mac prompt"));
    put(&left, THREAD, "{}\n{\"mac\":1}\n");
    p.outage().await;
    put(&right, CHAT, &line("server prompt"));
    put(&right, THREAD, "{}\n{\"server\":1}\n");
    p.mac_returns().await;
    p.go_home().await;
    assert_eq!(
        fs::read_to_string(left.join(CHAT)).unwrap(),
        line("server prompt")
    );
    let mut names: Vec<_> = below(&tree(&left), ".claude/projects/app")
        .into_keys()
        .collect();
    names.sort_by_key(|name| name.len());
    assert_eq!(names.len(), 3, "{names:?}");
    let backup = names.iter().find(|n| n.ends_with(".backup")).unwrap();
    assert_eq!(
        fs::read_to_string(left.join(".claude/projects/app").join(backup)).unwrap(),
        line("Mac prompt")
    );
    assert_eq!(
        fs::read_to_string(left.join(THREAD)).unwrap(),
        "{}\n{\"mac\":1}\n"
    );
    p.confirm().await;
}

#[tokio::test]
async fn g_a_deletion_on_one_side_never_deletes_new_work() {
    let mut p = Pair::new(|home| {
        for name in [
            "mac_gone",
            "server_gone",
            "mac_gone_edited",
            "server_gone_edited",
        ] {
            put(home, &format!("Developer/{name}/code"), "original");
        }
    });
    let (left, right) = p.homes();
    fs::remove_dir_all(left.join("Developer/mac_gone")).unwrap();
    fs::remove_dir_all(left.join("Developer/mac_gone_edited")).unwrap();
    put(&left, "Developer/server_gone_edited/code", "Mac edit");
    p.outage().await;
    fs::remove_dir_all(right.join("Developer/server_gone")).unwrap();
    fs::remove_dir_all(right.join("Developer/server_gone_edited")).unwrap();
    put(&right, "Developer/mac_gone_edited/code", "server edit");
    p.mac_returns().await;
    p.go_home().await;
    let text = |path: &str| fs::read_to_string(left.join(path)).ok();
    assert!(!left.join("Developer/mac_gone").exists());
    assert!(!left.join("Developer/server_gone").exists());
    assert!(!left.join("Developer/mac_gone_edited").exists());
    assert_eq!(
        text("Developer/server_gone_edited/code").as_deref(),
        Some("Mac edit")
    );
    assert_eq!(p.returned().len(), 1);
    let other = format!("Cockpit Returned/{}/code", p.returned()[0]);
    assert_eq!(text(&other).as_deref(), Some("server edit"));
    p.confirm().await;
}

/// Two stashes, a commit on no branch, and a worktree with a commit and an edit of its own.
fn unusual(home: &Path) -> Vec<String> {
    for text in ["first stash", "second stash"] {
        put(home, "Developer/app/code", text);
        git(home, &["stash", "push", "-q"]);
    }
    git(home, &["switch", "--detach", "-q"]);
    put(home, "Developer/app/code", "detached");
    git(home, &["commit", "-qam", "detached"]);
    git(home, &["worktree", "add", "-q", "--detach", "linked"]);
    put(home, "Developer/app/linked/code", "linked");
    git(home, &["-C", "linked", "commit", "-qam", "linked"]);
    put(home, "Developer/app/linked/code", "linked edit");
    tips(home, "")
}

fn tips(home: &Path, repo: &str) -> Vec<String> {
    let at = |folder: &str, args: &[&str]| {
        let folder = home.join("Developer/app").join(repo).join(folder);
        git(home, &[&["-C", folder.to_str().unwrap()], args].concat())
    };
    vec![
        at("", &["rev-parse", "HEAD"]),
        at("", &["stash", "list", "--format=%H"]),
        at("", &["branch", "--show-current"]),
        at("linked", &["rev-parse", "HEAD"]),
        at("linked", &["diff"]),
    ]
}

#[tokio::test]
async fn h_stashes_detached_heads_and_worktrees_return() {
    for both in [false, true] {
        let mut p = Pair::new(|_| ());
        let (left, right) = p.homes();
        if both {
            put(&left, "Developer/app/code", "Mac edit");
        }
        p.outage().await;
        let want = unusual(&right);
        p.mac_returns().await;
        p.go_home().await;
        if both {
            assert_eq!(p.returned().len(), 1);
            let other = left.join("Cockpit Returned").join(&p.returned()[0]);
            assert_eq!(tips(&left, other.to_str().unwrap()), want);
            assert_eq!(
                fs::read(left.join("Developer/app/code")).unwrap(),
                b"Mac edit"
            );
            assert_eq!(git(&left, &["stash", "list"]), "");
        } else {
            assert!(p.returned().is_empty());
            // In use, both homes have one path. Point the worktree back to this one.
            for file in ["linked/.git", ".git/worktrees/linked/gitdir"] {
                let path = left.join("Developer/app").join(file);
                let text = fs::read_to_string(&path).unwrap();
                let (from, to) = (right.to_str().unwrap(), left.to_str().unwrap());
                fs::write(
                    &path,
                    text.replace(from.trim_end_matches('/'), to.trim_end_matches('/')),
                )
                .unwrap();
            }
            assert_eq!(tips(&left, ""), want);
        }
    }
}

async fn paused(mac: &Cockpit, want: &str) {
    timeout(PATIENCE, async {
        loop {
            let info = mac.json::<Value>("/api/host").await;
            if let Some(error) = info["return_home"]["error"].as_str() {
                assert!(error.contains(want), "{error}");
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn i_a_return_broken_off_continues_where_it_stopped() {
    let mut p = Pair::new(|_| ());
    let (left, right) = p.homes();
    p.outage().await;
    for app in ["app", "my_app"] {
        put(&right, &format!("Developer/{app}/code"), "server");
    }
    put(&right, CHAT, "{}\n{\"server\":1}\n");
    let done = tree(&right);
    p.mac_returns().await;
    // First the download ends early, then a terminal keeps the second project busy.
    p.cut("down 4000");
    let before = tree(&left);
    freeze(&p.mac, &mut p.server, false).await;
    paused(&p.mac, "could not be transferred").await;
    same(&tree(&left), &before);
    p.cut("");
    let mut busy = Command::new("/bin/sleep")
        .arg("60")
        .current_dir(left.join("Developer/my_app"))
        .spawn()
        .unwrap();
    action(&p.mac, "return").await;
    paused(&p.mac, "Close terminals").await;
    p.crash_mac();
    busy.kill().unwrap();
    busy.wait().unwrap();
    let app = left.join("Developer/app").metadata().unwrap().ino();
    assert_eq!(
        fs::read(left.join("Developer/my_app/code")).unwrap(),
        b"original"
    );
    // As if the power had gone after the exchange, before the journal knew of it.
    let mut journal = read(left.join(JOURNAL));
    assert_eq!(journal["finished"].as_array().unwrap().len(), 1);
    let part = journal["finished"].as_array_mut().unwrap().pop().unwrap();
    let changes = std::mem::replace(&mut journal["backups"], json!([]));
    journal["pending"] = json!([part, changes]);
    fs::write(left.join(JOURNAL), journal.to_string()).unwrap();
    restart(&mut p.mac, true, &p.server);
    action(&p.mac, "return").await;
    p.review().await;
    assert_eq!(left.join("Developer/app").metadata().unwrap().ino(), app);
    same(&tree(&left), &done);
    assert!(p.returned().is_empty());
    p.confirm().await;
}

#[tokio::test]
async fn i_a_server_stopped_while_pausing_can_be_asked_again() {
    let mut p = Pair::new(|_| ());
    let (left, right) = p.homes();
    p.outage().await;
    put(&right, "Developer/app/code", "server");
    p.mac_returns().await;
    p.cut("gone");
    freeze(&p.mac, &mut p.server, false).await;
    paused(&p.mac, "could not be transferred").await;
    // The power went after the server had written its role, before the note that all work ended.
    fs::remove_file(p.server.path("control/drained.json")).unwrap();
    p.cut("");
    action(&p.mac, "return").await;
    p.review().await;
    assert_eq!(
        fs::read(left.join("Developer/app/code")).unwrap(),
        b"server"
    );
    p.confirm().await;
}

#[tokio::test]
async fn i_continue_here_after_a_part_returned_does_not_double_it() {
    let mut p = Pair::new(|home| put(home, "Developer/still/code", "original"));
    let (left, right) = p.homes();
    p.outage().await;
    for app in ["app", "my_app", "still"] {
        put(&right, &format!("Developer/{app}/code"), "server");
    }
    p.mac_returns().await;
    let mut busy = Command::new("/bin/sleep")
        .arg("60")
        .current_dir(left.join("Developer/still"))
        .spawn()
        .unwrap();
    freeze(&p.mac, &mut p.server, false).await;
    paused(&p.mac, "Close terminals").await;
    busy.kill().unwrap();
    busy.wait().unwrap();
    action(&p.server, "continue").await;
    p.server_restarts().await;
    p.settled().await;
    // One returned project stays as it is, the other goes on.
    put(&right, "Developer/app/code", "server again");
    let done = tree(&right);
    p.go_home().await;
    assert!(p.returned().is_empty(), "{:?}", p.returned());
    same(&tree(&left), &done);
    p.confirm().await;
}

#[tokio::test]
async fn j_a_second_outage_before_the_confirmation() {
    for live in [false, true] {
        let mut p = Pair::new(|home| put(home, "Developer/both/code", "original"));
        let (left, right) = p.homes();
        put(&left, "Developer/both/code", "Mac");
        p.outage().await;
        put(&right, "Developer/app/code", "server");
        put(&right, "Developer/both/code", "server");
        put(&right, "Developer/my_app/code", "server");
        p.mac_returns().await;
        p.go_home().await;
        let first = p.returned();
        assert_eq!(first.len(), 1);
        // Not confirmed. The Mac works on, and goes down again.
        put(&left, "Developer/app/code", "Mac after the return");
        let before = tree(&left);
        if live {
            p.take_over_live().await;
            assert_eq!(
                fs::read(right.join("Developer/app/code")).unwrap(),
                b"Mac after the return"
            );
        } else {
            p.outage().await;
        }
        put(&right, "Developer/my_app/code", "server again");
        if !live {
            p.mac_returns().await;
        }
        p.go_home().await;
        let mut want = before;
        want.insert(
            "Developer/my_app/code".into(),
            tree(&right)["Developer/my_app/code"].clone(),
        );
        assert_eq!(p.returned(), first, "live: {live}");
        same(&tree(&left), &want);
        p.confirm().await;
    }
}

#[tokio::test]
async fn k_git_status_and_fetch_are_no_change() {
    let mut p = Pair::new(|home| {
        git(
            home,
            &["init", "-q", "--bare", "-b", "main", "../../remote.git"],
        );
        let remote = home.join("remote.git");
        git(home, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git(home, &["push", "-q", "origin", "main"]);
    });
    let (left, right) = p.homes();
    git(
        &left,
        &["clone", "-q", "../../remote.git", "../../elsewhere"],
    );
    put(&left, "elsewhere/code", "of somebody else");
    git(
        &left,
        &["-C", "../../elsewhere", "commit", "-qam", "elsewhere"],
    );
    git(&left, &["-C", "../../elsewhere", "push", "-q"]);
    let look = |home: &Path| {
        let now = fs::File::options()
            .append(true)
            .open(home.join("Developer/app/code"));
        now.unwrap().set_modified(SystemTime::now()).unwrap();
        git(home, &["status"]);
        git(home, &["fetch", "-q"]);
        git(home, &["gc", "-q"]);
    };
    look(&left);
    p.outage().await;
    look(&right);
    let before = tree(&left);
    p.mac_returns().await;
    p.go_home().await;
    assert_eq!(p.result("Developer/app"), "Unchanged.");
    same(&tree(&left), &before);
    assert_eq!(read(p.mac.path(JOURNAL))["finished"], json!([]));
}

#[tokio::test]
async fn l_names_that_differ_in_case_stay_apart() {
    let mut p = Pair::new(|_| ());
    let (left, right) = p.homes();
    p.outage().await;
    put(&right, "Developer/app/Docs/one", "upper");
    put(&right, "Developer/app/docs/two", "lower");
    put(&right, "Developer/my_app/code", "server");
    let apart = fs::read_dir(right.join("Developer/app/docs"))
        .unwrap()
        .count()
        == 1;
    p.mac_returns().await;
    if !apart {
        // A Mac disk holds one folder of the two. Give the kept copy both, as Linux makes it.
        p.cut("answer");
        freeze(&p.mac, &mut p.server, false).await;
        paused(&p.mac, "could not be transferred").await;
        p.cut("");
        let pins = read(p.server.path("history/returns.json"));
        let id = pins.as_object().unwrap().values().next().unwrap()["final"].clone();
        let file = p.server.path(&format!(
            "history/copies/{}/manifest.json",
            id.as_str().unwrap()
        ));
        let mut manifest = read(file.clone());
        let files = manifest["files"].as_object_mut().unwrap();
        files.insert(
            "Developer/app/docs".into(),
            files["Developer/app/Docs"].clone(),
        );
        let two = files.remove("Developer/app/Docs/two").unwrap();
        files.insert("Developer/app/docs/two".into(), two);
        fs::write(file, manifest.to_string()).unwrap();
        action(&p.mac, "return").await;
    } else {
        freeze(&p.mac, &mut p.server, false).await;
    }
    let mine = below(&tree(&left), "Developer/app");
    wait_for_review(&mut p.mac, &mut p.server).await;
    same(&below(&tree(&left), "Developer/app"), &mine);
    assert_eq!(
        fs::read(left.join("Developer/my_app/code")).unwrap(),
        b"server"
    );
    assert!(p.result("Developer/app").contains("only by case"));
    action(&p.mac, "confirm").await;
    let kept = read(p.server.path("history/case-conflicts.json"));
    let (id, parts) = kept.as_object().unwrap().iter().next().unwrap();
    assert_eq!(parts, &json!(["Developer/app"]));
    let files = p
        .server
        .path(&format!("history/copies/{id}/files/Developer/app"));
    assert_eq!(fs::read(files.join("Docs/one")).unwrap(), b"upper");
    assert_eq!(fs::read(files.join("docs/two")).unwrap(), b"lower");
}

#[tokio::test]
async fn m_a_mac_that_restarts_stays_out_of_the_way() {
    let mut p = Pair::new(|_| ());
    let (left, right) = p.homes();
    p.outage().await;
    put(&right, "Developer/app/code", "server");
    let (mine, theirs) = (tree(&left), tree(&right));
    leave_jobs(p.mac.home.path(), &[due(once("overdue", now_ms() - 1000))]);
    p.mac_returns().await;
    for _ in 0..2 {
        p.crash_mac();
        restart(&mut p.mac, true, &p.server);
        p.settled().await;
        assert!(!p.copy(&[]), "the Mac sent a copy to the active server");
    }
    assert_eq!(p.mac.times_sent("overdue"), 0);
    assert_eq!((tree(&left), tree(&right)), (mine, theirs));
    p.go_home().await;
    assert_eq!(
        fs::read(left.join("Developer/app/code")).unwrap(),
        b"server"
    );
    p.confirm().await;
}

#[tokio::test]
async fn n_a_last_copy_that_breaks_off_leaves_the_mac_at_work() {
    for how in ["gone", "up 300", "answer"] {
        let mut p = Pair::new(|_| ());
        let (left, right) = p.homes();
        put(&left, "Developer/app/code", "Mac just now");
        let before = tree(&left);
        p.cut(how);
        let (status, reply) = p.press().await;
        assert_eq!(status, 502, "{how}: {reply}");
        stopped(&mut p.mac).await;
        restart(&mut p.mac, true, &p.server);
        // The server never took over, so the Mac goes on.
        assert_eq!(p.mac.get("/api/folders").await.status(), 200, "{how}");
        assert_eq!(p.server.get("/api/folders").await.status(), 409, "{how}");
        same(&tree(&left), &before);
        p.cut("");
        p.take_over_live().await;
        same(&tree(&right), &before);
        put(&right, "Developer/my_app/code", "server");
        let done = tree(&right);
        p.go_home().await;
        same(&tree(&left), &done);
        p.confirm().await;
    }
}

#[tokio::test]
async fn a_file_made_executable_on_the_server_returns() {
    let mut p = Pair::new(|_| ());
    let (left, right) = p.homes();
    p.outage().await;
    let code = right.join("Developer/app/code");
    fs::set_permissions(&code, fs::Permissions::from_mode(0o755)).unwrap();
    let done = tree(&right);
    p.mac_returns().await;
    p.go_home().await;
    same(&tree(&left), &done);
}

/// A repository and its worktree are two folders. A stop between them must not look like a conflict.
#[tokio::test]
async fn a_return_stopped_between_a_repository_and_its_worktree() {
    for tree_at in ["Developer/zz-linked", "Cockpit Worktrees/linked"] {
        let mut p = Pair::new(|home| {
            fs::create_dir_all(home.join("Cockpit Worktrees")).unwrap();
            let path = home.join(tree_at);
            let path = path.to_str().unwrap();
            git(home, &["worktree", "add", "-q", "--detach", path]);
        });
        let (left, right) = p.homes();
        p.outage().await;
        put(&right, "Developer/app/code", "server");
        put(&right, &format!("{tree_at}/code"), "server in the worktree");
        let done = tree(&right);
        p.mac_returns().await;
        // The first of the two is installed, then a terminal in the second stops the return.
        let second = if tree_at.starts_with("Dev") {
            tree_at
        } else {
            "Developer/app"
        };
        let mut busy = Command::new("/bin/sleep")
            .arg("60")
            .current_dir(left.join(second))
            .spawn()
            .unwrap();
        freeze(&p.mac, &mut p.server, false).await;
        paused(&p.mac, "Close terminals").await;
        busy.kill().unwrap();
        busy.wait().unwrap();
        action(&p.mac, "return").await;
        p.review().await;
        assert!(p.returned().is_empty(), "{tree_at}: {:?}", p.returned());
        same(&tree(&left), &done);
    }
}

#[tokio::test]
async fn unusual_files_neither_block_a_return_nor_get_lost() {
    let mut p = Pair::new(|home| {
        put(home, "Developer/notes.md", "loose");
        put(home, "Developer/ui/lib/index", "a folder");
        put(home, "Developer/linked_build/code", "original");
        put(home, "Developer/wallet/code", "original");
        put(home, ".claude/projects/app/memory/note.md", "old note");
        let hidden = home.join("Developer/app/target/wt");
        git(
            home,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                hidden.to_str().unwrap(),
            ],
        );
    });
    let (left, right) = p.homes();
    // Things no copy holds, so they are no change either.
    put(&left, "Developer/ui/lib/node_modules/local", "local");
    put(&left, "elsewhere/x", "x");
    std::os::unix::fs::symlink(
        left.join("elsewhere"),
        left.join("Developer/linked_build/node_modules"),
    )
    .unwrap();
    let key: Vec<_> = (0..64).map(|n| (n % 200).to_string()).collect();
    put(
        &left,
        "Developer/wallet/deployer.json",
        &format!("[{}]", key.join(",")),
    );
    assert!(p.copy(&[]));
    p.outage().await;
    put(&right, "Developer/notes.md", "loose on the server");
    fs::remove_dir_all(right.join("Developer/ui/lib")).unwrap();
    std::os::unix::fs::symlink("../app", right.join("Developer/ui/lib")).unwrap();
    put(&right, "Developer/linked_build/code", "server");
    put(&right, "Developer/wallet/code", "server");
    put(
        &right,
        "Developer/app/target/wt/code",
        "server in a build folder",
    );
    put(&right, ".claude/projects/app/memory/note.md", "new note");
    put(&right, ".claude/plans/plan.md", "a plan");
    p.mac_returns().await;
    p.go_home().await;
    let text = |path: &str| fs::read_to_string(left.join(path)).unwrap();
    assert!(p.returned().is_empty(), "{:?}", p.returned());
    assert_eq!(text("Developer/notes.md"), "loose");
    assert!(p.result("Developer").contains("manual review"));
    assert_eq!(
        fs::read_link(left.join("Developer/ui/lib")).unwrap(),
        Path::new("../app")
    );
    assert_eq!(text("Developer/linked_build/code"), "server");
    assert_eq!(text("Developer/linked_build/node_modules/x"), "x");
    assert_eq!(
        text("Developer/app/target/wt/code"),
        "server in a build folder"
    );
    assert_eq!(text("Developer/wallet/code"), "server");
    assert!(left.join("Developer/wallet/deployer.json").exists());
    assert_eq!(text(".claude/projects/app/memory/note.md"), "new note");
    assert_eq!(text(".claude/plans/plan.md"), "a plan");
}

#[tokio::test]
async fn a_repository_in_a_folder_left_out_of_copies_survives_an_install() {
    let mut p = Pair::new(|_| ());
    let (left, right) = p.homes();
    let settings = left.join(".cockpit/standby/settings.json");
    let mut value = read(settings.clone());
    value["skip"] = json!(["Developer/app/large"]);
    fs::write(settings, value.to_string()).unwrap();
    put(
        &left,
        "Developer/app/large/.git/HEAD",
        "ref: refs/heads/main\n",
    );
    put(&left, "Developer/app/large/file", "large");
    assert!(p.copy(&[]));
    p.outage().await;
    put(&right, "Developer/app/code", "server");
    let before = below(&tree(&left), "Developer/app/large");
    p.mac_returns().await;
    p.go_home().await;
    same(&below(&tree(&left), "Developer/app/large"), &before);
    assert_eq!(
        fs::read(left.join("Developer/app/code")).unwrap(),
        b"server"
    );
}

#[tokio::test]
async fn a_conflict_with_a_lost_worktree_and_a_stale_lock_is_resolved() {
    let mut p = Pair::new(|home| {
        let gone = home.join("gone");
        git(
            home,
            &["worktree", "add", "-q", "--detach", gone.to_str().unwrap()],
        );
        fs::remove_dir_all(gone).unwrap();
    });
    let (left, right) = p.homes();
    put(&left, "Developer/app/code", "Mac");
    p.outage().await;
    put(&right, "Developer/app/code", "server");
    p.mac_returns().await;
    p.cut("answer");
    freeze(&p.mac, &mut p.server, false).await;
    paused(&p.mac, "could not be transferred").await;
    p.cut("");
    // Left by a power cut in the middle of the import.
    let pins = read(p.server.path("history/returns.json"));
    let id = pins.as_object().unwrap().values().next().unwrap()["final"].clone();
    let refs = format!(
        "Developer/app/.git/refs/cockpit/server/{}",
        id.as_str().unwrap()
    );
    put(&left, &format!("{refs}/heads/main.lock"), "");
    action(&p.mac, "return").await;
    p.review().await;
    assert_eq!(p.returned().len(), 1);
    let notices = read(p.mac.path(JOURNAL))["notices"].to_string();
    assert!(notices.contains("worktrees: gone"), "{notices}");
    let other = left.join("Cockpit Returned").join(&p.returned()[0]);
    assert_eq!(fs::read(other.join("code")).unwrap(), b"server");
    let other = other.to_str().unwrap();
    assert_eq!(
        git(&left, &["-C", other, "worktree", "list"])
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
async fn messages_and_jobs_the_server_dealt_with_are_not_offered_again() {
    let runs = ".cockpit/state/active-runs.json";
    let jobs = ".cockpit/state/jobs.json";
    let mut p = Pair::new(|home| {
        put(home, runs, r#"["from the Mac"]"#);
        put(home, jobs, r#"["both", "old"]"#);
    });
    let (left, right) = p.homes();
    p.outage().await;
    put(&right, runs, r#"["from the server"]"#);
    p.mac_returns().await;
    p.go_home().await;
    assert_eq!(read(left.join(runs)), json!(["from the server"]));
    assert_eq!(read(left.join(jobs)), json!(["both", "old"]));
}

#[tokio::test]
async fn jobs_due_before_the_return_wait_for_the_user() {
    let mut p = Pair::new(|_| ());
    p.outage().await;
    p.mac_returns().await;
    // The Mac's own list is kept when both changed it, with times the server has dealt with.
    leave_jobs(
        p.mac.home.path(),
        &[due(once("sent by the server", now_ms() - 1000))],
    );
    p.go_home().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(p.mac.times_sent("sent by the server"), 0);
    assert!(p.mac.json::<Vec<Job>>("/api/jobs").await[0].overdue);
}

#[tokio::test]
async fn n_an_answer_that_is_lost_allows_the_same_take_over_again() {
    for live in [true, false] {
        let mut p = Pair::new(|_| ());
        let (left, right) = p.homes();
        put(&left, "Developer/app/code", "Mac just now");
        // The whole last copy arrives, but the server dies before it hears so.
        let script = p.mac.path(".cockpit/standby/copy.sh");
        let real = fs::read_to_string(&script).unwrap();
        let end = real.trim_end().replace(
            "exit $status",
            &format!("kill -9 {}\nexit $status", p.server.process.id()),
        );
        fs::write(&script, end).unwrap();
        let asked = p
            .server
            .http
            .post(p.server.url(TAKE))
            .bearer_auth(TOKEN)
            .json(&json!({}))
            .send()
            .await;
        assert!(asked.is_err());
        fs::write(&script, real).unwrap();
        stopped(&mut p.mac).await;
        restart(&mut p.server, false, &p.mac);
        assert_eq!(read(p.mac.path(MAC_ROLE))["active"], "server");
        if live {
            restart(&mut p.mac, true, &p.server);
            let (status, reply) = p.press().await;
            assert_eq!(
                (status, &reply["active"]),
                (200, &json!("server")),
                "{reply}"
            );
            p.server_restarts().await;
            p.settled().await;
        } else {
            p.take_over_offline().await;
            // It comes back with the same switch, so there is no split.
            p.mac_returns().await;
        }
        assert_eq!(
            fs::read(right.join("Developer/app/code")).unwrap(),
            b"Mac just now"
        );
        put(&right, "Developer/my_app/code", "server");
        let done = tree(&right);
        p.go_home().await;
        same(&tree(&left), &done);
        p.confirm().await;
    }
}

#[tokio::test]
async fn a_server_that_forgot_the_end_of_the_return_learns_it_again() {
    let mut p = Pair::new(|_| ());
    p.outage().await;
    p.mac_returns().await;
    freeze(&p.mac, &mut p.server, false).await;
    let paused = fs::read(p.server.path(ROLE)).unwrap();
    wait_for_review(&mut p.mac, &mut p.server).await;
    let want = read(p.server.path(ROLE));
    // A power cut can undo the last rename.
    let _ = p.server.process.kill();
    let _ = p.server.process.wait();
    fs::write(p.server.path(ROLE), paused).unwrap();
    restart(&mut p.server, false, &p.mac);
    stopped(&mut p.server).await;
    assert_eq!(read(p.server.path(ROLE)), want);
    restart(&mut p.server, false, &p.mac);
    p.confirm().await;
}

#[tokio::test]
async fn a_proxy_without_a_daemon_behind_it_counts_as_no_answer() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let answer = Arc::new(Mutex::new("502 Bad Gateway\r\ncontent-length: 0\r\n\r\n"));
    let said = answer.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0; 4096];
            let _ = stream.read(&mut buf).await;
            let text = format!("HTTP/1.1 {}", said.lock().unwrap());
            let _ = stream.write_all(text.as_bytes()).await;
        }
    });
    let server = standby(prepare(), &url);
    copy_note(&server, "one", "complete");
    let status = r#"{"copy":"one","parts":{"Developer/a":{"ok":false,"copy":null,"good_at":null},"Developer/b":{"ok":false,"copy":"x","good_at":"yesterday"}}}"#;
    fs::write(server.path("control/status.json"), status).unwrap();
    let (code, reply) = server.call(TOKEN, Method::POST, TAKE, json!({})).await;
    assert_eq!(code, 200, "{reply}");
    assert!(reply["confirm"].is_string());
    let warning = reply["warning"].as_str().unwrap();
    assert!(
        warning.contains("Developer/b (from yesterday)"),
        "{warning}"
    );
    assert!(
        warning.contains("Never copied whole: Developer/a"),
        "{warning}"
    );
    *answer.lock().unwrap() = "503 Unavailable\r\ncontent-type: application/json\r\ncontent-length: 13\r\n\r\n{\"error\":\"x\"}";
    assert_eq!(
        server.call(TOKEN, Method::POST, TAKE, json!({})).await.0,
        502
    );
}

#[tokio::test]
async fn a_return_right_after_a_take_over_is_refused_and_not_dropped() {
    let home = prepare();
    let role = home.path().canonicalize().unwrap().join(MAC_ROLE);
    fs::create_dir_all(role.parent().unwrap()).unwrap();
    let base = Some("first".to_owned());
    switch(&role, None, HostKind::Server, Phase::Active, base).unwrap();
    // A server that names the last copy only after the Mac has looked once.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let said = Arc::new(Mutex::new((read(role.clone()), 0)));
    let shared = said.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = stream.read(&mut [0; 4096]).await;
            let body = {
                let mut said = shared.lock().unwrap();
                said.1 += 1;
                said.0.to_string()
            };
            let text = format!(
                "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(text.as_bytes()).await;
        }
    });
    let mut mac = start_pair(home, true, "127.0.0.1:0", &url);
    eventually(|| said.lock().unwrap().1 > 0).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    said.lock().unwrap().0["base"] = json!("last");
    let (status, reply) = mac
        .call(TOKEN, Method::POST, BACK, json!({"action":"return"}))
        .await;
    assert_eq!(status, 409, "{reply}");
    let error = reply["error"].as_str().unwrap();
    assert!(error.contains("Try again in a few seconds"), "{error}");
    // It notes the last copy and stands by again.
    stopped(&mut mac).await;
    assert_eq!(read(role)["base"], "last");
}
