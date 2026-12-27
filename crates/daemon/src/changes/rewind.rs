//! Explicit file checkpoints. Never change the Git index or rewrite a transcript.
use super::{WRITER, git_in, stale};
use crate::{
    files::move_to,
    fork,
    routes::{self, ApiFailure, Reply, bad_request, blocking, session_id},
    runner,
    state::Shared,
};
use axum::{
    Json,
    extract::{Path, State},
};
use protocol::{HistoryBody, Rewind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path as FilePath, PathBuf},
};
use uuid::Uuid;

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Action {
    Save,
    Preview,
    Chat,
    Files,
    Both,
    Undo,
}

#[derive(Deserialize)]
pub(super) struct Request {
    folder: String,
    action: Action,
    item: Option<String>,
    token: Option<String>,
}

type Files = BTreeMap<String, String>;
#[derive(Serialize, Deserialize)]
struct Snapshot {
    folder: PathBuf,
    session: String,
    head: Option<String>,
    files: Files,
    expected: Option<String>,
}

fn unavailable() -> ApiFailure {
    bad_request("Could not use this checkpoint. Check the folder, free space and file permissions.")
}
fn digest(data: &impl Serialize) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(data).expect("checkpoint data"))
    )
}

// Walk backwards to the last completed reply before this prompt. A pair
// of consecutive prompts can't safely be split at a reply.
async fn boundary(
    state: &Shared,
    id: Uuid,
    item: Option<&str>,
) -> Result<(usize, Option<String>), ApiFailure> {
    let mut found = item.is_none();
    let mut count = 0;
    let mut before = None;
    loop {
        let page = routes::history_page(state.clone(), id, before, 200)
            .await?
            .0;
        for row in page.items.into_iter().rev() {
            if found {
                match row.body {
                    HistoryBody::Assistant { .. } => {
                        if item.is_some_and(|key| {
                            key.split_once('/')
                                .is_some_and(|(turn, _)| row.id.starts_with(&format!("{turn}/")))
                        }) {
                            return Err(bad_request("Choose the first prompt of a turn"));
                        }
                        return Ok((count, Some(row.id)));
                    }
                    HistoryBody::User { .. } => {
                        return Err(bad_request("Choose a prompt after a completed reply"));
                    }
                    _ => continue,
                }
            }
            if matches!(
                row.body,
                HistoryBody::User { .. } | HistoryBody::Assistant { .. }
            ) {
                count += 1;
            }
            found = Some(row.id.as_str()) == item && matches!(row.body, HistoryBody::User { .. });
        }
        before = page.prev_cursor;
        if before.is_none() {
            return if found {
                Ok((count, None))
            } else {
                Err(stale())
            };
        }
    }
}

fn idle(state: &Shared, folder: &str, cwd: &FilePath) -> Result<(), ApiFailure> {
    let status = crate::folders::describe(state, folder).ok_or_else(routes::not_open)?;
    if status.running || status.waiting {
        return Err(bad_request("Wait for chats in this folder to finish"));
    }
    if status.missing || !status.trusted || FilePath::new(&status.path) != cwd {
        return Err(stale());
    }
    Ok(())
}

pub(super) async fn run(
    State(state): State<Shared>,
    Path(raw): Path<String>,
    Json(request): Json<Request>,
) -> Reply<Rewind> {
    use Action::*;
    let Request {
        folder,
        action,
        item,
        token,
    } = request;
    let id = session_id(&raw)?;
    let _writer = WRITER
        .try_acquire()
        .map_err(|_| bad_request("Another change is in progress"))?;
    let session = state.runner.session(id);
    let _lock = session.starting.try_lock().map_err(|_| stale())?;
    let s = state.clone();
    let name = folder.clone();
    let (cwd, empty, agent) = blocking(move || {
        let (cwd, path) = runner::locate(&s, &name, id).map_err(|e| bad_request(&e))?;
        idle(&s, &name, &cwd)?;
        let chat = s.chats.get(id);
        if chat.as_ref().map_or(path.is_none(), |c| c.folder != name) {
            return Err(routes::not_open());
        }
        let empty = path.is_none() && chat.as_ref().is_none_or(|c| c.thread.is_none());
        Ok((cwd, empty, chat.map(|c| c.agent).unwrap_or_default()))
    })
    .await??;
    let dir = state
        .config
        .state_dir
        .canonicalize()
        .unwrap_or_else(|_| state.config.state_dir.clone())
        .join("checkpoints");
    let mut result = Rewind::default();
    let (count, previous) = if action == Undo || (action == Save && empty) {
        (0, None)
    } else {
        boundary(
            &state,
            id,
            if action == Save {
                None
            } else {
                Some(item.as_deref().ok_or_else(stale)?)
            },
        )
        .await?
    };
    result.count = count;
    let key = digest(&(id.to_string(), &previous));
    let path = if action == Undo {
        dir.join(format!(
            "undo-{}.json",
            session_id(token.as_deref().ok_or_else(stale)?)?
        ))
    } else {
        dir.join(format!("{key}.json"))
    };
    let saved = if action == Save || !path.exists() {
        None
    } else {
        let snap = blocking(move || load(&path)).await??;
        if snap.folder != cwd
            || snap.session != id.to_string()
            || (action == Undo) != snap.expected.is_some()
        {
            return Err(stale());
        }
        Some(snap)
    };
    let mut plan = None;
    if action == Save || saved.is_some() {
        let mut current = capture(&state, &folder, cwd, id).await?;
        if action == Save {
            if current.files.is_empty() {
                return Err(bad_request("No eligible tracked text files to save"));
            }
            result.files = current.files.keys().cloned().collect();
            blocking(move || {
                let _permit = _writer;
                idle(&state, &folder, &current.folder)?;
                save(&dir, &format!("{key}.json"), &current)
            })
            .await??;
            return Ok(Json(result));
        }
        if let Some(mut old) = saved.filter(|s| s.head == current.head) {
            current.files.retain(|k, _| old.files.contains_key(k));
            if old
                .expected
                .as_ref()
                .is_some_and(|e| *e != digest(&current.files))
            {
                return Err(stale());
            }
            old.files
                .retain(|k, v| current.files.get(k).is_some_and(|now| v != now));
            current.files.retain(|k, _| old.files.contains_key(k));
            result.files = old.files.keys().cloned().collect();
            plan = Some((current, old.files));
        }
    }
    result.token = digest(&(key, &item, count, &plan));
    if action == Preview {
        return Ok(Json(result));
    }
    if action != Undo && token.as_ref() != Some(&result.token) {
        return Err(stale());
    }
    result.token.clear();
    if matches!(action, Files | Both | Undo) && result.files.is_empty() {
        return Err(stale());
    }
    if matches!(action, Chat | Both) {
        result.session = Some(if previous.is_none() {
            routes::create_chat(&state, &folder, agent)
                .await?
                .to_string()
        } else {
            fork::fork(
                State(state.clone()),
                Path(raw),
                Json(fork::Fork {
                    folder: folder.clone(),
                    item: previous,
                    title: "earlier chat".into(),
                }),
            )
            .await?
            .0
            .session_id
        })
    }
    if matches!(action, Files | Both | Undo) {
        let (mut current, wanted) = plan.ok_or_else(stale)?;
        // Forking can take seconds. Recheck the branch, tracking, ignore rules and
        // changed contents after the CLI exits and before touching any file.
        if action == Both {
            let check = capture(&state, &folder, current.folder.clone(), id).await?;
            if check.head != current.head
                || current
                    .files
                    .iter()
                    .any(|(name, text)| check.files.get(name) != Some(text))
            {
                return Err(stale());
            }
        }
        let undo = Uuid::new_v4();
        current.expected = Some(digest(&wanted));
        blocking(move || {
            // Keep the writer lock until the blocking work finishes, even
            // if the phone drops the connection.
            let _permit = _writer;
            idle(&state, &folder, &current.folder)?;
            save(&dir, &format!("undo-{undo}.json"), &current)?;
            apply(&dir, &current, &wanted)
        })
        .await??;
        result.token = undo.to_string();
    }
    Ok(Json(result))
}

async fn capture(
    state: &Shared,
    folder: &str,
    cwd: PathBuf,
    id: Uuid,
) -> Result<Snapshot, ApiFailure> {
    let git = git_in(state, folder.to_owned()).await?;
    let head = git.line(&["rev-parse", "--verify", "HEAD"]).await?;
    let names = git
        .read(None, ["ls-files", "-z", "--cached"], vec![])
        .await?;
    let ignored = git
        .read(
            None,
            [
                "ls-files",
                "-z",
                "--cached",
                "--ignored",
                "--exclude-standard",
            ],
            vec![],
        )
        .await?;
    let s = state.clone();
    blocking(move || {
        let files = read_files(&s, &cwd, &names, &ignored)?;
        Ok::<_, ApiFailure>(Snapshot {
            session: id.to_string(),
            folder: cwd,
            head,
            files,
            expected: None,
        })
    })
    .await?
}

const MAX_FILE: u64 = 1 << 20;
const MAX_SAVE: u64 = 24 << 20;

fn open(path: &FilePath) -> std::io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
        .open(path)
}
fn read(path: &FilePath) -> Option<(String, u32)> {
    let file = open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.len() > MAX_FILE
        || meta.mode() & 0o7000 != 0
        || meta.permissions().readonly()
    {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_FILE + 1).read_to_string(&mut text).ok()?;
    (text.len() <= MAX_FILE as usize && !text.contains('\0')).then_some((text, meta.mode() & 0o777))
}

fn read_files(
    state: &Shared,
    cwd: &FilePath,
    names: &[u8],
    ignored: &[u8],
) -> Result<Files, ApiFailure> {
    let ignored: HashSet<_> = ignored.split(|b| *b == 0).collect();
    let canonical = |path: &FilePath| path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let private = [
        canonical(&state.config.state_dir),
        canonical(&state.config.claude_dir),
    ];
    let env = state.config.env_file.as_deref().map(canonical);
    let mut files = Files::new();
    let mut total = 0;
    for raw in names.split(|b| *b == 0) {
        if ignored.contains(raw) {
            continue;
        }
        let Ok(name) = std::str::from_utf8(raw) else {
            continue;
        };
        let lower = name.to_lowercase();
        if name.split('/').any(|c| c.is_empty() || c.starts_with('.'))
            || name.chars().any(char::is_control)
            || super::snapshot::is_secret(name)
            || [
                "auth.json",
                "keystore",
                "private-key",
                "api_key",
                "apikey",
                "api-key",
                "keychain",
                "token",
                "credential",
                "password",
                "secret",
                "private_key",
            ]
            .iter()
            .any(|s| lower.contains(s))
        {
            continue;
        }
        let path = cwd.join(name);
        if private.iter().any(|dir| path.starts_with(dir)) || env.as_ref() == Some(&path) {
            continue;
        }
        if let Some((text, _)) = read(&path) {
            total += text.len() + name.len();
            if total > MAX_SAVE as usize || files.len() >= 10000 {
                return Err(bad_request("Checkpoint limit is 24 MiB and 10,000 files"));
            }
            files.insert(name.into(), text);
        }
    }
    Ok(files)
}

fn load(path: &FilePath) -> Result<Snapshot, ApiFailure> {
    let file = open(path).map_err(|_| unavailable())?;
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= MAX_SAVE)
    {
        return Err(unavailable());
    }
    serde_json::from_reader(file.take(MAX_SAVE)).map_err(|_| unavailable())
}
fn save(dir: &FilePath, name: &str, snapshot: &Snapshot) -> Result<(), ApiFailure> {
    let bytes = serde_json::to_vec(snapshot).map_err(|_| unavailable())?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|_| unavailable())?;
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.mode() & 0o077 == 0) {
        return Err(unavailable());
    }
    let mut size = bytes.len() as u64;
    for file in fs::read_dir(dir).map_err(|_| unavailable())? {
        let file = file.map_err(|_| unavailable())?;
        if file.file_name() != name {
            size = size.saturating_add(file.metadata().map_err(|_| unavailable())?.len());
        }
    }
    if size > 256 << 20 || bytes.len() as u64 > MAX_SAVE {
        return Err(bad_request(
            "Checkpoint storage is full (24 MiB per save, 256 MiB total)",
        ));
    }
    let target = dir.join(name);
    if target.exists() {
        return Err(bad_request(
            "A checkpoint already exists before the next prompt",
        ));
    }
    let tmp = dir.join(Uuid::new_v4().to_string());
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW_ANY)
        .open(&tmp)
        .map_err(|_| unavailable())?;
    let result = file
        .write_all(&bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| move_to(&tmp, &target));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result.map_err(|_| unavailable())
}

fn apply(dir: &FilePath, current: &Snapshot, wanted: &Files) -> Result<(), ApiFailure> {
    let mut done = vec![];
    for (name, text) in wanted {
        let path = current.folder.join(name);
        if let Err(e) = replace(dir, &path, &current.files[name], text) {
            for name in done.into_iter().rev() {
                replace(dir,&current.folder.join(name),&wanted[name],&current.files[name])
                    .map_err(|_|bad_request("Files changed during restore. Check the private checkpoints folder before continuing."))?;
            }
            return Err(e);
        }
        done.push(name);
    }
    Ok(())
}

fn replace(dir: &FilePath, path: &FilePath, before: &str, after: &str) -> Result<(), ApiFailure> {
    let (text, mode) = read(path).ok_or_else(stale)?;
    if text != before {
        return Err(stale());
    }
    let tmp = dir.join(Uuid::new_v4().to_string());
    let old = dir.join(Uuid::new_v4().to_string());
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW_ANY)
        .mode(0o600)
        .open(&tmp)
        .map_err(|_| unavailable())?;
    let result = (|| {
        file.write_all(after.as_bytes())
            .and_then(|()| file.set_permissions(fs::Permissions::from_mode(mode)))
            .and_then(|()| file.sync_all())
            .map_err(|_| unavailable())?;
        move_to(path, &old).map_err(|_| unavailable())?;
        if read(&old) != Some((text, mode)) || move_to(&tmp, path).is_err() {
            move_to(&old, path).map_err(|_| {
                bad_request(
                    "File changed. The earlier file is safe in the private checkpoints folder.",
                )
            })?;
            return Err(stale());
        }
        let _ = fs::remove_file(old);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
