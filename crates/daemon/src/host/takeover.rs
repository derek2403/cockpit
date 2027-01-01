//! The copy writer needs the same lock. Never keep it while asking the Mac
//! to send its final copy. Recheck everything under it before promotion.
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};

use axum::{Json, extract::State, http::StatusCode};
use protocol::HostKind;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

use super::{Locked, Phase, Role, lock_role, read_json, replace};
use crate::{
    config::{Config, scrubbed_env},
    peer,
    routes::{ApiFailure, Reply, blocking},
    safe_fs,
    state::{Web, now_ms, write_durable},
};

pub(crate) const COPY_LIMIT: Duration = Duration::from_secs(10 * 60);

pub(crate) async fn send_last(config: &Config) -> bool {
    let mut command = tokio::process::Command::new(config.home.join(".cockpit/standby/copy.sh"));
    for key in scrubbed_env() {
        command.env_remove(key);
    }
    command
        .arg("--last")
        .current_dir(&config.home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true);
    if matches!(tokio::time::timeout(COPY_LIMIT, command.status()).await, Ok(Ok(status)) if status.success())
    {
        true
    } else {
        tracing::error!("final standby copy failed or timed out");
        false
    }
}

struct Confirmation {
    token: String,
    copy: String,
    issued: Instant,
}

#[derive(Default)]
pub(crate) struct Gate(Mutex<Option<Confirmation>>);

#[derive(Deserialize, Default)]
pub(crate) struct Request {
    confirm: Option<String>,
}

fn refuse(message: &str) -> ApiFailure {
    ApiFailure(StatusCode::BAD_REQUEST, message.into())
}

pub(crate) async fn start(State(state): State<Web>, body: Option<Json<Request>>) -> Reply<Value> {
    // A browser may close while the final copy is in flight. Finish the
    // handover even if its HTTP response no longer has a reader.
    state
        .tasks
        .spawn(take_over(state.clone(), body))
        .await
        .map_err(|_| crate::routes::internal())?
}

async fn take_over(state: Web, body: Option<Json<Request>>) -> Reply<Value> {
    let config = &state.config;
    if !config.take_over {
        return Err(refuse("Take over is switched off."));
    }
    if config.host != HostKind::Server
        || state.active() != HostKind::Mac
        || config.role_file.is_none()
        || state
            .role
            .as_ref()
            .is_some_and(|r| r.phase != Phase::Active)
    {
        return Err(refuse("Only the standby server can take over."));
    }
    let peer = config
        .peer
        .as_ref()
        .ok_or_else(|| refuse("Pair the server with the Mac first."))?;
    let mut gate = state
        .takeover
        .0
        .try_lock()
        .map_err(|_| refuse("Take over is already in progress."))?;
    let shared = state.clone();
    let initial = blocking(move || inspect(&shared).map(|(_, copy)| copy)).await??;
    let parent = state.role.as_ref().map(|r| r.switch.clone());
    let mut earlier = state
        .role
        .as_ref()
        .map(|r| r.earlier.clone())
        .unwrap_or_default();
    earlier.extend(parent.iter().cloned());
    // The Mac may have recorded this switch although its answer was lost. A
    // second switch beside it would look like a split, so use the same again.
    let pending = config
        .role_file
        .as_ref()
        .unwrap()
        .with_file_name("takeover.json");
    let asked = read_json::<Role>(&pending)
        .ok()
        .flatten()
        .filter(|r| r.parent == parent && r.earlier == earlier);
    let mut next = Role {
        active: HostKind::Server,
        switch: asked.map_or_else(|| Uuid::new_v4().to_string(), |r| r.switch),
        parent,
        earlier,
        base: Some(initial.id.clone()),
        at_ms: now_ms(),
        phase: Phase::Active,
        split_with: None,
    };
    write_durable(&pending, &serde_json::to_vec(&next).unwrap())
        .map_err(|_| refuse("Cannot save the server role."))?;
    let online = peer::ask_mac(&state, peer, &next).await?;
    if !online {
        let confirm = body.and_then(|Json(req)| req.confirm);
        if !gate.take().is_some_and(|c| {
            confirm.as_ref() == Some(&c.token)
                && c.copy == initial.id
                && c.issued.elapsed() < Duration::from_secs(120)
        }) {
            let token = Uuid::new_v4().to_string();
            let response = json!({"confirm": token, "warning":initial.warning});
            *gate = Some(Confirmation {
                token,
                copy: initial.id,
                issued: Instant::now(),
            });
            return Ok(Json(response));
        }
    }
    *gate = None;
    let state = state.clone();
    blocking(move || {
        let (_lock, copy) = inspect(&state)?;
        if online && copy.id == initial.id {
            return Err(refuse("The final copy has not arrived."));
        }
        if !online && copy.id != initial.id {
            return Err(refuse("The copy changed. Review it and try again."));
        }
        let mut tails = Vec::new();
        let mut logs = vec![
            state.config.home.join(".claude/projects"),
            state.config.home.join(".codex/sessions"),
        ];
        if state.config.claude_dir_is_custom {
            logs.push(state.config.projects_dir());
        }
        for dir in logs {
            find_tails(&dir, &mut tails).map_err(|_| refuse("Cannot check the chat logs."))?;
        }
        for (file, len) in tails {
            file.set_len(len)
                .and_then(|()| file.sync_all())
                .map_err(|_| refuse("Cannot trim a partial chat log."))?;
        }
        // Home comes from this copy, which a later return compares with.
        let home = state
            .config
            .role_file
            .as_ref()
            .unwrap()
            .with_file_name("home.json");
        let mut note = read_json::<Value>(&home)
            .ok()
            .flatten()
            .ok_or_else(|| refuse("Cannot read the copy."))?;
        if note["copy"] != copy.id {
            note["copy"] = json!(copy.id);
            write_durable(&home, &serde_json::to_vec(&note).unwrap())
                .map_err(|_| refuse("Cannot save the copy."))?;
        }
        next.base = Some(copy.id);
        next.at_ms = now_ms();
        replace(state.config.role_file.as_ref().unwrap(), &next)
            .map_err(|_| refuse("Cannot save the server role."))?;
        state.retire();
        Ok(Json(json!({"active":"server","warning":copy.warning})))
    })
    .await?
}

struct CopyInfo {
    id: String,
    warning: Option<String>,
}

fn inspect(state: &Web) -> Result<(Locked, CopyInfo), ApiFailure> {
    let path = state.config.role_file.as_ref().unwrap();
    let lock = lock_role(path, true, true)
        .map_err(|_| refuse("Cannot lock the copy. Wait for copying to finish and try again."))?;
    if lock.role != state.role || state.shutdown.is_cancelled() {
        return Err(refuse("The role changed. Check both hosts."));
    }
    // After a return home is as its final copy has it, not the one it began with.
    let last = read_json::<Final>(&path.with_file_name("final.json"))
        .ok()
        .flatten();
    let incomplete = || refuse("The last copy is incomplete. Wait for a complete copy.");
    let home = read_json::<Value>(&path.with_file_name("home.json"))
        .map_err(|_| incomplete())?
        .ok_or_else(incomplete)?;
    let id = home["copy"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(incomplete)?;
    let status = read_json::<Value>(&path.with_file_name("status.json"))
        .map_err(|_| incomplete())?
        .unwrap_or_default();
    if home["state"] != "complete"
        || (!home["problems"].is_null() && !home["problems"].as_array().is_some_and(Vec::is_empty))
        || home["home"]
            .as_str()
            .is_some_and(|p| Path::new(p) != state.config.home)
        || (!status["copy"].is_null()
            && status["copy"] != id
            && !last
                .as_ref()
                .is_some_and(|l| l.copy == id && status["copy"] == l.base))
        || status["parts"].as_object().is_some_and(|parts| {
            parts
                .iter()
                .filter(|(name, _)| matches!(name.as_str(), "claude" | "codex" | "cockpit"))
                .any(|(_, part)| part["ok"] == false && part["copy"].is_null())
        })
    {
        return Err(incomplete());
    }
    validate_state(&crate::config::canonical_prefix(&state.config.state_dir))?;
    let warning = warning(&home, &status);
    if let Some(note) = &warning {
        tracing::warn!("{note}");
    }
    let parent = state.role.as_ref().and_then(|r| r.parent.as_ref());
    let id = last
        .filter(|l| Some(&l.switch) == parent && l.base == id)
        .map_or_else(|| id.to_owned(), |l| l.copy);
    Ok((lock, CopyInfo { id, warning }))
}

/// Written by engine.py when it keeps the final copy of a return.
#[derive(Deserialize)]
struct Final {
    switch: String,
    base: String,
    copy: String,
}

pub(super) fn warning(home: &Value, status: &Value) -> Option<String> {
    let mut old = vec![];
    let mut missing = vec![];
    for (name, part) in status["parts"].as_object().into_iter().flatten() {
        if part["ok"] == false {
            match part["good_at"].as_str() {
                Some(at) => old.push(format!("{name} (from {at})")),
                None => missing.push(name.as_str()),
            }
        }
    }
    let mut notes: Vec<String> = version_warning(home, status)
        .map(Into::into)
        .into_iter()
        .collect();
    if !old.is_empty() {
        notes.push(format!("Older than the last copy: {}.", old.join(", ")));
    }
    if !missing.is_empty() {
        notes.push(format!("Never copied whole: {}.", missing.join(", ")));
    }
    (!notes.is_empty()).then(|| notes.join(" "))
}

fn version_warning(home: &Value, status: &Value) -> Option<&'static str> {
    let installed = std::env::current_exe().ok().and_then(|exe| {
        read_json::<Value>(&exe.with_file_name("versions.json"))
            .ok()
            .flatten()
    });
    let versions = installed.as_ref().unwrap_or(&status["checks"]["versions"]);
    let mismatch = ["commit", "claude", "codex"]
        .iter()
        .any(|&k| !versions[k].is_null() && versions[k] != home[k]);
    mismatch.then_some("The server versions differ from the copy. The saved state is readable.")
}

// Ordinary startup can set unreadable files aside. A takeover must instead
// reject the copy before opening any store or changing a single log.
fn validate_state(dir: &Path) -> Result<(), ApiFailure> {
    use crate::{
        active_runs, brain, changes, devices, flags, library, opened, previews, push, run,
        schedule, sessions, trust, wake,
    };
    let failed = || refuse("Cannot read the cockpit state folder.");
    for entry in fs::read_dir(dir).map_err(|_| failed())? {
        let path = entry.map_err(|_| failed())?.path();
        if path.ends_with("checkpoints") {
            if !path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                return Err(failed());
            }
            for file in fs::read_dir(&path).map_err(|_| failed())? {
                let file = file.map_err(|_| failed())?.path();
                if file.extension().is_some_and(|s| s == "json")
                    && !reads::<changes::rewind::Snapshot>(&file)
                {
                    return Err(refuse("Cannot read a saved checkpoint."));
                }
            }
            continue;
        }
        if path.extension().is_none_or(|s| s != "json") {
            continue;
        }
        let name = path.file_name().unwrap().to_str().ok_or_else(failed)?;
        let valid = match name {
            "active-runs.json" => reads::<Vec<active_runs::Record>>(&path),
            "brain.json" => reads::<Vec<protocol::BrainTask>>(&path),
            "brain-board.json" => reads::<HashMap<String, brain::board::Project>>(&path),
            "brain-usage.json" => reads::<brain::usage::Saved>(&path),
            "planning.json" => reads::<brain::planning::Ledger>(&path),
            "chat-marks.json" => reads::<library::Saved>(&path),
            "chats.json" => reads::<HashMap<String, sessions::Chat>>(&path),
            "claude-commands.json" => reads::<HashMap<String, HashMap<String, String>>>(&path),
            "claude-inventory.json" => reads::<HashMap<String, protocol::AgentInventory>>(&path),
            "flags.json" => reads::<HashMap<String, flags::Raised>>(&path),
            "folders.json" => reads::<opened::Known>(&path),
            "jobs.json" => reads::<schedule::Saved>(&path),
            "journal.json" => reads::<crate::journal::Saved>(&path),
            "prompts.json" => reads::<protocol::Prompts>(&path),
            "run.json" => reads::<HashMap<String, run::Project>>(&path),
            "trusted.json" => reads::<trust::Confirmed>(&path),
            "windows.json" => reads::<HashMap<String, u64>>(&path),
            "worktrees.json" => reads::<Vec<changes::worktrees::Tree>>(&path),
            "awake.json" => reads::<protocol::KeepAwake>(&path),
            "devices.json" => reads::<devices::Stored>(&path),
            "previews.json" => reads::<previews::Saved>(&path),
            "push.json" => reads::<push::Stored>(&path),
            "push-key.json" => reads::<String>(&path),
            crate::storage::FILE => reads::<crate::storage::Told>(&path),
            super::alert::FILE => reads::<super::alert::Saved>(&path),
            "usage.json" => reads::<protocol::UsageSnapshot>(&path),
            "wake.json" => reads::<wake::Saved>(&path),
            // Short-lived CLI files are not state stores.
            n if n.starts_with("brain-mcp-") || n.starts_with("roles-") => reads::<Value>(&path),
            _ => false,
        };
        if !valid {
            return Err(refuse(&format!(
                "This version cannot read {name}. Take over stopped."
            )));
        }
    }
    Ok(())
}

fn reads<T: serde::de::DeserializeOwned>(path: &Path) -> bool {
    safe_fs::open(path).is_ok_and(|file| {
        file.metadata().is_ok_and(|m| m.is_file())
            && serde_json::from_reader::<_, T>(io::BufReader::new(file)).is_ok()
    })
}

fn find_tails(dir: &Path, tails: &mut Vec<(File, u64)>) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            find_tails(&path, tails)?;
        } else if kind.is_file() && path.extension().is_some_and(|e| e == "jsonl") {
            let mut file = safe_fs::open(&path)?;
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let len = complete(&mut file, meta.len())?;
            if len < meta.len() {
                let writer = safe_fs::open_for_trim(&path)?;
                let current = writer.metadata()?;
                if current.nlink() != 1
                    || current.ino() != meta.ino()
                    || current.dev() != meta.dev()
                    || current.len() != meta.len()
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                tails.push((writer, len));
            }
        }
    }
    Ok(())
}

fn complete(file: &mut File, mut end: u64) -> io::Result<u64> {
    let mut buf = [0; 8192];
    while end > 0 {
        let start = end.saturating_sub(buf.len() as u64);
        let bytes = &mut buf[..(end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(bytes)?;
        if let Some(i) = bytes.iter().rposition(|&b| b == b'\n') {
            return Ok(start + i as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_files_that_a_host_keeps_for_itself_do_not_stop_a_take_over() {
        let dir = tempfile::tempdir().unwrap();
        // The opener follows no link, and the temporary folder of macOS is behind one.
        let state = &dir.path().canonicalize().unwrap();
        fs::write(state.join(crate::storage::FILE), r#"{"low":true}"#).unwrap();
        fs::write(state.join(super::super::alert::FILE), r#"{"on":true}"#).unwrap();
        fs::write(state.join("journal.json"), "{}").unwrap();
        fs::create_dir(state.join("source.git-hooks")).unwrap();
        let said = |r: Result<(), ApiFailure>| r.map_err(|e| e.1);
        assert_eq!(said(validate_state(state)), Ok(()));
        fs::write(state.join("unheard-of.json"), "{}").unwrap();
        assert!(said(validate_state(state)).is_err());
    }
}
