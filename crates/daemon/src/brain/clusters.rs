//! A cluster is a normal member chat with defaults and optional delegation roles.
use std::{
    fmt::Write,
    path::{Path, PathBuf},
};

use protocol::{Agent, BrainMember, BrainRole, RunOptions};
use serde_json::json;
use uuid::Uuid;

use super::{
    ApiFailure, BrainTask, Rooms, Shared, bad_request, blocking, label, lock, routes, write_private,
};
use crate::options;

fn validate_options(agent: Agent, options: &RunOptions) -> Result<(), ApiFailure> {
    if agent == Agent::Claude {
        options::check(options).map_err(|e| bad_request(&e))?;
    } else if options
        .model
        .iter()
        .chain(&options.effort)
        .any(|s| s.trim().is_empty() || s.len() > 256 || s.contains(char::is_control))
    {
        // Codex confirms the selected lead model and effort against its
        // current catalog when starting the turn.
        return Err(bad_request("Choose a Codex model and effort from the list"));
    }
    Ok(())
}

pub(super) fn validate(
    agent: Agent,
    options: &RunOptions,
    roles: &mut [BrainRole],
) -> Result<(), ApiFailure> {
    validate_options(agent, options)?;
    if roles.len() > 8 {
        return Err(bad_request("Use at most 8 subagent roles per cluster"));
    }
    let mut names = std::collections::HashSet::new();
    for role in roles {
        role.name = role.name.split_whitespace().collect::<Vec<_>>().join(" ");
        if role.name.is_empty()
            || role.name.chars().count() > 60
            || !names.insert(role.name.to_lowercase())
        {
            return Err(bad_request(
                "Give each subagent role a unique name of 1 to 60 characters",
            ));
        }
        role.instructions = role.instructions.trim().to_owned();
        if role.instructions.chars().count() > 1000 {
            return Err(bad_request(
                "Use at most 1000 characters for each role’s instructions",
            ));
        }
        validate_options(agent, &role.options)?;
        if role.options.ask_first || role.options.plan || role.options.fast {
            return Err(bad_request(
                "Only model and effort are available for subagent roles",
            ));
        }
    }
    Ok(())
}

pub(super) async fn add(
    state: &Shared,
    task: &mut BrainTask,
    path: PathBuf,
    name: String,
    agent: Agent,
    options: RunOptions,
    mut roles: Vec<BrainRole>,
) -> Result<Uuid, ApiFailure> {
    let name = label(&name)?;
    validate(agent, &options, &mut roles)?;
    let shared = state.clone();
    if !blocking(move || shared.trust.is_trusted(&path)).await? {
        return Err(bad_request("Trust this folder before starting a chat"));
    }
    let id = routes::create_chat(state, &task.folder, agent).await?;
    task.members.push(BrainMember {
        session_id: id.to_string(),
        name,
        agent,
        options,
        roles,
    });
    Ok(id)
}

impl Rooms {
    /// Called under session.starting. A prompt may override the cluster's
    /// default model or effort but may never grant the lead more access.
    pub(crate) fn configure_turn(&self, session: Uuid, options: &mut RunOptions) -> bool {
        let id = session.to_string();
        let tasks = lock(&self.current);
        let Some((index, member)) = tasks
            .iter()
            .flat_map(|t| t.members.iter().enumerate())
            .find(|(_, m)| m.session_id == id)
        else {
            return false;
        };
        let saved = &member.options;
        if options.model.is_none() {
            options.model.clone_from(&saved.model);
        }
        if options.effort.is_none() && options.model == saved.model {
            options.effort.clone_from(&saved.effort);
        }
        options.ask_first |= saved.ask_first;
        index != 0 || saved.plan
    }

    /// Blocking. Keep role instructions off argv, where they would appear in ps.
    pub(crate) fn claude_roles(&self, id: Uuid, dir: &Path) -> Result<Option<RoleFile>, String> {
        let key = id.to_string();
        let roles = lock(&self.current)
            .iter()
            .flat_map(|t| &t.members)
            .find(|m| m.session_id == key && m.agent == Agent::Claude && !m.roles.is_empty())
            .map(|m| m.roles.clone());
        let Some(roles) = roles else { return Ok(None) };
        let mut definitions = json!({});
        for (i, role) in roles.iter().enumerate() {
            let mut prompt = format!("Your role is {}. {}", role.name, role.instructions);
            if let Some(effort) = &role.options.effort {
                let _ = write!(prompt, " Use {effort} reasoning effort where supported.");
            }
            definitions[role_id(i)] = json!({
                "description":format!("{}: {}",role.name,role.instructions),
                "prompt":prompt,
                "model":role.options.model.as_deref().unwrap_or("inherit"),
            });
        }
        let file = RoleFile(dir.join(format!("roles-{}.json", Uuid::new_v4())));
        write_private(&file.0, definitions.to_string().as_bytes())
            .map_err(|_| "Could not prepare subagent roles")?;
        Ok(Some(file))
    }
}

pub(crate) struct RoleFile(pub PathBuf);

impl Drop for RoleFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// Stable names that do not shadow the CLI's built-in agents and work with
// arbitrary user-facing role names.
fn role_id(i: usize) -> String {
    format!("cockpit-role-{}", i + 1)
}

/// The CLI decides whether and how to delegate. Claude also sees the role
/// definitions in --agents. Codex can use the preferences when calling its tools.
pub(crate) fn delegation(member: &BrainMember) -> String {
    if member.roles.is_empty() {
        return String::new();
    }
    let mut text =
        String::from("If delegating, prefer these subagents within your existing permissions:\n");
    for (i, role) in member.roles.iter().enumerate() {
        if member.agent == Agent::Claude {
            let _ = writeln!(text, "- {} ({})", role_id(i), role.name);
        } else {
            let _ = write!(text, "- {}", role.name);
            if let Some(model) = &role.options.model {
                let _ = write!(text, ", model {model}");
            }
            if let Some(effort) = &role.options.effort {
                let _ = write!(text, ", effort {effort}");
            }
            let _ = writeln!(text, ": {}", role.instructions);
        }
    }
    text
}
