//! Has git look for secrets before every commit in the agents and terminals that cockpit starts.
//!
//! git takes settings from the environment, and one of them names the folder with the hooks. So
//! neither a repository nor the user's own settings are changed. As this folder takes the place
//! of the repository's own, it has every hook that git knows, each of which hands on to the one
//! that would have run without it (`forward.sh`).

use std::{
    ffi::OsString,
    fs, io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};

use crate::{config::Config, hooks::quoted};

const SCRIPT: &str = include_str!("forward.sh");
/// All that git runs on the side of whoever commits and pushes. What a server runs when it
/// receives a push is not among them: git takes these settings away before it goes there.
const NAMES: [&str; 17] = [
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-commit",
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "pre-push",
    "post-rewrite",
    "pre-auto-gc",
    "post-index-change",
    "reference-transaction",
    "sendemail-validate",
];

fn folder(config: &Config) -> PathBuf {
    // The copies for the standby server leave out what begins with `source.`: the hooks name
    // the program of this host.
    config.state_dir.join("source.git-hooks")
}

fn allow(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// Writes the folder anew. Only `checker`, the program, may have moved since the last time.
fn write(folder: &Path, checker: &Path) -> io::Result<()> {
    let quoted = |path: &Path| quoted(path).map_err(io::Error::other);
    let script = SCRIPT.replacen("__OWN__", &quoted(folder)?, 1).replacen(
        "__COCKPIT__",
        &quoted(checker)?,
        1,
    );
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)?;
    allow(folder, 0o700)?;
    for name in NAMES {
        // In one step, as a commit may be on its way.
        let new = folder.join(format!("{name}.new"));
        let _ = fs::remove_file(&new);
        fs::write(&new, &script)?;
        allow(&new, 0o500)?;
        fs::rename(new, folder.join(name))?;
    }
    for entry in fs::read_dir(folder)?.flatten() {
        if !NAMES.iter().any(|name| entry.file_name() == *name) {
            let _ = fs::remove_file(entry.path());
        }
    }
    // Tools such as lefthook install themselves where git says that the hooks are. In here they
    // would run for every repository, and the check for none.
    allow(folder, 0o500)
}

/// Blocking. Without the folder there is no check, but everything else goes on.
pub fn install(config: &Config) {
    let Some(checker) = &config.commit_checker else {
        return;
    };
    if let Err(e) = write(&folder(config), checker) {
        tracing::error!("commits of agents and terminals are not checked for secrets: {e}");
    }
}

/// What a program that cockpit starts gets, so that its git finds the folder. git counts its
/// settings in the environment, and those that are there already stay.
pub fn environment(config: &Config) -> Vec<(String, OsString)> {
    let before = std::env::var_os("GIT_CONFIG_COUNT");
    let before = before.as_ref().map(|count| count.to_str().unwrap_or("?"));
    settings(config, before)
}

fn settings(config: &Config, before: Option<&str>) -> Vec<(String, OsString)> {
    let folder = folder(config);
    // git would take a folder without hooks for a repository that has none.
    if config.commit_checker.is_none() || !folder.join("pre-commit").is_file() {
        return Vec::new();
    }
    let n = match before.unwrap_or_default() {
        "" => 0,
        // git refuses to work with it anyway.
        count => match count.parse::<u32>() {
            Ok(n) => n,
            Err(_) => return Vec::new(),
        },
    };
    vec![
        ("GIT_CONFIG_COUNT".into(), (n + 1).to_string().into()),
        (format!("GIT_CONFIG_KEY_{n}"), "core.hooksPath".into()),
        (format!("GIT_CONFIG_VALUE_{n}"), folder.into()),
    ]
}

/// The same for Codex, as options. Its own settings can keep variables with `KEY` in their name
/// from the commands that it runs, and with only one half of them git would not work at all.
pub fn codex_options(config: &Config) -> Vec<String> {
    let set = |(key, value): (String, OsString)| {
        // Text in JSON is text in TOML as well.
        let value = serde_json::Value::from(value.to_str()?);
        Some([
            "-c".into(),
            format!("shell_environment_policy.set.{key}={value}"),
        ])
    };
    let options = environment(config).into_iter().map(set);
    // All of them or none.
    let options: Option<Vec<[String; 2]>> = options.collect();
    options.unwrap_or_default().into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_of_git_that_are_there_already_keep_their_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();
        let mut config = Config::from_lookup(dir.path(), |key| {
            Some(match key {
                "HOME" | "WATCH_ROOT" | "COCKPIT_STATE_DIR" => home.into(),
                "CLAUDE_BIN" => "/bin/sh".into(),
                "AGENT_AUTH_TOKEN" => "0123456789abcdef-test-token-0123456789".into(),
                _ => return None,
            })
        })
        .unwrap();
        // Without the folder git would run no hook at all.
        assert!(settings(&config, None).is_empty());
        fs::create_dir(folder(&config)).unwrap();
        fs::write(folder(&config).join("pre-commit"), "").unwrap();
        let first = |before| {
            let set = settings(&config, before).into_iter().take(2);
            set.map(|(key, value)| format!("{key}={}", value.to_str().unwrap()))
                .collect::<Vec<_>>()
        };
        for before in [None, Some(""), Some("0")] {
            assert_eq!(
                first(before),
                ["GIT_CONFIG_COUNT=1", "GIT_CONFIG_KEY_0=core.hooksPath"]
            );
        }
        assert_eq!(
            first(Some("2")),
            ["GIT_CONFIG_COUNT=3", "GIT_CONFIG_KEY_2=core.hooksPath"]
        );
        assert!(first(Some("x")).is_empty());
        config.commit_checker = None;
        assert!(settings(&config, None).is_empty());
    }
}
