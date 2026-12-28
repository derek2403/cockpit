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
    max_subagents: Option<u32>,
    max_depth: Option<u32>,
) -> Result<(), ApiFailure> {
    validate_options(agent, options)?;
    if max_subagents.is_some_and(|n| !(1..=32).contains(&n))
        || max_depth.is_some_and(|n| !(1..=5).contains(&n))
    {
        return Err(bad_request("Use 1 to 32 subagents and a depth of 1 to 5"));
    }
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
        if role
            .preset
            .as_deref()
            .is_some_and(|preset| !["coding", "research", "review", "testing"].contains(&preset))
        {
            return Err(bad_request("Choose a supported role preset"));
        }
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

pub(super) fn validate_helper(helper: Option<&str>) -> Result<(), ApiFailure> {
    if helper.is_some_and(|v| !["reviewer", "advisor", "researcher"].contains(&v)) {
        return Err(bad_request("Choose reviewer, advisor, or researcher"));
    }
    Ok(())
}

pub(super) struct ClusterSetup {
    pub agent: Agent,
    pub options: RunOptions,
    pub roles: Vec<BrainRole>,
    pub helper: Option<String>,
    pub max_subagents: Option<u32>,
    pub max_depth: Option<u32>,
}

pub(super) async fn add(
    state: &Shared,
    task: &mut BrainTask,
    path: PathBuf,
    name: String,
    setup: ClusterSetup,
) -> Result<Uuid, ApiFailure> {
    let ClusterSetup {
        agent,
        options,
        mut roles,
        helper,
        max_subagents,
        max_depth,
    } = setup;
    let name = label(&name)?;
    validate(agent, &options, &mut roles, max_subagents, max_depth)?;
    validate_helper(helper.as_deref())?;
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
        folder: None,
        helper,
        max_subagents,
        max_depth,
        roles,
    });
    Ok(id)
}

/// What a member may do in its next turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Duty {
    Edits,
    /// It shares the checkout, so the user approves a plan before it edits.
    PlansFirst,
    PlansOnly,
}

impl Rooms {
    /// Called under session.starting. A prompt may override the cluster's
    /// default model or effort but may never grant the lead more access.
    pub(crate) fn configure_turn(
        &self,
        session: Uuid,
        options: &mut RunOptions,
        on_board: bool,
    ) -> Duty {
        let id = session.to_string();
        let tasks = lock(&self.current);
        let Some((index, member)) = tasks
            .iter()
            .flat_map(|t| t.members.iter().enumerate())
            .find(|(_, m)| m.session_id == id)
        else {
            return Duty::Edits;
        };
        let saved = &member.options;
        if options.model.is_none() {
            options.model.clone_from(&saved.model);
        }
        if options.effort.is_none() && options.model == saved.model {
            options.effort.clone_from(&saved.effort);
        }
        options.ask_first |= saved.ask_first;
        if saved.plan || member.helper.is_some() {
            Duty::PlansOnly
        } else if !on_board && member.folder.is_none() && index != 0 {
            // Approved cards hold the exclusive primary-checkout reservation.
            Duty::PlansFirst
        } else {
            Duty::Edits
        }
    }

    /// Check permissions and prepare the role files from the same snapshot.
    pub(crate) fn codex_member(&self, session: Uuid) -> Option<BrainMember> {
        let key = session.to_string();
        lock(&self.current)
            .iter()
            .flat_map(|task| &task.members)
            .find(|member| member.session_id == key && member.agent == Agent::Codex)
            .cloned()
    }

    /// Agent-specific Codex configuration for one member. Empty settings are
    /// omitted so the CLI keeps its own defaults.
    pub(crate) fn codex_agents(&self, member: &BrainMember) -> serde_json::Value {
        let session = &member.session_id;
        let mut config = serde_json::Map::new();
        if let Some(max) = member.max_subagents {
            config.insert("max_threads".into(), json!(max));
        }
        if let Some(depth) = member.max_depth {
            config.insert("max_depth".into(), json!(depth));
        }
        for (i, role) in member.roles.iter().enumerate() {
            let preset = role.preset.as_deref().unwrap_or("coding");
            let brief = match preset {
                "research" => "Research the question and cite evidence.",
                "review" => {
                    "Review correctness, regressions, and missing cases; report concrete findings first."
                }
                "testing" => {
                    "Focus on reproducible tests and failures; never claim unrun tests passed."
                }
                _ => "Implement the requested coding task.",
            };
            let permission = if role.may_edit {
                "You may edit where the inherited permissions allow it."
            } else {
                "Do not edit files; inspect and report only."
            };
            let mut developer_instructions = format!("{brief} {permission} {}", role.instructions);
            if let Some(effort) = &role.options.effort {
                let _ = write!(
                    developer_instructions,
                    " Use {effort} reasoning effort where supported."
                );
            }
            let path = self
                .path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(format!("codex-agent-{session}-{}.toml", i + 1));
            let mut role_toml = format!(
                "developer_instructions = {}\n",
                json!(developer_instructions)
            );
            if let Some(model) = &role.options.model {
                let _ = writeln!(role_toml, "model = {}", json!(model));
            }
            if let Some(effort) = &role.options.effort {
                let _ = writeln!(role_toml, "model_reasoning_effort = {}", json!(effort));
            }
            if !role.may_edit {
                role_toml.push_str("sandbox_mode = \"read-only\"\n");
            }
            if write_private(&path, role_toml.as_bytes()).is_err() {
                continue;
            }
            let mut value = serde_json::Map::new();
            value.insert(
                "description".into(),
                json!(format!("{}: {}", role.name, role.instructions)),
            );
            value.insert("config_file".into(), json!(path.to_string_lossy()));
            config.insert(role_id(i), json!(value));
        }
        json!(config)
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
            let preset = role.preset.as_deref().unwrap_or("coding");
            let brief = match preset {
                "research" => "Research the question and cite the evidence you found.",
                "review" => {
                    "Review for correctness, regressions, and missing cases; report concrete findings first."
                }
                "testing" => {
                    "Focus on relevant tests and reproducible failures; do not claim an unrun test passed."
                }
                _ => "Implement the requested coding task.",
            };
            let access = if role.may_edit {
                "You may edit files only within the permissions of this chat."
            } else {
                "Do not edit files. Inspect and report findings only."
            };
            let mut prompt = format!(
                "Your role is {}. {brief} {access} {}",
                role.name, role.instructions
            );
            if let Some(effort) = &role.options.effort {
                let _ = write!(prompt, " Use {effort} reasoning effort where supported.");
            }
            definitions[role_id(i)] = json!({
                "description":format!("{}: {}",role.name,role.instructions),
                "prompt":prompt,
                "model":role.options.model.as_deref().unwrap_or("inherit"),
                "tools":if role.may_edit {
                    vec!["Read", "Edit", "Write", "NotebookEdit", "Bash", "Grep", "Glob", "WebSearch", "WebFetch"]
                } else {
                    vec!["Read", "Grep", "Glob", "WebSearch", "WebFetch"]
                },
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
            let _ = write!(text, "- {} ({})", role_id(i), role.name);
            if let Some(model) = &role.options.model {
                let _ = write!(text, ", model {model}");
            }
            if let Some(effort) = &role.options.effort {
                let _ = write!(text, ", effort {effort}");
            }
            let _ = writeln!(
                text,
                " ({}; {}) : {}",
                role.preset.as_deref().unwrap_or("coding"),
                if role.may_edit {
                    "may edit where permissions allow"
                } else {
                    "read only"
                },
                role.instructions
            );
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_agent_config_uses_private_role_files_and_limits() {
        let dir = std::env::temp_dir().join(format!("cockpit-brain-roles-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let rooms = Rooms::load(&dir);
        let session = Uuid::new_v4();
        lock(&rooms.current).push(BrainTask {
            id: "task".into(),
            folder: "project".into(),
            title: "Task".into(),
            goal: "Goal".into(),
            done: false,
            done_at_ms: None,
            members: vec![BrainMember {
                session_id: session.to_string(),
                name: "Lead".into(),
                agent: Agent::Codex,
                options: RunOptions::default(),
                folder: None,
                helper: None,
                max_subagents: Some(4),
                max_depth: Some(2),
                roles: vec![BrainRole {
                    name: "Reviewer".into(),
                    instructions: "Inspect changes".into(),
                    preset: Some("review".into()),
                    may_edit: false,
                    options: RunOptions {
                        model: Some("test-model".into()),
                        effort: Some("high".into()),
                        ..Default::default()
                    },
                }],
            }],
        });
        let member = rooms.codex_member(session).unwrap();
        let config = rooms.codex_agents(&member);
        assert_eq!(config["max_threads"], 4);
        assert_eq!(config["max_depth"], 2);
        let path = config["cockpit-role-1"]["config_file"].as_str().unwrap();
        let content = std::fs::read_to_string(path).unwrap();
        assert!(content.contains("sandbox_mode = \"read-only\""));
        assert!(content.contains("model = \"test-model\""));
        assert!(content.contains("Review correctness"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
