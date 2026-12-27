//! Agent commands available in the current project. Only the server sees skill paths.
use crate::{
    routes::{Reply, bad_request, resolve},
    state::{Shared, lock, read_private, write_private},
};
use axum::{
    Json,
    extract::{Path, State},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex},
};

type Commands = BTreeMap<String, String>;
type Known = BTreeMap<String, Commands>;

/// What Claude offered at the start of its last run in each folder. It is kept on disk,
/// so that a restart of the daemon does not empty the menu.
pub struct Catalog(Arc<Store>);

struct Store {
    path: PathBuf,
    known: Mutex<Known>,
    writer: Mutex<()>,
}

fn valid(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with("__")
        && name.len() <= 150
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "-_:.".contains(c))
}

impl Store {
    fn save(&self) {
        let _writer = lock(&self.writer);
        let known = serde_json::to_vec(&*lock(&self.known));
        if let Ok(bytes) = known
            && let Err(e) = write_private(&self.path, &bytes)
        {
            tracing::warn!("could not save claude-commands.json: {e}");
        }
    }
}

impl Catalog {
    pub fn load(dir: &FsPath) -> Self {
        let path = dir.join("claude-commands.json");
        Self(Arc::new(Store {
            known: Mutex::new(read_private(&path)),
            path,
            writer: Mutex::new(()),
        }))
    }

    fn of(&self, folder: &str) -> Commands {
        lock(&self.0.known).get(folder).cloned().unwrap_or_default()
    }

    pub fn remember(&self, folder: &str, names: Vec<String>, terminal: Vec<String>) {
        if self.learn(folder, names, terminal) {
            let store = self.0.clone();
            tokio::task::spawn_blocking(move || store.save());
        }
    }

    /// Whether anything is new.
    fn learn(&self, folder: &str, names: Vec<String>, terminal: Vec<String>) -> bool {
        let mut commands = Commands::new();
        for name in names {
            if !valid(&name) || terminal.contains(&name) {
                continue;
            }
            let description = match name.as_str() {
                "exit" | "quit" | "logout" | "login" | "resume" | "rename" | "terminal-setup"
                | "theme" | "vim" | "config" | "statusline" | "keybindings" | "desktop" | "ide"
                | "remote-control" | "upgrade" | "permissions" | "fast" | "model" | "effort"
                | "rewind" | "color" | "doctor" | "bashes" | "fork" | "memory" | "hooks"
                | "mcp" | "plugin" | "plugins" | "status" | "usage" | "help" | "skills"
                | "agents" | "output-style" | "export" | "copy" | "goal" => continue,
                "init" => "Create project guidance",
                "review" => "Review the changes",
                "code-review" => "Review code",
                "context" => "Show what fills the context window",
                "compact" => "Summarize this conversation",
                "cost" => "Show usage",
                "diff" => "Show changes",
                _ => "Claude command or skill",
            };
            commands.insert(name, description.into());
        }
        let old = lock(&self.0.known).insert(folder.to_owned(), commands.clone());
        old.as_ref() != Some(&commands)
    }
}

pub async fn list(
    State(state): State<Shared>,
    Path((folder, agent)): Path<(String, String)>,
) -> Reply<Commands> {
    let cwd = resolve(&state, &folder).await?;
    if !state.trust.is_trusted(&cwd) {
        return Err(bad_request("Trust this folder first"));
    }
    let mut entries = match agent.as_str() {
        "claude" => state.commands.of(&folder),
        "codex" => {
            let client = state
                .codex
                .connect(&state)
                .await
                .map_err(|e| bad_request(&e))?;
            let data = client
                .call("skills/list", json!({"cwds":[cwd]}))
                .await
                .map_err(|e| bad_request(&e))?;
            skills(&data)
                .map(|s| {
                    let description = s["interface"]["shortDescription"]
                        .as_str()
                        .or_else(|| s["shortDescription"].as_str())
                        .or_else(|| s["description"].as_str())
                        .unwrap_or("Codex skill");
                    (
                        s["name"].as_str().unwrap().to_owned(),
                        description.chars().take(240).collect(),
                    )
                })
                .collect()
        }
        _ => return Err(bad_request("Unknown agent")),
    };
    for &(name, label) in protocol::CHAT_COMMANDS {
        entries.insert(name.into(), label.into());
    }
    Ok(Json(entries))
}

pub fn skills(data: &Value) -> impl Iterator<Item = &Value> {
    all_skills(data).filter(|skill| skill["enabled"] == true)
}

/// Also those that are switched off.
pub fn all_skills(data: &Value) -> impl Iterator<Item = &Value> {
    data["data"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|row| row["skills"].as_array().into_iter().flatten())
        .filter(|skill| skill["name"].as_str().is_some_and(valid) && skill["path"].is_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_useful_commands_in_their_folder_also_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let learn = |catalog: &Catalog| {
            let names = ["__secret", "a", "terminal", "exit", "pr:review"];
            catalog.learn(
                "one",
                names.map(String::from).to_vec(),
                vec!["terminal".into()],
            )
        };
        let catalog = Catalog::load(dir.path());
        assert!(learn(&catalog));
        assert!(!learn(&catalog), "nothing new to save");
        catalog.0.save();
        let catalog = Catalog::load(dir.path());
        let names: Vec<_> = catalog.of("one").into_keys().collect();
        assert_eq!(names, ["a", "pr:review"]);
        assert!(catalog.of("two").is_empty());
    }
}
