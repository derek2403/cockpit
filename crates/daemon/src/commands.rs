//! Agent commands available in the current project. Only the server sees skill paths.
use crate::{
    routes::{Reply, bad_request, resolve},
    state::{Shared, lock},
};
use axum::{
    Json,
    extract::{Path, State},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Mutex};

type Commands = BTreeMap<String, String>;
#[derive(Default)]
pub struct Catalog(Mutex<BTreeMap<String, Commands>>);

fn valid(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with("__")
        && name.len() <= 150
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "-_:.".contains(c))
}

impl Catalog {
    pub fn remember(&self, folder: &str, names: Vec<String>, terminal: Vec<String>) {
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
        lock(&self.0).insert(folder.to_owned(), commands);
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
        "claude" => lock(&state.commands.0)
            .get(&folder)
            .cloned()
            .unwrap_or_default(),
        "codex" => {
            let client = state
                .codex
                .connect(&state)
                .await
                .map_err(|e| bad_request(&e))?;
            let data = client
                .call("skills/list", json!({"cwds":[cwd]}))
                .await
                .unwrap_or_default();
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
    for (name, label) in [
        ("btw", "Ask a side question"),
        ("clear", "Start a new chat with this agent"),
        ("compact", "Summarize this conversation"),
    ] {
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
    fn only_useful_commands_in_their_folder() {
        let cache = Catalog::default();
        cache.remember(
            "one",
            ["__secret", "a", "terminal", "exit", "pr:review"]
                .map(String::from)
                .to_vec(),
            vec!["terminal".into()],
        );
        assert_eq!(
            lock(&cache.0)["one"].keys().cloned().collect::<Vec<_>>(),
            ["a", "pr:review"]
        );
    }
}
