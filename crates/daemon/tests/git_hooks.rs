//! The hooks that git finds through the environment of agents and terminals: with the real git
//! and the real binary, in repositories that have hooks of their own.

use std::{
    ffi::OsString,
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use cockpit::{config::Config, secrets::hooks};
use tempfile::TempDir;

struct Place {
    dir: TempDir,
    env: Vec<(String, OsString)>,
}

impl Drop for Place {
    fn drop(&mut self) {
        // It is read only, which would keep the temporary folder from going away.
        let _ = fs::set_permissions(self.hooks(), fs::Permissions::from_mode(0o700));
    }
}

/// What looks like a token, and is nowhere in this file as one piece.
fn token() -> String {
    format!("gh{}_{}", "p", "a1B2c3D4e5F6".repeat(3))
}

fn script(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{text}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Place {
    /// With spaces and a quote in every path.
    fn new() -> Self {
        Self::with_checker(Path::new(env!("CARGO_BIN_EXE_cockpit")))
    }

    fn with_checker(checker: &Path) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("it's a home");
        for path in ["repo", "tmp"] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        let mut config = Config::from_lookup(&root, |key| {
            Some(match key {
                "HOME" => root.to_str().unwrap().into(),
                "WATCH_ROOT" => root.join("repo").to_str().unwrap().into(),
                "CLAUDE_BIN" => "/bin/sh".into(),
                "COCKPIT_STATE_DIR" => root.join("state dir").to_str().unwrap().into(),
                "AGENT_AUTH_TOKEN" => "0123456789abcdef-test-token-0123456789".into(),
                _ => return None,
            })
        })
        .unwrap();
        config.commit_checker = Some(checker.to_owned());
        hooks::install(&config);
        // A second start finds the folder there already.
        hooks::install(&config);
        let place = Self {
            env: hooks::environment(&config),
            dir,
        };
        fs::write(
            place.root().join(".gitconfig"),
            "[user]\nname = Test\nemail = test@example.com\n[init]\ndefaultBranch = main\n",
        )
        .unwrap();
        place.ok(&["init", "-q"]);
        place
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("it's a home")
    }

    fn repo(&self) -> PathBuf {
        self.root().join("repo")
    }

    fn hooks(&self) -> PathBuf {
        self.root().join("state dir/source.git-hooks")
    }

    fn command(&self, program: &str, dir: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", self.root())
            .env("PATH", "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::null())
            .current_dir(dir);
        command
    }

    fn git_in(&self, dir: &Path, args: &[&str]) -> Output {
        self.command("git", dir).args(args).output().unwrap()
    }

    fn git(&self, args: &[&str]) -> Output {
        self.git_in(&self.repo(), args)
    }

    fn ok(&self, args: &[&str]) -> String {
        let done = self.git(args);
        assert!(done.status.success(), "git {args:?}: {}", words(&done));
        String::from_utf8(done.stdout).unwrap().trim().to_owned()
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.repo().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn log(&self) -> String {
        fs::read_to_string(self.root().join("log")).unwrap_or_default()
    }

    fn commits(&self) -> usize {
        let listed = self.git(&["rev-list", "--all"]).stdout;
        String::from_utf8(listed).unwrap().lines().count()
    }
}

fn words(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_commit_with_a_secret_is_stopped_by_name() {
    let place = Place::new();
    place.write("a b.ts", &format!("one\nconst t = '{}';\n", token()));
    place.ok(&["add", "."]);
    let done = place.git(&["commit", "-m", "x"]);
    let said = words(&done);
    assert!(!done.status.success());
    assert!(said.contains("a b.ts:2  GitHub token"), "{said}");
    assert!(said.contains("ask the user"), "{said}");
    assert!(!said.contains(&token()), "{said}");
    assert_eq!(place.commits(), 0);

    // After the yes of the user, for this one commit.
    let mut command = place.command("git", &place.repo());
    command.env("COCKPIT_COMMIT_CHECK", "off");
    assert!(
        command
            .args(["commit", "-qm", "x"])
            .status()
            .unwrap()
            .success()
    );

    // Files named in the command and all changed ones are looked at as well.
    for args in [
        &["commit", "-qam", "y"][..],
        &["commit", "-qm", "y", "--", "b.ts"],
    ] {
        place.write("b.ts", "fine\n");
        place.ok(&["add", "b.ts"]);
        place.ok(&["commit", "-qm", "b", "--allow-empty"]);
        place.write("b.ts", &format!("'{}'\n", token()));
        assert!(words(&place.git(args)).contains("b.ts:1"), "{args:?}");
        place.write("b.ts", "fine\n");
    }
}

#[test]
fn the_hook_of_the_repository_still_runs() {
    let place = Place::new();
    let log = place.root().join("log");
    let note = |words: &str| format!("echo \"{words}\" >> \"{}\"", log.display());
    // What it stages is committed, and what it starts sees no setting of cockpit.
    script(
        &place.repo().join(".git/hooks/pre-commit"),
        &format!(
            "{}\n{}\necho made > made.txt && git add made.txt\ntest ! -e stop",
            note("own $PWD"),
            note("[$(git config core.hooksPath)$GIT_CONFIG_COUNT]")
        ),
    );
    script(
        &place.repo().join(".git/hooks/commit-msg"),
        &format!(
            "{}\necho more >> \"$1\"\n! grep -q bad \"$1\"",
            note("msg $# $1")
        ),
    );
    script(&place.repo().join(".git/hooks/post-commit"), &note("post"));
    place.write("a.txt", "a\n");
    place.ok(&["add", "."]);
    place.ok(&["commit", "-qm", "first"]);
    let top = place.repo().canonicalize().unwrap();
    assert_eq!(
        place.log(),
        format!(
            "own {}\n[]\nmsg 1 .git/COMMIT_EDITMSG\npost\n",
            top.display()
        )
    );
    assert_eq!(place.ok(&["log", "-1", "--format=%B"]), "first\nmore");
    assert_eq!(place.ok(&["ls-files"]), "a.txt\nmade.txt");

    // Each can refuse.
    assert!(
        !place
            .git(&["commit", "--allow-empty", "-qm", "bad"])
            .status
            .success()
    );
    place.write("stop", "");
    assert!(
        !place
            .git(&["commit", "--allow-empty", "-qm", "x"])
            .status
            .success()
    );
    assert_eq!(place.commits(), 1);

    // One that is not executable is not run, as without cockpit.
    let own = place.repo().join(".git/hooks/pre-commit");
    fs::set_permissions(own, fs::Permissions::from_mode(0o644)).unwrap();
    place.ok(&["commit", "--allow-empty", "-qm", "x"]);
}

#[test]
fn hooks_in_a_folder_of_the_repository() {
    let place = Place::new();
    let log = place.root().join("log");
    script(
        &place.repo().join(".husky/pre-commit"),
        &format!("echo \"husky ${{0##*/}}\" >> \"{}\"\nexit 3", log.display()),
    );
    // As husky does it, in an agent's shell.
    place.ok(&["config", "core.hooksPath", ".husky"]);
    place.write("sub dir/a.txt", "a\n");
    place.ok(&["add", "sub dir"]);
    let sub = place.repo().join("sub dir");
    assert!(!place.git_in(&sub, &["commit", "-qm", "x"]).status.success());
    assert_eq!(place.log(), "husky pre-commit\n");

    // One folder for all repositories, from the user's own settings.
    place.ok(&["config", "--unset", "core.hooksPath"]);
    script(
        &place.root().join("all hooks/pre-commit"),
        &format!("echo all >> \"{}\"", log.display()),
    );
    place.ok(&["config", "--global", "core.hooksPath", "~/all hooks"]);
    place.ok(&["commit", "-qm", "x"]);
    assert!(place.log().ends_with("\nall\n"));
}

#[test]
fn linked_working_trees() {
    let place = Place::new();
    let log = place.root().join("log");
    place.ok(&["commit", "--allow-empty", "-qm", "first"]);
    place.ok(&["worktree", "add", "-q", "-b", "side", "../side tree"]);
    let side = place.root().join("side tree");
    script(
        &place.repo().join(".git/hooks/pre-commit"),
        &format!(
            "echo \"shared $(basename \"$PWD\")\" >> \"{}\"",
            log.display()
        ),
    );
    fs::write(side.join("a.ts"), format!("'{}'\n", token())).unwrap();
    assert!(place.git_in(&side, &["add", "."]).status.success());
    let done = place.git_in(&side, &["commit", "-qm", "x"]);
    assert!(words(&done).contains("a.ts:1  GitHub token"));
    // The check comes first.
    assert_eq!(place.log(), "");
    fs::write(side.join("a.ts"), "fine\n").unwrap();
    assert!(
        place
            .git_in(&side, &["commit", "-qam", "x"])
            .status
            .success()
    );
    assert_eq!(place.log(), "shared side tree\n");

    // A relative folder is the one of this working tree.
    place.ok(&["config", "core.hooksPath", ".husky"]);
    script(&side.join(".husky/pre-commit"), "exit 1");
    let empty = ["commit", "--allow-empty", "-qm", "y"];
    assert!(!place.git_in(&side, &empty).status.success());
    place.ok(&empty);
}

#[test]
fn a_push_hands_on_its_arguments_its_input_and_the_answer() {
    let place = Place::new();
    let log = place.root().join("log");
    place.ok(&["init", "-q", "--bare", "../there.git"]);
    place.ok(&["remote", "add", "there", "../there.git"]);
    place.ok(&["commit", "--allow-empty", "-qm", "first"]);
    script(
        &place.repo().join(".git/hooks/pre-push"),
        &format!(
            "{{ echo \"$# $1 $2\"; cat; }} >> \"{}\"\ntest ! -e stop",
            log.display()
        ),
    );
    // What the other side runs is none of our business.
    script(
        &place.root().join("there.git/hooks/post-receive"),
        &format!(
            "echo \"there $(git config core.hooksPath)\" >> \"{}\"",
            log.display()
        ),
    );
    place.ok(&["push", "-q", "there", "main"]);
    let head = place.ok(&["rev-parse", "HEAD"]);
    let none = "0".repeat(40);
    assert_eq!(
        place.log(),
        format!("2 there ../there.git\nrefs/heads/main {head} refs/heads/main {none}\nthere \n")
    );
    place.write("stop", "");
    place.ok(&["commit", "--allow-empty", "-qm", "second"]);
    assert!(!place.git(&["push", "-q", "there", "main"]).status.success());
}

#[test]
fn settings_that_are_there_already_stay() {
    let place = Place::new();
    script(
        &place.repo().join(".git/hooks/pre-commit"),
        "git config test.a > seen; git config test.b >> seen",
    );
    // Ours first, then last.
    for ours in [0, 1] {
        let (folder, other) = (place.hooks(), 1 - ours);
        let mut command = place.command("git", &place.repo());
        command
            .env("GIT_CONFIG_COUNT", "3")
            .env(format!("GIT_CONFIG_KEY_{}", ours * 2), "core.hooksPath")
            .env(format!("GIT_CONFIG_VALUE_{}", ours * 2), &folder)
            .env("GIT_CONFIG_KEY_1", "test.a")
            .env("GIT_CONFIG_VALUE_1", "it's \"a\" $b")
            .env(format!("GIT_CONFIG_KEY_{}", other * 2), "test.b")
            .env(format!("GIT_CONFIG_VALUE_{}", other * 2), "b");
        let done = command
            .args(["commit", "--allow-empty", "-qm", "x"])
            .output()
            .unwrap();
        assert!(done.status.success(), "{}", words(&done));
        let seen = fs::read_to_string(place.repo().join("seen")).unwrap();
        assert_eq!(seen, "it's \"a\" $b\nb\n");
    }
}

#[test]
fn a_broken_or_missing_checker_blocks_nothing() {
    for (checker, says) in [
        ("missing", ""),
        ("broken", "did not work"),
        ("crash", "did not work"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("cockpit");
        match checker {
            "broken" => script(&program, "exit 2"),
            "crash" => script(&program, "kill -9 $$"),
            _ => {}
        }
        let place = Place::with_checker(&program);
        script(
            &place.repo().join(".git/hooks/pre-commit"),
            "echo ran > ran",
        );
        place.write("a.ts", &format!("'{}'\n", token()));
        place.ok(&["add", "a.ts"]);
        let done = place.git(&["commit", "-qm", "x"]);
        assert!(done.status.success(), "{checker}");
        assert!(words(&done).contains(says), "{checker}");
        assert!(place.repo().join("ran").exists(), "{checker}");
    }
}

#[test]
fn tools_cannot_install_their_hooks_for_all_repositories() {
    let place = Place::new();
    // Nothing is read only for root, as tests in a container may run.
    if fs::write(place.hooks().join("probe"), "").is_ok() && unsafe { libc::geteuid() } == 0 {
        return;
    }
    assert!(fs::write(place.hooks().join("pre-commit"), "x").is_err());
    assert!(fs::write(place.hooks().join("other"), "x").is_err());
    assert!(fs::rename(place.hooks().join("pre-commit"), place.hooks().join("old")).is_err());
}

#[test]
fn the_command_by_itself() {
    let place = Place::new();
    let check = |dir: &Path, args: &[&str]| {
        let program = env!("CARGO_BIN_EXE_cockpit");
        let mut command = place.command(program, dir);
        command.arg("check-commit").args(args).output().unwrap()
    };
    assert!(check(&place.repo(), &[]).status.success());
    fs::write(place.repo().join(".env"), "PORT=1\n").unwrap();
    place.write("sub/a.txt", "a\n");
    place.ok(&["add", "-f", "."]);
    let done = check(&place.repo().join("sub"), &[]);
    assert_eq!(done.status.code(), Some(1));
    assert!(words(&done).contains("  .env  an env file, which should not be committed"));
    // No repository is no reason to fail.
    let done = check(&place.root(), &[]);
    assert!(done.status.success() && words(&done).contains("did not work"));
    assert_eq!(check(&place.repo(), &["x"]).status.code(), Some(2));
}

#[test]
fn a_hook_reads_its_input_line_by_line() {
    // Of the hooks with input, this one is called the most often.
    let place = Place::new();
    let log = place.root().join("log");
    script(
        &place.repo().join(".git/hooks/reference-transaction"),
        &format!("echo \"$1 $(wc -l | tr -d ' ')\" >> \"{}\"", log.display()),
    );
    place.ok(&["commit", "--allow-empty", "-qm", "x"]);
    let before = place.log();
    let head = place.ok(&["rev-parse", "HEAD"]);
    let mut child = place
        .command("git", &place.repo())
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let lines: String = (0..500)
        .map(|n| format!("create refs/heads/b{n} {head}\n"))
        .collect();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(lines.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert!(
        place.log()[before.len()..].contains("committed 500\n"),
        "{}",
        place.log()
    );
}
