//! That the check for secrets reaches what cockpit starts: a run of Claude, the server of Codex
//! and a terminal. How git then uses it is in `git_hooks.rs`.

use std::os::unix::fs::PermissionsExt;

use super::*;

/// Makes the hooks removable again, whatever happens.
struct Checked(Cockpit);

impl Drop for Checked {
    fn drop(&mut self) {
        let folder = self.0.path("state/source.git-hooks");
        let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o700));
    }
}

/// Stands before one of the fakes, and commits as an agent does: in a shell that it starts.
fn committing(home: &TempDir, name: &str, fake: &str) -> String {
    let path = home.path().join(name);
    let text = format!(
        "#!/bin/sh\n\
         cd \"$HOME/Developer/app\" && /bin/sh -c 'git commit -qm x' 2> \"$HOME/{name}.said\"\n\
         echo $? > \"$HOME/{name}.code\"\n\
         printf '%s\\n' \"$@\" > \"$HOME/{name}.args\"\n\
         cd \"$OLDPWD\"\n\
         exec '{}/tests/{fake}' \"$@\"\n",
        env!("CARGO_MANIFEST_DIR")
    );
    fs::write(&path, text).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path.to_str().unwrap().to_owned()
}

/// With an env file whose value is staged in another file.
fn start(switch: &str) -> Checked {
    let home = prepare();
    let app = home.path().join("Developer/app");
    fs::create_dir_all(home.path().join("fake")).unwrap();
    fs::write(
        home.path().join(".gitconfig"),
        "[user]\nname = Test\nemail = test@example.com\n",
    )
    .unwrap();
    let value = "a1B2c3D4e5F6".repeat(3);
    fs::write(app.join(".env"), format!("SOME_KEY={value}\n")).unwrap();
    fs::write(app.join("a.txt"), format!("x\n{value}\n")).unwrap();
    for args in [&["init", "-q"][..], &["add", "a.txt"]] {
        let mut git = Command::new("git");
        git.args(args).current_dir(&app).env("HOME", home.path());
        assert!(git.status().unwrap().success());
    }
    let claude = committing(&home, "claude", "fake-claude.sh");
    let codex = committing(&home, "codex", "fake-codex.py");
    let codex_home = home.path().join("fake");
    let codex_home = codex_home.to_str().unwrap().to_owned();
    Checked(Cockpit::start_with(
        home,
        &[
            ("COCKPIT_COMMIT_CHECK", switch),
            ("CLAUDE_BIN", &claude),
            ("CODEX_BIN", &codex),
            ("CODEX_HOME", &codex_home),
        ],
    ))
}

const STOPPED: &str = "a.txt:2  value of SOME_KEY from .env";

#[tokio::test]
async fn claude_cannot_commit_a_secret() {
    let cockpit = start("on");
    let mut ws = cockpit.0.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hello").await;
    whole_run(&mut ws).await;
    let said = fs::read_to_string(cockpit.0.path("claude.said")).unwrap();
    assert!(said.contains(STOPPED), "{said}");
    assert_eq!(read_trimmed(&cockpit.0.path("claude.code")), "1");
}

#[tokio::test]
async fn codex_cannot_commit_a_secret() {
    let cockpit = start("on");
    let (_, mut ws) = cockpit.0.codex_chat().await;
    prompt(&mut ws, "app", "hello").await;
    whole_run(&mut ws).await;
    let said = fs::read_to_string(cockpit.0.path("codex.said")).unwrap();
    assert!(said.contains(STOPPED), "{said}");
    // Told as settings too, as Codex may keep variables with such names from its commands.
    let folder = cockpit.0.home.path().join("state/source.git-hooks");
    let args = fs::read_to_string(cockpit.0.path("codex.args")).unwrap();
    assert_eq!(
        args,
        format!(
            "app-server\n\
             -c\nshell_environment_policy.set.GIT_CONFIG_COUNT=\"1\"\n\
             -c\nshell_environment_policy.set.GIT_CONFIG_KEY_0=\"core.hooksPath\"\n\
             -c\nshell_environment_policy.set.GIT_CONFIG_VALUE_0=\"{}\"\n",
            folder.display()
        )
    );
}

#[tokio::test]
async fn a_terminal_cannot_commit_a_secret() {
    let cockpit = start("on");
    let (mut ws, _) = cockpit.0.terminal().await;
    type_in(&mut ws, "git commit -qm x; echo code$((40+$?))\r").await;
    let out = expect_output(&mut ws, "code41").await;
    assert!(out.contains(STOPPED), "{out}");
}

#[tokio::test]
async fn the_check_can_be_switched_off() {
    let cockpit = start("off");
    assert!(!cockpit.0.path("state/source.git-hooks").exists());
    let mut ws = cockpit.0.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws, "app", "hello").await;
    whole_run(&mut ws).await;
    assert_eq!(read_trimmed(&cockpit.0.path("claude.code")), "0");
}
