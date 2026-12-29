//! The Mac coordinates while it has only WebState. Never hold a role lock
//! across SSH or HTTP. The server must durably yield before the Mac starts.
mod conflict;
mod data;
mod install;
mod review;
use review::Item;
pub(crate) use review::{export, results};

use super::{Phase, Role, read_json};
use crate::{
    config::scrubbed_env,
    peer,
    routes::{ApiFailure, Reply, blocking, internal},
    standby::compare::{self, Part, Sides},
    state::{Web, lock, now_ms, write_durable},
};
use axum::{Json, extract::State, http::StatusCode};
use protocol::HostKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::{Duration, Instant},
};
use uuid::Uuid;

fn refuse(message: impl Into<String>) -> ApiFailure {
    ApiFailure(StatusCode::CONFLICT, message.into())
}
fn failed(e: io::Error) -> ApiFailure {
    refuse(format!("Return paused. {e}"))
}

#[derive(Default)]
pub(crate) struct Gate {
    running: tokio::sync::Mutex<()>,
    request: Mutex<Option<(String, Instant)>>,
    seen: Mutex<Option<String>>,
    error: Mutex<Option<String>>,
}
impl Gate {
    pub fn request(&self) -> Option<String> {
        lock(&self.request)
            .as_ref()
            .filter(|(_, at)| at.elapsed() < Duration::from_secs(30))
            .map(|(id, _)| id.clone())
    }
}

#[derive(Serialize, Deserialize)]
struct Journal {
    returning: Role,
    copy: Option<String>,
    finished: Vec<Part>,
    backups: Vec<install::Exchange>,
    incoming: Option<PathBuf>,
    pending: Option<(Part, Vec<install::Exchange>)>,
    conflicts: Vec<Part>,
    /// Finished by putting the server's version beside the Mac's.
    #[serde(default)]
    separate: Vec<Part>,
    /// What earlier returns finished before Continue here, and their copy.
    #[serde(default)]
    installed: Vec<(Part, PathBuf)>,
    #[serde(default)]
    results: review::Report,
    #[serde(default)]
    notices: std::collections::BTreeSet<String>,
    activate: Option<Role>,
    confirmed: bool,
}

fn journal(state: &Web) -> PathBuf {
    state
        .config
        .role_file
        .as_ref()
        .unwrap()
        .with_file_name("return.json")
}
impl Journal {
    fn save(&self, state: &Web) -> Result<(), ApiFailure> {
        write_durable(
            &journal(state),
            &serde_json::to_vec(self).map_err(|_| internal())?,
        )
        .map_err(failed)
    }
    /// Where each part stands for the next return if this one is given up.
    fn installed(mut self, home: &Path) -> Vec<(Part, PathBuf)> {
        if let Some((part, changes)) = self.pending
            && changes.iter().all(|c| c.applied(home))
        {
            self.finished.push(part);
        }
        let mut all = self.installed;
        if let Some(copy) = self.incoming.map(|folder| folder.join("final")) {
            all.retain(|(part, _)| !self.finished.contains(part));
            all.extend(self.finished.into_iter().map(|part| (part, copy.clone())));
        }
        all
    }
    fn current(&self, role: &Role) -> bool {
        self.returning.parent.as_ref() == Some(&role.switch)
            || self.returning.switch == role.switch
            || self.activate.as_ref() == Some(role)
    }
}

pub(super) async fn describe(state: &Web, info: &mut Value) -> Result<(), ApiFailure> {
    let Some(role) = &state.role else {
        return Ok(());
    };
    if state.split() {
        return Ok(());
    }
    let mut status = json!({"busy":state.returning.running.try_lock().is_err(),
        "error":*lock(&state.returning.error),"server":state.config.host==HostKind::Server});
    if state.config.host == HostKind::Mac {
        let path = journal(state);
        if let Some(j) = blocking(move || read_json::<Journal>(&path))
            .await?
            .map_err(failed)?
            && j.current(role)
            && !j.confirmed
        {
            status["confirm"] = json!(j.activate.as_ref() == Some(role));
            status["finished"] = json!(j.finished.len());
            status["conflicts"] = json!(
                j.conflicts
                    .iter()
                    .filter(|part| !j.finished.contains(part))
                    .map(install::label)
                    .chain(j.notices)
                    .collect::<Vec<_>>()
            );
        }
    }
    if (role.active == HostKind::Server && role.base.is_some()) || status["confirm"] == true {
        info["return_home"] = status;
    }
    Ok(())
}

#[derive(Deserialize)]
pub(crate) struct Request {
    action: String,
}

pub(crate) async fn start(State(state): State<Web>, Json(req): Json<Request>) -> Reply<Value> {
    let role = state
        .role
        .as_ref()
        .filter(|r| r.base.is_some() && state.config.peer.is_some() && !state.split())
        .ok_or_else(|| refuse("No paired return is available."))?;
    if req.action == "confirm" && role.active == HostKind::Mac && state.config.host == HostKind::Mac
    {
        let _guard = state
            .returning
            .running
            .try_lock()
            .map_err(|_| refuse("Return in progress."))?;
        let mut j = read_json::<Journal>(&journal(&state))
            .map_err(failed)?
            .ok_or_else(internal)?;
        if j.activate.as_ref() != Some(role) || j.confirmed {
            return Err(refuse("The return changed."));
        }
        script(
            &state,
            &["--confirm-return", j.copy.as_deref().ok_or_else(internal)?],
        )
        .await?;
        let _guard = state.work().await?;
        j.confirmed = true;
        j.save(&state)?;
        // Backups and the full conflict copy stay available locally.
        return Ok(Json(json!({"confirmed":true})));
    }
    if role.active != HostKind::Server {
        return Err(refuse("The server is not active."));
    }
    if state.config.host == HostKind::Server {
        match req.action.as_str() {
            "continue" if role.phase == Phase::Returning => {
                let peer = state.config.peer.as_ref().ok_or_else(internal)?;
                if peer::server_role(peer)
                    .await
                    .is_some_and(|r| r.active == HostKind::Mac && r.phase == Phase::Active)
                {
                    return Err(refuse("The Mac is already active again."));
                }
                super::adopt(&state, child(role, HostKind::Server, Phase::Active)).await?;
            }
            "return" => {
                *lock(&state.returning.request) = Some((Uuid::new_v4().to_string(), Instant::now()))
            }
            _ => return Err(refuse("The server role changed.")),
        }
    } else if req.action == "return" {
        // After a Take over with both hosts on, the Mac still has to note the
        // last copy and restarts for it. That would drop the return unseen.
        let peer = state.config.peer.as_ref().ok_or_else(internal)?;
        if peer::server_role(peer)
            .await
            .is_some_and(|r| r.switch == role.switch && r != *role)
        {
            return Err(refuse(
                "The server has only just taken over. Try again in a few seconds.",
            ));
        }
        launch(&state);
    } else {
        return Err(refuse("Unknown return action."));
    }
    Ok(Json(json!({"accepted":true})))
}

// The authenticated server dashboard signals its request through the existing
// peer role poll. No peer credential gains access to dashboard routes.
pub(crate) fn requested(state: &Web, request: &str) {
    if state.config.host != HostKind::Mac || state.active() != HostKind::Server || state.split() {
        return;
    }
    let mut seen = lock(&state.returning.seen);
    if seen.as_deref() != Some(request) {
        *seen = Some(request.into());
        launch(state);
    }
}
fn launch(state: &Web) {
    let web = state.clone();
    state.tasks.spawn(async move {
        let Ok(_guard) = web.returning.running.try_lock() else {
            return;
        };
        *lock(&web.returning.error) = None;
        if let Err(e) = run(&web).await {
            *lock(&web.returning.error) = Some(e.1);
        }
    });
}

fn child(role: &Role, active: HostKind, phase: Phase) -> Role {
    let mut earlier = role.earlier.clone();
    earlier.push(role.switch.clone());
    Role {
        active,
        phase,
        earlier,
        base: role.base.clone(),
        at_ms: now_ms(),
        parent: Some(role.switch.clone()),
        switch: Uuid::new_v4().to_string(),
        split_with: None,
    }
}

async fn script(state: &Web, args: &[&str]) -> Result<(), ApiFailure> {
    let home = &state.config.home;
    let mut cmd = tokio::process::Command::new(home.join(".cockpit/standby/copy.sh"));
    for key in scrubbed_env() {
        cmd.env_remove(key);
    }
    cmd.current_dir(home)
        .env("HOME", home)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true);
    let result = tokio::select! {
        ()=state.shutdown.cancelled()=>return Err(super::refused()),
        result=cmd.status()=>result.map_err(failed)?,
    };
    if !result.success() {
        return Err(refuse(
            "The copy could not be transferred or verified. Check the connection and resume.",
        ));
    }
    Ok(())
}

async fn run(state: &Web) -> Result<(), ApiFailure> {
    state.return_guard().await?;
    let local = state.role.as_ref().ok_or_else(internal)?;
    let peer = state.config.peer.as_ref().ok_or_else(internal)?;
    let base = local
        .base
        .as_deref()
        .ok_or_else(|| refuse("Missing takeover copy."))?;
    let remote = peer::server_role(peer)
        .await
        .ok_or_else(|| refuse("The server did not answer."))?;
    let home = state.config.home.canonicalize().map_err(failed)?;
    let mut j = match read_json::<Journal>(&journal(state)).map_err(failed)? {
        Some(j) if j.current(local) => j,
        previous if remote == *local && local.phase == Phase::Active => {
            // Keep an index of any earlier backups, including returns
            // abandoned by choosing Continue here on the server.
            let mut installed = vec![];
            if let Some(previous) = previous {
                let path = journal(state).with_file_name(format!("return-{}.json", Uuid::new_v4()));
                write_durable(
                    &path,
                    &serde_json::to_vec(&previous).map_err(|_| internal())?,
                )
                .map_err(failed)?;
                // Only for the same outage. After a finished return the base is newer.
                if previous.returning.base == local.base {
                    installed = previous.installed(&home);
                }
            }
            let j = Journal {
                returning: child(local, HostKind::Server, Phase::Returning),
                copy: None,
                finished: vec![],
                backups: vec![],
                incoming: None,
                pending: None,
                conflicts: vec![],
                separate: vec![],
                installed,
                results: Default::default(),
                notices: Default::default(),
                activate: None,
                confirmed: false,
            };
            j.save(state)?;
            j
        }
        _ => return Err(refuse("The two hosts disagree about the return.")),
    };
    if j.activate.as_ref() == Some(&remote) {
        return super::adopt(state, remote).await;
    }
    if remote == j.returning || remote == *local && local.phase == Phase::Active {
        // Ask again even if it paused. It may have stopped before it could
        // note that all work had ended.
        if !peer::stop_server(peer, &j.returning).await {
            return Err(refuse(
                "The server did not confirm shutdown. Resume after it restarts.",
            ));
        }
    } else {
        return Err(refuse("The server changed roles."));
    }
    let incoming = home.join(".cockpit/standby/incoming");
    let folder = incoming.join(Uuid::new_v4().to_string());
    let dir = folder.to_str().ok_or_else(internal)?;
    script(
        state,
        &[
            "--return-home",
            &j.returning.switch,
            "--base-copy",
            base,
            "--to",
            dir,
        ],
    )
    .await?;
    let saved = folder.join("base/files");
    let source = folder.join("final/files");
    let (root, mac, installed) = (folder.clone(), home.clone(), j.installed.clone());
    let (mut snapshot, server) = blocking(move || {
        let mut snapshot = install::Snapshot::load(&root, &mac)?;
        snapshot
            .rebase(&root.join("base/files"), &installed)
            .map_err(failed)?;
        let server = compare::copied(
            &root.join("final/files"),
            &snapshot.base,
            &root.join("base/files"),
            &snapshot.server,
        )?;
        Ok::<_, ApiFailure>((snapshot, server))
    })
    .await??;
    if j.copy.as_ref().is_some_and(|id| *id != snapshot.id) {
        return Err(refuse("The final copy changed."));
    }
    j.copy = Some(snapshot.id.clone());
    j.incoming = Some(folder.clone());
    j.save(state)?;

    snapshot.use_mac_sizes()?;
    let snapshot = std::sync::Arc::new(snapshot);
    // The server may have been restarted or the user may have chosen
    // Continue here while SSH was streaming the final copy.
    let mut paused = false;
    for _ in 0..25 {
        state.return_guard().await?;
        if let Some(role) = peer::server_role(peer).await {
            paused = role == j.returning;
            break;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    if !paused {
        return Err(refuse("Cannot verify that the server is still paused."));
    }
    // After a lost response distinguish an already exchanged inode from one
    // still in staging. Never swap twice.
    if let Some((part, changes)) = &j.pending
        && changes.iter().any(|c| c.applied(&home))
    {
        install::idle(state, &home, part).await?;
        install::finish(state, &home, changes).await?;
        j.finished.push(part.clone());
        j.backups.extend(j.pending.take().unwrap().1);
        j.save(state)?;
    }
    // If an exchange never began, discard its intent and stage afresh.
    j.pending = None;
    j.separate.retain(|part| j.finished.contains(part));
    let (mac, env) = compare::for_web(state, &home, &snapshot.base, &saved, None).await?;
    let local = home.clone();
    let copy = snapshot.clone();
    j.notices.extend(
        blocking(move || conflict::env_notes(&local, env, &copy.server))
            .await?
            .map_err(failed)?,
    );
    let mut sides = compare::combine(&mac, &server);
    for (part, side) in &mut sides {
        // The Mac has the server's version by now, which is no change of its own.
        if j.finished.contains(part) {
            *side = if j.separate.contains(part) {
                Sides::Both
            } else {
                Sides::Server
            };
        } else if *side == Sides::Both
            && matches!(part, Part::Project(_))
            && compare::for_web(state, &home, &snapshot.server, &source, Some(part))
                .await?
                .0
                .get(part)
                .is_none_or(|change| *change == compare::Change::Unchanged)
        {
            *side = Sides::Neither;
        }
    }
    let mut plan = conflict::Plan::new(&snapshot.server, &mut sides);
    for path in &plan.blocked {
        j.notices.insert(format!(
            "{} has names that differ only by case. Left in server history in copy {}.",
            path.display(),
            snapshot.id
        ));
    }
    j.conflicts.clear();
    for (part, side) in sides {
        if j.finished.contains(&part) {
            continue;
        }
        let name = install::label(&part);
        let mac_gone = mac.get(&part) == Some(&compare::Change::Gone);
        let server_gone = server.get(&part) == Some(&compare::Change::Gone);
        let mut separate = false;
        let (mut item, changes) = match (&part, side) {
            (Part::Project(root), _) if plan.blocked.contains(root) => (
                Item::new(format!(
                    "Skipped because names differ only by case. Kept in server history in copy {}.",
                    snapshot.id
                )),
                vec![],
            ),
            (Part::Project(root), _) if plan.skipped.contains(root) => (
                Item::new("Saved with the returned project as a linked worktree."),
                vec![],
            ),
            (Part::Project(root), Sides::Both) if root.components().count() == 2 => {
                if snapshot.server.files.get(root).is_some_and(|e| e.0 == 'd') {
                    let (exchange, note) =
                        plan.prepare(state, &home, &source, root, &snapshot).await?;
                    separate = true;
                    let mut item = Item::new(
                        "Kept the Mac checkout and returned the server project separately.",
                    );
                    item.locations
                        .push(format!("Server project — ~/{}", exchange.rel.display()));
                    j.notices.insert(note);
                    j.conflicts.push(part.clone());
                    (item, vec![exchange])
                } else {
                    (
                        Item::new("Deleted on the server. Left the Mac folder alone."),
                        vec![],
                    )
                }
            }
            (Part::Chat(_) | Part::State(_) | Part::Codex, Sides::Both) => {
                data::prepare(&home, &source, &part, &snapshot).await?
            }
            (_, Sides::Server) if snapshot.supported(&part) => {
                install::idle(state, &home, &part).await?;
                let changes = snapshot.prepare(&home, &source, &part).await?;
                let mut item = Item::new(if server_gone {
                    "Applied the server deletion."
                } else {
                    "Applied the server changes."
                });
                item.backups(&home, &changes);
                (item, changes)
            }
            (_, Sides::Server | Sides::Both) => {
                let mut item = Item::new("Kept the Mac version for manual review.");
                item.incoming(&home, &source, &part);
                j.conflicts.push(part.clone());
                (item, vec![])
            }
            (_, Sides::Mac) => {
                let mut item = Item::new(if mac_gone {
                    "Kept the Mac deletion."
                } else {
                    "Kept the Mac changes."
                });
                if server.contains_key(&part) && !server_gone {
                    item.incoming(&home, &source, &part);
                }
                (item, vec![])
            }
            (_, Sides::Neither) => (Item::new("Unchanged."), vec![]),
        };
        item.unchanged = side == Sides::Neither;
        // Claude keeps thousands of small files. Name only those that differ.
        if item.unchanged && matches!(&part, Part::State(path) if path.starts_with(".claude")) {
            continue;
        }
        j.results.insert(name, item);
        if changes.is_empty() {
            continue;
        }
        if !separate && matches!(&part, Part::Project(_) | Part::Codex) {
            install::idle(state, &home, &part).await?;
        }
        if !separate
            && compare::for_web(state, &home, &snapshot.base, &saved, Some(&part))
                .await?
                .0
                .get(&part)
                != mac.get(&part)
        {
            return Err(refuse(format!(
                "{} changed during the return.",
                install::label(&part)
            )));
        }
        if separate {
            j.separate.push(part.clone());
        }
        j.pending = Some((part.clone(), changes));
        j.save(state)?;
        install::finish(state, &home, &j.pending.as_ref().unwrap().1).await?;
        j.backups.extend(j.pending.take().unwrap().1);
        j.finished.push(part);
        j.save(state)?;
    }
    let active = j
        .activate
        .clone()
        .unwrap_or_else(|| child(&j.returning, HostKind::Mac, Phase::Active));
    j.activate = Some(active.clone());
    j.save(state)?;
    state.return_guard().await?;
    if peer::stop_server(peer, &active).await {
        return super::adopt(state, active).await;
    }
    Err(refuse(
        "Could not confirm the server is on standby. Resume the return.",
    ))
}
