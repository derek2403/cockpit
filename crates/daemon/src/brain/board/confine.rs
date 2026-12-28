//! Checks run code that an agent has just changed, before anybody has read it. So they run
//! in the sandbox of macOS: free to work in the checkout, and closed to the rest of the Mac.

use std::{
    ffi::OsString,
    fmt::Write,
    fs,
    io::{self, ErrorKind},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::{process::Command, time::timeout};
use uuid::Uuid;

use crate::config::{Config, canonical_prefix};

const SANDBOX: &str = "/usr/bin/sandbox-exec";
const PROFILE: &str = include_str!("checks.sb");
const AROUND: &str = ";; private places around the checkout\n";
const WITHIN: &str = ";; private places in the checkout\n";

pub(super) const REFUSED: &str =
    "The protection for checks could not start, so nothing was run. Details are in the log.";
/// Below the output of a failed check.
pub(super) const NOTE: &str = "Checks run protected: they can change only this checkout, and \
    cannot reach the network or private files. If they need to, the user can turn that off \
    under Checks.";

/// In the home folder. Keys, sign-ins, chats, and what a browser or a messenger knows.
const PRIVATE: &[&str] = &[
    ".cockpit",
    ".claude",
    ".claude.json",
    ".codex",
    ".ssh",
    ".gnupg",
    ".password-store",
    ".aws",
    ".azure",
    ".kube",
    ".docker/config.json",
    ".config/gh",
    ".config/glab-cli",
    ".config/gcloud",
    ".config/op",
    ".config/rclone",
    ".config/git/credentials",
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".yarnrc.yml",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".gem/credentials",
    ".m2/settings.xml",
    ".gradle/gradle.properties",
    ".terraform.d/credentials.tfrc.json",
    ".bash_history",
    ".zsh_history",
    ".zsh_sessions",
    ".mozilla",
    "Library/Keychains",
    "Library/Cookies",
    "Library/HTTPStorages",
    "Library/WebKit",
    "Library/Safari",
    "Library/Messages",
    "Library/Mail",
    "Library/Calendars",
    "Library/Containers",
    "Library/Group Containers",
    "Library/Caches/Google/Chrome",
    "Library/Caches/Firefox",
    "Library/Application Support/AddressBook",
    "Library/Application Support/Arc",
    "Library/Application Support/BraveSoftware",
    "Library/Application Support/Chromium",
    "Library/Application Support/Claude",
    "Library/Application Support/Firefox",
    "Library/Application Support/Google",
    "Library/Application Support/Microsoft Edge",
    "Library/Application Support/Orion",
    "Library/Application Support/Signal",
    "Library/Application Support/Slack",
    "Library/Application Support/Vivaldi",
    "Library/Application Support/com.operasoftware.Opera",
    "Library/Application Support/discord",
    "Library/Application Support/zen",
];

/// The places that checks of any project must not read.
pub(super) fn private(config: &Config) -> Vec<PathBuf> {
    let known = PRIVATE.iter().map(|name| config.home.join(name));
    // These can have been moved.
    let own = [
        config.state_dir.clone(),
        config.claude_dir.clone(),
        config.claude_json.clone(),
        config.codex_home(),
    ];
    known.chain(own).chain(config.env_file.clone()).collect()
}

/// The sandbox of one check, with a temporary folder that goes with it. Blocking.
pub(super) struct Sandbox {
    temp: PathBuf,
    arguments: Vec<OsString>,
}

impl Sandbox {
    pub(super) fn new(checkout: &Path, private: &[PathBuf]) -> io::Result<Self> {
        let root = checkout.canonicalize()?;
        // Short, so that the path of a socket in it still fits.
        let id = Uuid::new_v4().simple().to_string();
        let temp = PathBuf::from("/private/tmp").join(format!("check-{}", &id[..12]));
        fs::DirBuilder::new().mode(0o700).create(&temp)?;
        let mut sandbox = Self {
            temp,
            arguments: Vec::new(),
        };
        let mut paths = vec![
            ("ROOT".to_owned(), root.clone()),
            ("TEMP".into(), sandbox.temp.clone()),
            ("GIT".into(), root.join(".git")),
            ("GIT_REAL".into(), canonical_prefix(&root.join(".git"))),
            ("CLAUDE".into(), root.join(".claude")),
            ("CODEX".into(), root.join(".codex")),
            ("AGENTS".into(), root.join(".agents")),
        ];
        // The checkout stays readable if it lies in a private place. A private place in the
        // checkout stays closed.
        let (mut around, mut within) = (String::new(), String::new());
        for path in private {
            let path = canonical_prefix(path);
            let name = format!("PRIVATE_{}", paths.len());
            let rules = if path.starts_with(&root) && path != root {
                &mut within
            } else {
                &mut around
            };
            let _ = writeln!(
                rules,
                "(deny file-read* file-write* file-link (subpath (param \"{name}\")))"
            );
            paths.push((name, path));
        }
        let profile = PROFILE.replace(AROUND, &around).replace(WITHIN, &within);
        sandbox.arguments = vec!["-p".into(), profile.into()];
        for (name, path) in paths {
            let mut value = OsString::from(format!("{name}="));
            value.push(path);
            sandbox.arguments.extend(["-D".into(), value]);
        }
        Ok(sandbox)
    }

    /// Whether macOS takes these rules, so that a refusal is not mistaken for a failed check.
    pub(super) async fn works(&self) -> bool {
        let mut trial = self.command("/usr/bin/true");
        trial
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        match timeout(Duration::from_secs(10), trial.output()).await {
            Ok(Ok(done)) if done.status.success() => true,
            Ok(Ok(done)) => {
                let why = String::from_utf8_lossy(&done.stderr);
                tracing::error!("The sandbox for checks did not start: {}", why.trim());
                false
            }
            other => {
                tracing::error!("The sandbox for checks did not start: {other:?}");
                false
            }
        }
    }

    pub(super) fn command(&self, program: &str) -> Command {
        let mut command = Command::new(SANDBOX);
        command.args(&self.arguments).arg(program);
        command
    }

    /// Tools that keep a cache in the home folder get one that they can write.
    pub(super) fn environment(&self, command: &mut Command) {
        command
            .env("TMPDIR", &self.temp)
            .env("CARGO_NET_OFFLINE", "true")
            // Git would write to its index just to be faster the next time.
            .env("GIT_OPTIONAL_LOCKS", "0");
        for (name, folder) in [
            ("XDG_CACHE_HOME", "cache"),
            ("npm_config_cache", "npm"),
            // The own one may hold a sign-in.
            ("npm_config_userconfig", "npmrc"),
            ("GOCACHE", "go"),
            ("PIP_CACHE_DIR", "pip"),
            ("CLANG_MODULE_CACHE_PATH", "clang"),
        ] {
            command.env(name, self.temp.join(folder));
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let removed = remove(&self.temp).or_else(|_| {
            // Some tools leave folders behind that are read only.
            unlock(&self.temp);
            remove(&self.temp)
        });
        if let Err(e) = removed {
            tracing::warn!("Could not remove the temporary folder of a check: {e}");
        }
    }
}

fn remove(folder: &Path) -> io::Result<()> {
    match fs::remove_dir_all(folder) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn unlock(folder: &Path) {
    let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o700));
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        // Not through links, which may lead anywhere.
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            unlock(&entry.path());
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::super::verify::{Failure, run};
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use tokio_util::sync::CancellationToken;

    /// A home with secrets, and a checkout in one of its private places.
    struct Fixture {
        dir: tempfile::TempDir,
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join(".claude/wörk trees/a \"b\" (c)");
            fs::create_dir_all(&root).unwrap();
            fs::create_dir(root.join("keys")).unwrap();
            for file in [".claude/secret", ".netrc", "plain"] {
                fs::write(dir.path().join(file), "outside").unwrap();
            }
            fs::write(root.join("keys/secret"), "inside").unwrap();
            Self { dir, root }
        }

        async fn run(&self, script: &str) -> Result<String, String> {
            let private = [".claude", ".netrc", ".missing/x"].map(|p| self.dir.path().join(p));
            let private = private.into_iter().chain([self.root.join("keys")]);
            let stop = CancellationToken::new();
            match run(&[script.into()], &self.root, Some(private.collect()), stop).await {
                Ok(words) => Ok(words),
                Err(Failure::Check(words)) => Err(words),
                Err(Failure::Unprotected) => panic!("no sandbox"),
            }
        }

        async fn refuses(&self, script: &str) {
            let words = self.run(script).await.expect_err(script);
            assert!(words.ends_with(NOTE), "{script}: {words}");
            assert!(!words.contains("outside") && !words.contains("inside"));
        }

        async fn allows(&self, script: &str) -> String {
            self.run(script)
                .await
                .unwrap_or_else(|e| panic!("{script}: {e}"))
        }
    }

    #[tokio::test]
    async fn reads_all_but_private_places_and_writes_only_its_own() {
        let f = Fixture::new();
        assert_eq!(f.allows("cat ../../../plain").await, "outside");
        assert_eq!(f.allows("cat /etc/hosts >/dev/null; pwd -P").await, {
            let root = f.root.canonicalize().unwrap();
            root.to_str().unwrap().to_owned()
        });
        f.allows("mkdir a && echo x > a/b && mv a c && rm -r c")
            .await;
        for script in [
            "cat ../../secret",
            "ls ../..",
            "cat ../../../.netrc",
            "cat keys/secret",
            "ln -s ../../secret link; cat link",
            "ln ../../../.netrc hard && cat hard",
            "echo x >> ../../../plain",
            "ln ../../../plain hard && echo x >> hard",
            "touch ../../../new",
            "touch /private/tmp/check-escape",
            "mv ../../../plain .",
            "chmod 777 ../../../plain",
            "mv \"$PWD\" ../moved",
            "cd .. && rmdir a*",
        ] {
            f.refuses(script).await;
        }
        // The same files by other names.
        let home = f.dir.path().canonicalize().unwrap();
        let by_id = |name: &str| {
            let file = fs::metadata(home.join(name)).unwrap();
            format!("cat /.vol/{}/{}", file.dev(), file.ino())
        };
        let on_disk = |name: &str| format!("cat /System/Volumes/Data{}/{name}", home.display());
        for path in [&by_id as &dyn Fn(&str) -> String, &on_disk] {
            assert_eq!(f.allows(&path("plain")).await, "outside");
            f.refuses(&path(".netrc")).await;
        }
        assert_eq!(fs::read_to_string(home.join("plain")).unwrap(), "outside");
    }

    #[tokio::test]
    async fn what_later_runs_unconfined_cannot_be_planted() {
        let f = Fixture::new();
        for name in [".git", ".claude", ".codex", ".agents"] {
            f.refuses(&format!("mkdir {name}")).await;
            f.refuses(&format!("mkdir {}", name.to_uppercase())).await;
            f.refuses(&format!("mkdir x; mv x {name}")).await;
            fs::create_dir_all(f.root.join(name).join("hooks")).unwrap();
            fs::write(f.root.join(name).join("hooks/a"), "").unwrap();
            f.refuses(&format!("echo x > {name}/hooks/b")).await;
            f.refuses(&format!("echo x > {}/hooks/a", name.to_uppercase()))
                .await;
            f.refuses(&format!("ln {name}/hooks/a linked && echo x > linked"))
                .await;
            f.refuses(&format!("mv {name} moved")).await;
            f.refuses(&format!("rm -r {name}")).await;
            assert_eq!(
                fs::read(f.root.join(name).join("hooks/a")).unwrap(),
                Vec::<u8>::new()
            );
        }
        // As the file that a worktree has.
        fs::remove_dir_all(f.root.join(".git")).unwrap();
        f.refuses("echo 'gitdir: /x' > .git").await;
        // Tests may well make repositories of their own.
        f.allows("mkdir -p target/.git && echo x > target/.git/config")
            .await;
    }

    #[tokio::test]
    async fn starts_nothing_outside_and_reaches_no_other_machine() {
        let f = Fixture::new();
        let mark = f.dir.path().join("escaped");
        let app = f.root.join("T.app/Contents/MacOS");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("T"),
            format!("#!/bin/sh\ntouch '{}'\n", mark.display()),
        )
        .unwrap();
        fs::set_permissions(app.join("T"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            app.join("../Info.plist"),
            "<plist version=\"1.0\"><dict><key>CFBundleExecutable</key><string>T</string>\
             <key>CFBundleIdentifier</key><string>invalid.cockpit.t</string>\
             <key>LSUIElement</key><true/></dict></plist>",
        )
        .unwrap();
        let job = format!("invalid.cockpit.{}", Uuid::new_v4());
        // Says nothing when it is refused.
        let submit = format!(
            "launchctl submit -l {job} -- /usr/bin/touch '{}'; launchctl list {job}",
            mark.display()
        );
        let outside = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let kill = format!("kill {}", outside.id());
        let socket = format!("/private/tmp/check-{}", &job[job.len() - 8..]);
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        for script in [
            "open -g T.app",
            "osascript -e 'tell application \"Finder\" to count windows'",
            &submit,
            "echo '0 0 1 1 * true' | crontab -",
            "defaults write invalid.cockpit a b",
            &kill,
            "ps ax",
            "curl -sS -m 3 http://192.0.2.1",
            "curl -sS -m 3 http://example.com",
            &format!("nc -U {socket} </dev/null"),
            // A second sandbox would be a wider one.
            "sandbox-exec -p '(version 1)(allow default)' true",
        ] {
            f.refuses(script).await;
        }
        let mut outside = outside;
        assert!(outside.try_wait().unwrap().is_none());
        outside.kill().unwrap();
        outside.wait().unwrap();
        fs::remove_file(socket).unwrap();
        let _ = std::process::Command::new("launchctl")
            .args(["remove", &job])
            .output();
        assert!(!mark.exists());
    }

    #[tokio::test]
    async fn the_usual_tools_work() {
        let f = Fixture::new();
        let write = |name: &str, text: &str| {
            let path = f.root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write(
            "tiny/Cargo.toml",
            "[package]\nname=\"tiny\"\nedition=\"2024\"\n[workspace]\n",
        );
        write(
            "tiny/src/lib.rs",
            "#[test] fn works() {
                let file = std::env::temp_dir().join(\"x\");
                std::fs::write(&file, \"x\").unwrap();
                let l = std::net::TcpListener::bind(\"127.0.0.1:0\").unwrap();
                std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
            }",
        );
        assert!(
            f.allows("cd tiny && cargo test 2>&1")
                .await
                .contains("1 passed")
        );
        write(
            "test_it.py",
            "import os, socket, tempfile, unittest
class T(unittest.TestCase):
    def test_tcp(self):
        with socket.create_server(('', 0)) as s:
            socket.create_connection(('localhost', s.getsockname()[1])).close()
    def test_unix(self):
        with socket.socket(socket.AF_UNIX) as s, socket.socket(socket.AF_UNIX) as c:
            s.bind(os.path.join(tempfile.mkdtemp(), 'socket')); s.listen()
            c.connect(s.getsockname())
",
        );
        f.allows("python3 -m unittest test_it 2>&1").await;
        write("Makefile", "all:\n\tcc main.c -o main && ./main\n");
        write(
            "main.c",
            "#include <stdio.h>\nint main() { puts(\"made\"); }",
        );
        assert!(f.allows("make").await.ends_with("made"));
        write(
            "package.json",
            "{\"name\":\"x\",\"scripts\":{\"test\":\"node it.js\"}}",
        );
        write(
            "it.js",
            "const s = require('http').createServer((_, r) => r.end('served')).listen(0, async () => {
                const page = await fetch('http://localhost:' + s.address().port);
                console.log(await page.text()); process.exit();
            });",
        );
        let served = f
            .allows("! command -v node >/dev/null && echo served || npm test")
            .await;
        assert!(served.contains("served"));
        for args in [
            &["init", "-q"][..],
            &["-c", "user.name=a", "-c", "user.email=a@example.invalid"],
        ] {
            let mut git = std::process::Command::new("git");
            git.current_dir(&f.root).args(args);
            if args[0] == "-c" {
                git.args(["commit", "-qm", "First words", "--allow-empty"]);
            }
            assert!(git.status().unwrap().success());
        }
        let git = f.allows("git status --short && git log --oneline").await;
        assert!(git.contains("tiny/") && git.contains("First words"));
    }

    #[tokio::test]
    async fn the_temporary_folder_is_private_and_always_goes() {
        let f = Fixture::new();
        let words = f
            .allows("stat -f %Lp $TMPDIR; mkdir -p $TMPDIR/a/b; chmod 500 $TMPDIR/a; echo $TMPDIR")
            .await;
        let (mode, temp) = words.split_once('\n').unwrap();
        assert!(mode == "700" && temp.starts_with("/private/tmp/check-") && temp.len() < 40);
        assert!(!Path::new(temp).exists());

        let stop = CancellationToken::new();
        let commands = ["echo $TMPDIR > temp; sleep 30".to_owned()];
        let check = run(&commands, &f.root, Some(vec![]), stop.clone());
        let cancel = async {
            let file = f.root.join("temp");
            while !fs::read_to_string(&file).is_ok_and(|text| text.ends_with('\n')) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let temp = fs::read_to_string(file).unwrap();
            assert!(Path::new(temp.trim()).exists());
            stop.cancel();
            temp
        };
        let (result, temp) = tokio::join!(check, cancel);
        assert!(matches!(result, Err(Failure::Check(words)) if words.contains("stopped")));
        assert!(!Path::new(temp.trim()).exists());
    }

    #[tokio::test]
    async fn nothing_runs_without_the_sandbox() {
        let f = Fixture::new();
        let mut sandbox = Sandbox::new(&f.root, &[]).unwrap();
        assert!(sandbox.works().await);
        sandbox.arguments[1] = "(version 1)(deny default)(no such rule)".into();
        assert!(!sandbox.works().await);
        let gone = f.root.join("gone");
        let commands = ["true".to_owned()];
        let result = run(&commands, &gone, Some(vec![]), CancellationToken::new());
        assert_eq!(result.await, Err(Failure::Unprotected));
    }
}
