//! Updates that leave the daemon alone. The installer is a stand-in here; what the real
//! one does with `--ui-only` is in `installer.rs`.

use super::*;
use protocol::UpdateKind;

/// Notes its arguments, fails to build while there is a file `broken`, and like the real
/// one names the new commit once it is installed.
const INSTALLER: &str = r#"#!/bin/bash
echo "$*" >> "$HOME/calls"
case "$*" in
    *--build-only*) [ ! -e "$HOME/broken" ] ;;
    "--ui-only --built"*) printf '%s\n' "$PWD" "$(git rev-parse HEAD)" "$4" > "$HOME/state/source" ;;
esac
"#;

struct Checkout<'a> {
    cockpit: &'a Cockpit,
    repo: PathBuf,
}

impl Checkout<'_> {
    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=a", "-c", "user.email=a@example.com"])
            .args(args)
            .current_dir(&self.repo)
            .env("HOME", self.cockpit.home.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// Changes a file on main and returns the new commit.
    fn commit(&self, file: &str, text: &str) -> String {
        let path = self.repo.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        self.git(&["add", "."]);
        self.git(&["commit", "-qm", file]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn installed(&self) -> String {
        let source = fs::read_to_string(self.cockpit.path("state/source")).unwrap();
        source.lines().nth(1).unwrap().to_owned()
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.cockpit.path("calls")).unwrap_or_default()
    }

    async fn status(&self) -> UpdateStatus {
        self.cockpit.json("/api/update").await
    }

    /// Presses the button and waits for the end.
    async fn update(&self) -> UpdateStatus {
        let request = self.cockpit.http.put(self.cockpit.url("/api/update"));
        let request = request.bearer_auth(TOKEN).json(&json!({"on": true}));
        assert_eq!(request.send().await.unwrap().status(), StatusCode::OK);
        let start = Instant::now();
        loop {
            let now = self.status().await;
            if now.step == UpdateStep::Idle {
                return now;
            }
            assert_ne!(now.step, UpdateStep::Waiting, "{now:?}");
            assert!(start.elapsed() < PATIENCE, "still {now:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[tokio::test]
async fn an_update_of_the_screen_or_the_docs_interrupts_nothing() {
    let cockpit = Cockpit::start();
    let repo = cockpit.path("repo");
    fs::create_dir_all(&repo).unwrap();
    let checkout = Checkout {
        cockpit: &cockpit,
        repo,
    };
    checkout.git(&["init", "-qb", "main"]);
    let old = checkout.commit("deploy/install.sh", INSTALLER);
    let prefix = cockpit.path("prefix");
    let source = |commit: &str| {
        let repo = checkout.repo.display();
        format!("{repo}\n{commit}\n{}\n", prefix.display())
    };
    fs::write(cockpit.path("state/source"), source(&old)).unwrap();

    let mut ws = cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hold").await;
    cockpit.wait_for_file("started").await;

    let screen = checkout.commit("crates/ui/src/a.rs", "// new");
    let status = checkout.status().await;
    assert_eq!((status.count, status.kind), (1, UpdateKind::Screen));
    assert!(status.running.is_empty(), "nothing has to finish first");

    // A page that cannot be built changes nothing.
    fs::write(cockpit.path("broken"), "").unwrap();
    let build = format!("--ui-only --build-only --prefix {}\n", prefix.display());
    let install = format!("--ui-only --built --prefix {}\n", prefix.display());
    let failed = checkout.update().await;
    let problem = failed.problem.unwrap();
    assert!(
        problem.contains("could not be built. Nothing was installed"),
        "{problem}"
    );
    assert_eq!(
        (checkout.calls(), checkout.installed()),
        (build.clone(), old)
    );

    fs::remove_file(cockpit.path("broken")).unwrap();
    let done = checkout.update().await;
    assert_eq!((done.problem, done.count), (None, 0));
    assert_eq!(checkout.installed(), screen);
    let calls = format!("{build}{build}{install}");
    assert_eq!(checkout.calls(), calls);

    // Nothing is built from the documentation, so the new commit is only noted.
    let docs = checkout.commit("docs/a.md", "new");
    assert_eq!(checkout.status().await.kind, UpdateKind::Docs);
    let done = checkout.update().await;
    assert_eq!((done.problem, done.count), (None, 0));
    let noted = fs::read_to_string(cockpit.path("state/source")).unwrap();
    assert_eq!(noted, source(&docs));
    assert_eq!(checkout.calls(), calls);

    // The chat went on through all of it, and one file of the daemon would wait for it.
    checkout.commit("crates/ui/src/a.rs", "// newer");
    checkout.commit("crates/protocol/src/lib.rs", "// new");
    let full = checkout.status().await;
    assert_eq!((full.count, full.kind), (2, UpdateKind::Full));
    assert_eq!(full.running.len(), 1, "{full:?}");
    fs::write(cockpit.path("go"), "").unwrap();
}
