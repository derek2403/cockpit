//! The browser gets names and status labels only. Never return MCP configuration,
//! raw errors, hook bodies or plugin paths.
use crate::{
    commands, files,
    routes::{ApiFailure, Reply, bad_request, resolve},
    runner,
    state::{Shared, lock, read_private, write_private},
};
use axum::{
    Json,
    extract::{Path, Query, State},
};
use protocol::{
    Agent, AgentInventory, AgentItem, AgentItemKind, EditInstructions, ProjectAgents,
    SwitchAgentItem,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path as FsPath, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

type Known = HashMap<String, AgentInventory>;

/// What Claude reported at the start of its last run in each folder. It is kept on
/// disk, so that a restart of the daemon does not empty the page.
pub struct Claude(Arc<Store>);

struct Store {
    path: PathBuf,
    known: Mutex<Known>,
    writer: Mutex<()>,
}

impl Claude {
    pub fn load(dir: &FsPath) -> Self {
        let path = dir.join("claude-inventory.json");
        Self(Arc::new(Store {
            known: Mutex::new(read_private(&path)),
            path,
            writer: Mutex::new(()),
        }))
    }

    pub fn remember(&self, folder: &str, info: AgentInventory) {
        let old = lock(&self.0.known).insert(folder.to_owned(), info.clone());
        if old.as_ref() == Some(&info) {
            return;
        }
        let store = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let _writer = lock(&store.writer);
            let known = serde_json::to_vec(&*lock(&store.known));
            if let Ok(bytes) = known
                && let Err(e) = write_private(&store.path, &bytes)
            {
                tracing::warn!("could not save claude-inventory.json: {e}");
            }
        });
    }
}

/// Text from an agent or a plugin, for one line of the page.
fn brief(text: &Value) -> String {
    let line = text.as_str().unwrap_or_default();
    line.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(240)
        .collect()
}

fn first(texts: [&Value; 3]) -> String {
    let texts = texts.into_iter().map(brief);
    texts
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

fn plain(name: &str) -> AgentItem {
    AgentItem {
        id: name.into(),
        name: name.into(),
        ..Default::default()
    }
}

fn entries(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

pub fn init(raw: &[u8]) -> Option<AgentInventory> {
    let line: Value = serde_json::from_slice(raw).ok()?;
    if !["skills", "plugins", "mcp_servers"]
        .iter()
        .any(|key| line[key].is_array())
    {
        return None;
    }
    let mut info = AgentInventory::default();
    for item in entries(&line["skills"]) {
        if let Some(name) = item.as_str().or_else(|| item["name"].as_str()) {
            info.skills.push(plain(name))
        }
    }
    for item in entries(&line["plugins"]) {
        if let Some(name) = item["name"].as_str() {
            info.plugins.push(plain(name))
        }
    }
    for item in entries(&line["mcp_servers"]) {
        if let Some(name) = item["name"].as_str() {
            let state = match status(&item["status"], &Value::Null, false) {
                // They go on connecting after this report.
                "Starting" => "Connects with a chat",
                state => state,
            };
            info.servers.insert(name.into(), state.into());
        }
    }
    Some(info)
}

fn status(runtime: &Value, auth: &Value, error: bool) -> &'static str {
    match runtime.as_str().unwrap_or_default() {
        "disabled" => "Disabled",
        "authenticationRequired" | "needs-auth" | "needs_auth" => "Sign in required",
        _ if auth == "notLoggedIn" => "Sign in required",
        "failed" => "Failed",
        _ if error => "Failed to list tools",
        "connected" => "Connected",
        "pending" | "starting" => "Starting",
        "notStarted" => "Not started",
        "cancelled" => "Cancelled",
        _ if auth == "oAuth" || auth == "bearerToken" => "Signed in",
        _ => "Status unavailable",
    }
}

fn codex_plugins(data: &Value) -> impl Iterator<Item = AgentItem> {
    entries(&data["marketplaces"])
        .flat_map(|market| entries(&market["plugins"]))
        .filter(|plugin| plugin["installed"] == true)
        .filter_map(|plugin| {
            let name = plugin["name"].as_str()?;
            let about = &plugin["interface"];
            Some(AgentItem {
                id: plugin["id"].as_str().unwrap_or(name).into(),
                name: first([&about["displayName"], &plugin["name"], &Value::Null]),
                about: first([&about["shortDescription"], &Value::Null, &Value::Null]),
                on: plugin["id"].as_str().and(plugin["enabled"].as_bool()),
            })
        })
}

/// The answer of a subcommand of the CLI. It asks no model.
async fn claude_plugin(state: &Shared, cwd: &FsPath, args: &[&str]) -> Option<Value> {
    let mut command = runner::claude_cli(&state.config, cwd);
    command
        .arg("plugin")
        .args(args)
        .arg("--json")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let done = tokio::time::timeout(Duration::from_secs(15), command.output());
    let done = done.await.ok()?.ok()?;
    if !done.status.success() {
        return None;
    }
    serde_json::from_slice(&done.stdout).ok()
}

/// Each plugin, and the settings it is switched in.
fn claude_plugins(data: &Value) -> Vec<(AgentItem, &str)> {
    let mut found: Vec<(AgentItem, &str)> = Vec::new();
    for plugin in entries(data) {
        let Some(id) = plugin["id"].as_str() else {
            continue;
        };
        if found.iter().any(|(item, _)| item.id == id) {
            continue;
        }
        let scope = plugin["scope"].as_str().unwrap_or_default();
        let can_switch = matches!(scope, "user" | "project" | "local");
        let name = Value::from(id.split('@').next().unwrap_or(id));
        let item = AgentItem {
            id: id.into(),
            name: first([&plugin["displayName"], &name, &Value::Null]),
            about: first([&plugin["summary"], &plugin["description"], &Value::Null]),
            on: plugin["enabled"].as_bool().filter(|_| can_switch),
        };
        found.push((item, scope));
    }
    found
}

async fn codex(state: &Shared, cwd: &FsPath, thread: Option<String>) -> AgentInventory {
    let mut info = AgentInventory::default();
    let Ok(client) = state.codex.connect(state).await else {
        info.notes.push("Codex is unavailable.".into());
        return info;
    };
    let cwds = json!({"cwds":[cwd]});
    let (skills, plugins, hooks) = tokio::join!(
        client.call("skills/list", cwds.clone()),
        client.call("plugin/installed", cwds.clone()),
        client.call("hooks/list", cwds)
    );
    if let Ok(data) = skills {
        info.skills
            .extend(commands::all_skills(&data).map(|s| AgentItem {
                about: first([
                    &s["interface"]["shortDescription"],
                    &s["shortDescription"],
                    &s["description"],
                ]),
                on: s["enabled"].as_bool(),
                ..plain(s["name"].as_str().unwrap_or_default())
            }));
    } else {
        info.notes.push("Could not list Codex skills.".into())
    }
    if let Ok(data) = plugins {
        info.plugins.extend(codex_plugins(&data));
    } else {
        info.notes.push("Could not list Codex plugins.".into())
    }
    if let Ok(data) = hooks {
        for hook in entries(&data["data"]).flat_map(|row| entries(&row["hooks"])) {
            if let Some(name) = hook["eventName"].as_str() {
                let source = hook["source"].as_str().unwrap_or("unknown");
                let state = if hook["enabled"] == false {
                    " · disabled"
                } else {
                    ""
                };
                info.hooks.push(format!("{name} · {source}{state}"));
            }
        }
    } else {
        info.notes.push("Could not list Codex hooks.".into())
    }
    let mut cursor = Value::Null;
    let mut thread = thread;
    loop {
        let params = json!({"cursor":cursor,"threadId":thread,"detail":"full"});
        let Ok(data) = client.call("mcpServerStatus/list", params).await else {
            if thread.take().is_some() {
                continue;
            }
            info.notes.push("Could not list Codex MCP servers.".into());
            break;
        };
        for item in entries(&data["data"]) {
            if let Some(name) = item["name"].as_str() {
                let state = status(
                    &item["runtimeStatus"],
                    &item["authStatus"],
                    !item["toolsError"].is_null(),
                );
                info.servers.insert(name.into(), state.into());
            }
        }
        let next = &data["nextCursor"];
        if !next.is_string() || next == &cursor {
            break;
        }
        cursor = next.clone();
    }
    info
}

const LIMIT: usize = 128 * 1024;
fn read(path: &FsPath) -> io::Result<Option<String>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > LIMIT as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut content = String::new();
    file.take((LIMIT + 1) as u64).read_to_string(&mut content)?;
    if content.contains('\0') || content.len() > LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(content))
}

fn instructions(info: &mut AgentInventory, path: &FsPath) {
    match read(path) {
        Ok(text) => info.instructions = Some(text.unwrap_or_default()),
        Err(_) => info
            .notes
            .push("Instructions unavailable. Use a regular UTF-8 file up to 128 KiB.".into()),
    }
}

fn hooks(info: &mut AgentInventory, dir: &FsPath, source: &str, file: &str) {
    if let Ok(Some(text)) = read(&dir.join(file))
        && let Ok(settings) = serde_json::from_str::<Value>(&text)
        && let Some(hooks) = settings["hooks"].as_object()
    {
        for name in hooks.keys() {
            info.hooks.push(format!("{name} · {source}"))
        }
    }
}

async fn trusted(state: &Shared, folder: &str) -> Result<PathBuf, ApiFailure> {
    let cwd = resolve(state, folder).await?;
    if !state.trust.is_trusted(&cwd) {
        return Err(bad_request("Trust this folder first"));
    }
    files::project_area(state, &cwd)?;
    Ok(cwd)
}

#[derive(Deserialize)]
pub struct Current {
    session: Option<String>,
}

pub async fn get(
    State(state): State<Shared>,
    Path(folder): Path<String>,
    Query(current): Query<Current>,
) -> Reply<ProjectAgents> {
    let cwd = trusted(&state, &folder).await?;
    let mut claude = lock(&state.inventory.0.known)
        .get(&folder)
        .cloned()
        .unwrap_or_default();
    hooks(
        &mut claude,
        &state.config.claude_dir,
        "user",
        "settings.json",
    );
    hooks(
        &mut claude,
        &cwd.join(".claude"),
        "project",
        "settings.json",
    );
    hooks(
        &mut claude,
        &cwd.join(".claude"),
        "local",
        "settings.local.json",
    );
    instructions(&mut claude, &cwd.join("CLAUDE.md"));
    let thread = current
        .session
        .and_then(|id| Uuid::parse_str(&id).ok())
        .and_then(|id| state.chats.get(id))
        .filter(|chat| chat.agent == Agent::Codex && chat.folder == folder)
        .and_then(|chat| chat.thread);
    let of_codex = async {
        state.config.codex_bin.as_ref()?;
        let mut info = codex(&state, &cwd, thread).await;
        instructions(&mut info, &cwd.join("AGENTS.md"));
        Some(info)
    };
    let (plugins, codex) = tokio::join!(claude_plugin(&state, &cwd, &["list"]), of_codex);
    if let Some(plugins) = plugins {
        let plugins = claude_plugins(&plugins).into_iter();
        claude.plugins = plugins.map(|(item, _)| item).collect();
    }
    Ok(Json(ProjectAgents { claude, codex }))
}

/// Switches one thing that the agent itself lists, and asks the agent again: only
/// what it then says counts.
async fn switched(state: &Shared, cwd: &FsPath, wanted: &SwitchAgentItem) -> Option<bool> {
    let on = wanted.on;
    if wanted.agent == Agent::Claude {
        if wanted.kind != AgentItemKind::Plugin {
            return None;
        }
        let find = |data: &Value| {
            let mut list = claude_plugins(data).into_iter();
            let (item, scope) = list.find(|(item, _)| item.id == wanted.id)?;
            Some((item.on?, scope.to_owned()))
        };
        let (_, scope) = find(&claude_plugin(state, cwd, &["list"]).await?)?;
        let verb = if on { "enable" } else { "disable" };
        claude_plugin(state, cwd, &[verb, &wanted.id, "--scope", &scope]).await?;
        return Some(find(&claude_plugin(state, cwd, &["list"]).await?)?.0 == on);
    }
    let client = state.codex.connect(state).await.ok()?;
    let cwds = json!({"cwds":[cwd]});
    if wanted.kind == AgentItemKind::Skill {
        let listed = client.call("skills/list", cwds).await.ok()?;
        let skill = commands::all_skills(&listed).find(|s| s["name"] == wanted.id.as_str())?;
        let change = json!({"path":skill["path"],"enabled":on});
        let now = client.call("skills/config/write", change).await.ok()?;
        return Some(now["effectiveEnabled"] == on);
    }
    let find = |data: &Value| {
        let mut list = codex_plugins(data);
        list.find(|item| item.id == wanted.id)?.on
    };
    find(&client.call("plugin/installed", cwds.clone()).await.ok()?)?;
    if wanted.id.contains(['"', '\\']) {
        return None;
    }
    let change = json!({
        "keyPath": format!("plugins.\"{}\"", wanted.id),
        "value": {"enabled":on},
        "mergeStrategy": "upsert",
    });
    client.call("config/value/write", change).await.ok()?;
    Some(find(&client.call("plugin/installed", cwds).await.ok()?)? == on)
}

pub async fn switch(
    State(state): State<Shared>,
    Path(folder): Path<String>,
    Json(wanted): Json<SwitchAgentItem>,
) -> Reply<()> {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let cwd = trusted(&state, &folder).await?;
    let _one = ONE.lock().await;
    match switched(&state, &cwd, &wanted).await {
        Some(true) => Ok(Json(())),
        Some(false) => Err(bad_request("Other settings on the Mac keep this as it is")),
        None => Err(bad_request("This could not be switched")),
    }
}

// Serialize saves from multiple devices and catch stale edits before replacing the file.
static SAVE: Mutex<()> = Mutex::new(());
fn replace(path: &FsPath, edit: &EditInstructions) -> Result<(), ApiFailure> {
    if edit.text.len() > LIMIT || edit.text.contains('\0') {
        return Err(bad_request("Use plain text up to 128 KiB"));
    }
    let _guard = lock(&SAVE);
    let failed = |_: io::Error| bad_request("Could not save these instructions safely");
    let temporary = path.with_file_name(format!(".instructions-{}", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW_ANY)
        .open(&temporary)
        .map_err(failed)?;
    let prepared = file.metadata().map_err(failed)?;
    let is_prepared = |path: &FsPath| {
        fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.dev() == prepared.dev() && meta.ino() == prepared.ino() && meta.nlink() == 1
        })
    };
    let result = (|| {
        file.write_all(edit.text.as_bytes()).map_err(failed)?;
        file.sync_all().map_err(failed)?;
        let present = read(path).map_err(failed)?;
        if present.as_deref().unwrap_or_default() != edit.original {
            return Err(bad_request(
                "The instructions changed. Copy your edits and reopen Agent settings.",
            ));
        }
        if present.is_some() {
            let mode = fs::symlink_metadata(path).map_err(failed)?.mode() & 0o777;
            file.set_permissions(fs::Permissions::from_mode(mode))
                .map_err(failed)?;
            if !is_prepared(&temporary) {
                return Err(bad_request("The temporary file changed"));
            }
            files::swap(&temporary, path).map_err(failed)?;
            // An outside editor can race the compare. Check the exchanged
            // version before removing it. Never discard an intervening edit.
            if read(&temporary).ok().flatten().as_deref() != Some(edit.original.as_str()) {
                if is_prepared(path) && files::swap(&temporary, path).is_ok() {
                    return Err(bad_request(
                        "The instructions changed while saving. Reopen Agent settings.",
                    ));
                }
                return Err(bad_request(&format!(
                    "Another edit was preserved in {}. Check both files.",
                    temporary.file_name().unwrap().to_string_lossy()
                )));
            }
            fs::remove_file(&temporary).map_err(failed)
        } else {
            if !is_prepared(&temporary) {
                return Err(bad_request("The temporary file changed"));
            }
            files::move_to(&temporary, path).map_err(failed)
        }
    })();
    if result.is_err() && is_prepared(&temporary) {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub async fn save(
    State(state): State<Shared>,
    Path(folder): Path<String>,
    Json(edit): Json<EditInstructions>,
) -> Reply<()> {
    let cwd = trusted(&state, &folder).await?;
    let path = cwd.join(match edit.agent {
        Agent::Claude => "CLAUDE.md",
        Agent::Codex => "AGENTS.md",
    });
    tokio::task::spawn_blocking(move || replace(&path, &edit))
        .await
        .map_err(|_| bad_request("Could not save instructions"))??;
    Ok(Json(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_preserve_concurrent_edits_and_refuse_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("AGENTS.md");
        fs::write(&path, "start").unwrap();
        let write = |text: &str| {
            replace(
                &path,
                &EditInstructions {
                    agent: Agent::Codex,
                    original: "start".into(),
                    text: text.into(),
                },
            )
        };
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| write("first"));
            let b = scope.spawn(|| write("second"));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_ne!(a.is_ok(), b.is_ok());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            if a.is_ok() { "first" } else { "second" }
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::hard_link(&path, root.join("other")).unwrap();
        assert!(read(&path).is_err());
        assert!(write("third").is_err());
        fs::create_dir(root.join("nested")).unwrap();
        std::os::unix::fs::symlink(&root, root.join("nested/alias")).unwrap();
        let link = root.join("nested/alias/CLAUDE.md");
        assert!(read(&link).is_err());
        assert!(
            replace(
                &link,
                &EditInstructions {
                    agent: Agent::Claude,
                    original: String::new(),
                    text: "unsafe".into()
                }
            )
            .is_err()
        );
        assert!(!root.join("CLAUDE.md").exists());
    }
}
