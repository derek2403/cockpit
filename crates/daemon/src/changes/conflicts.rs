//! A merge, rebase, cherry-pick or revert that stopped at conflicts, however it was begun:
//! showing them, solving them, and finishing or stopping it.

use std::{ffi::OsStr, fs, io, ops::Range};

use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    routing::post,
};
use protocol::{
    BranchRequest, Changes, Conflict, ConflictRequest, Conflicted, DashboardEvent, Discarding,
    FinishRequest, KeptWhen, MergeKind, Merging, Piece, Side, Solution, SolveRequest,
};
use tokio::time::sleep;

use super::{
    COMMIT_LIMIT, INDEX_PAUSE, INDEX_TRIES, READERS, Stopped, body, changes, check_secrets, finish,
    git::{failure, run},
    git_in,
    keep::{self, Staged, Staging, cannot},
    no_repository, os, push_state,
    snapshot::{Place, Repo, digest as digest_of, parts, stamp},
    stale, upstream,
};
use crate::{
    routes::{ApiFailure, Reply, bad_request},
    safe_fs,
    state::Shared,
};

/// A larger file is only shown by its name.
const MAX_BYTES: u64 = 1 << 20;
/// One that is taken as it is.
const MAX_CHECKED: u64 = 64 << 20;
const MAX_LINES: usize = 3000;
const MAX_LINE: usize = 1000;
/// Of each file that is about to be committed.
const MAX_READ: usize = 8 << 20;
const AROUND: usize = 3;

pub fn router() -> Router<Shared> {
    Router::new()
        .route("/api/folders/{name}/changes/conflict", post(show))
        .route("/api/folders/{name}/changes/solve", post(solve))
        .route("/api/folders/{name}/changes/finish", post(end))
        .route("/api/folders/{name}/changes/merge", post(merge))
}

fn note(repo: &Repo, name: &str) -> Option<String> {
    let text = fs::read_to_string(repo.git_dir.join(name)).ok()?;
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_owned())
}

/// What git waits for, and the commit that comes in.
fn unfinished(repo: &Repo) -> Option<(MergeKind, Option<String>)> {
    let has = |name: &str| repo.git_dir.join(name).exists();
    if has("rebase-merge") {
        return Some((MergeKind::Rebase, note(repo, "rebase-merge/onto")));
    }
    if has("rebase-apply/applying") {
        return Some((MergeKind::Patches, None));
    }
    if has("rebase-apply") {
        return Some((MergeKind::Rebase, note(repo, "rebase-apply/onto")));
    }
    [
        ("MERGE_HEAD", MergeKind::Merge),
        ("CHERRY_PICK_HEAD", MergeKind::CherryPick),
        ("REVERT_HEAD", MergeKind::Revert),
    ]
    .into_iter()
    .find(|(name, _)| has(name))
    .map(|(name, kind)| (kind, note(repo, name)))
}

/// Which merge it is, so that what was kept in one is not staged in another.
pub fn digest(repo: &Repo) -> Option<String> {
    let (kind, incoming) = unfinished(repo)?;
    let step = note(repo, "rebase-merge/msgnum").unwrap_or_default();
    let kind = format!("{kind:?}");
    let incoming = incoming.unwrap_or_default();
    Some(digest_of(&[
        kind.as_bytes(),
        incoming.as_bytes(),
        step.as_bytes(),
    ]))
}

/// The paths in conflict with their stages: 1 for the common version, 2 for the one that git
/// calls ours, 3 for theirs.
async fn unmerged(repo: &Repo) -> Result<Vec<(Vec<u8>, Staged)>, ApiFailure> {
    let args = ["ls-files", "--unmerged", "-z"];
    let out = repo.git.read(None, args, Vec::new()).await?;
    let mut found: Vec<(Vec<u8>, Staged)> = Vec::new();
    for line in parts(&out) {
        let mut halves = line.splitn(2, |&b| b == b'\t');
        let (Some(about), Some(path)) = (halves.next(), halves.next()) else {
            continue;
        };
        let about = String::from_utf8_lossy(about);
        let [mode, object, stage] = about.split(' ').collect::<Vec<_>>()[..] else {
            continue;
        };
        if found.last().is_none_or(|(last, _)| last != path) {
            found.push((path.to_vec(), Vec::new()));
        }
        if let Some((_, stages)) = found.last_mut() {
            stages.push((mode.to_owned(), object.to_owned(), stage.to_owned()));
        }
    }
    Ok(found)
}

fn has(stages: &Staged, wanted: &str) -> bool {
    stages.iter().any(|(_, _, stage)| stage == wanted)
}

/// The stages of this branch and of what comes in. A rebase puts the user's commits onto the
/// other branch, so that git has it the other way round.
fn sides(kind: MergeKind) -> (&'static str, &'static str) {
    match kind {
        MergeKind::Rebase => ("3", "2"),
        _ => ("2", "3"),
    }
}

fn conflicted(repo: &Repo, kind: MergeKind, path: &[u8], stages: &Staged) -> Conflicted {
    let on_disk = fs::symlink_metadata(repo.top.join(os(path)));
    let on_disk = on_disk.map_or_else(|e| e.kind().to_string(), |meta| stamp(&meta));
    let stages_text = format!("{stages:?}");
    let during = digest(repo).unwrap_or_default();
    let (this, incoming) = sides(kind);
    Conflicted {
        path: String::from_utf8_lossy(path).into_owned(),
        this: has(stages, this),
        incoming: has(stages, incoming),
        fingerprint: digest_of(&[
            path,
            on_disk.as_bytes(),
            stages_text.as_bytes(),
            during.as_bytes(),
        ]),
    }
}

pub async fn merging(repo: &Repo, place: &Place) -> Result<Option<Merging>, ApiFailure> {
    let state = unfinished(repo);
    let all = unmerged(repo).await?;
    let (kind, incoming) = match state {
        Some(state) => state,
        None if all.is_empty() => return Ok(None),
        None => (MergeKind::Loose, None),
    };
    let mut solved = were_in_conflict(repo).await?;
    solved.retain(|path| !all.iter().any(|(other, _)| other == path));
    let (inside, outside): (Vec<_>, Vec<_>) = all
        .iter()
        .partition(|(path, _)| path.starts_with(repo.prefix.as_bytes()));
    let files = inside.iter();
    let files = files.map(|(path, stages)| conflicted(repo, kind, path, stages));
    Ok(Some(Merging {
        kind,
        this: this_name(repo, place, kind).await?,
        incoming: incoming_name(repo, kind, incoming.as_deref()).await?,
        files: files.collect(),
        solved: if kind == MergeKind::Loose {
            0
        } else {
            solved.len() as u32
        },
        elsewhere: outside.len() as u32,
    }))
}

async fn commit_words(repo: &Repo, commit: &str) -> Result<String, ApiFailure> {
    let args = [
        "log",
        "-1",
        "--no-color",
        "--no-show-signature",
        "--format=%h %s",
        commit,
        "--",
    ];
    Ok(repo.git.line(&args).await?.unwrap_or_default())
}

async fn this_name(repo: &Repo, place: &Place, kind: MergeKind) -> Result<String, ApiFailure> {
    if kind == MergeKind::Rebase {
        let name = note(repo, "rebase-merge/head-name")
            .or_else(|| note(repo, "rebase-apply/head-name"))
            .unwrap_or_default();
        let name = name.strip_prefix("refs/heads/").unwrap_or("Your commit");
        let commit = commit_words(repo, "REBASE_HEAD").await?;
        return Ok(match commit.is_empty() {
            true => name.to_owned(),
            false => format!("{name}: {commit}"),
        });
    }
    match (&place.branch, &place.head) {
        (Some(branch), _) => Ok(branch.clone()),
        (None, Some(head)) => commit_words(repo, head).await,
        (None, None) => Ok(String::new()),
    }
}

async fn incoming_name(
    repo: &Repo,
    kind: MergeKind,
    commit: Option<&str>,
) -> Result<String, ApiFailure> {
    let Some(commit) = commit.filter(|id| id.bytes().all(|b| b.is_ascii_hexdigit())) else {
        return Ok(match kind {
            MergeKind::Patches => "The patch".into(),
            _ => "The changes that were applied".into(),
        });
    };
    // Such as `Merge branch 'x' into y`. Several branches may be at the same commit.
    let message = note(repo, "MERGE_MSG").filter(|_| kind == MergeKind::Merge);
    let quoted = message.as_deref().and_then(|line| line.split('\'').nth(1));
    if let Some(name) = quoted.filter(|name| !name.is_empty()) {
        return Ok(name.to_owned());
    }
    if matches!(kind, MergeKind::Merge | MergeKind::Rebase) {
        let at = format!("--points-at={commit}");
        let args = [
            "for-each-ref",
            "--count=1",
            "--format=%(refname:short)",
            &at,
        ];
        let args = [&args[..], &["refs/heads", "refs/remotes"]].concat();
        if let Some(name) = repo.git.line(&args).await? {
            return Ok(name);
        }
    }
    let words = commit_words(repo, commit).await?;
    Ok(match kind {
        MergeKind::Revert => format!("Without {words}"),
        _ => words,
    })
}

/// Conflicts in the lines of a file with git's marks, and what is between them.
#[derive(Debug, PartialEq)]
enum Part {
    Same(Range<usize>),
    /// Ours and theirs, as git has them.
    Conflict(Range<usize>, Range<usize>),
}

fn is_mark(line: &[u8], sign: u8) -> bool {
    line.len() >= 7
        && line[..7].iter().all(|&b| b == sign)
        && matches!(line.get(7), None | Some(b' ' | b'\n' | b'\r'))
}

fn lines_of(text: &[u8]) -> Vec<&[u8]> {
    text.split_inclusive(|&b| b == b'\n').collect()
}

/// `None` if the marks do not belong together. Without marks there is one part.
fn read_marks(lines: &[&[u8]]) -> Option<Vec<Part>> {
    let mut found = Vec::new();
    let mut from = 0;
    let mut at = 0;
    while at < lines.len() {
        if is_mark(lines[at], b'>') {
            return None;
        }
        if !is_mark(lines[at], b'<') {
            at += 1;
            continue;
        }
        let find = |from: usize, sign: u8| (from..lines.len()).find(|&n| is_mark(lines[n], sign));
        let middle = find(at + 1, b'=')?;
        let end = find(middle + 1, b'>')?;
        // One of them is a line of the text, and nothing tells which.
        if find(middle + 1, b'=').is_some_and(|other| other < end) {
            return None;
        }
        // With `merge.conflictStyle` the common version stands between them.
        let ours_end = find(at + 1, b'|').filter(|&n| n < middle).unwrap_or(middle);
        if find(at + 1, b'<').is_some_and(|next| next < end) {
            return None;
        }
        found.push(Part::Same(from..at));
        found.push(Part::Conflict(at + 1..ours_end, middle + 1..end));
        at = end + 1;
        from = at;
    }
    found.push(Part::Same(from..lines.len()));
    Some(found)
}

fn has_conflicts(parts: &Option<Vec<Part>>) -> bool {
    parts.as_ref().is_none_or(|parts| parts.len() > 1)
}

fn in_words(lines: &[&[u8]], cut: &mut bool) -> Vec<String> {
    *cut |= lines.len() > MAX_LINES;
    let lines = lines.iter().take(MAX_LINES);
    lines
        .map(|line| {
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            let line = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line));
            match line.char_indices().nth(MAX_LINE) {
                Some((end, _)) => {
                    *cut = true;
                    format!("{}\u{2026}", &line[..end])
                }
                None => line.into_owned(),
            }
        })
        .collect()
}

async fn find(repo: &Repo, path: &str) -> Result<(MergeKind, Vec<u8>, Staged), ApiFailure> {
    let kind = unfinished(repo).map_or(MergeKind::Loose, |(kind, _)| kind);
    let all = unmerged(repo).await?.into_iter();
    let mut inside = all.filter(|(path, _)| path.starts_with(repo.prefix.as_bytes()));
    let (path, stages) = inside
        .find(|(other, _)| other == path.as_bytes())
        .ok_or_else(stale)?;
    Ok((kind, path, stages))
}

/// Whether nothing speaks against taking a file as it is on the disk, however large it is.
fn check_marks(repo: &Repo, path: &[u8]) -> Result<(), ApiFailure> {
    let on_disk = repo.top.join(os(path));
    if !fs::symlink_metadata(&on_disk).is_ok_and(|meta| meta.is_file()) {
        return Ok(());
    }
    // What it is may have changed since.
    let text = safe_fs::read(&on_disk, MAX_CHECKED).map_err(|e| match e.kind() {
        io::ErrorKind::InvalidData => {
            bad_request("This file is too large to look for marks of a conflict in it")
        }
        _ => stale(),
    })?;
    if !text.contains(&0) && has_conflicts(&read_marks(&lines_of(&text))) {
        return Err(bad_request("The file still has marks of a conflict in it"));
    }
    Ok(())
}

/// Whether somebody has worked on a file, so that it is like none of the sides.
async fn is_edited(repo: &Repo, path: &[u8], stages: &Staged) -> Result<bool, ApiFailure> {
    let on_disk = fs::symlink_metadata(repo.top.join(os(path)));
    if !on_disk.is_ok_and(|meta| meta.is_file()) || check_marks(repo, path).is_err() {
        return Ok(false);
    }
    let args = ["hash-object", "--"].map(OsStr::new);
    let object = repo
        .git
        .read(None, args.into_iter().chain([os(path)]), Vec::new());
    let object = object.await?;
    let object = String::from_utf8_lossy(&object).trim().to_owned();
    Ok(!stages.iter().any(|(_, side, _)| *side == object))
}

/// The text of a file in conflict; `None` if it cannot be shown.
fn text_of(repo: &Repo, path: &[u8]) -> Option<Vec<u8>> {
    // Not through a link to somewhere else.
    let text = safe_fs::read(&repo.top.join(os(path)), MAX_BYTES).ok()?;
    (!text.contains(&0)).then_some(text)
}

async fn show(
    State(state): State<Shared>,
    Path(name): Path<String>,
    wanted: Result<Json<ConflictRequest>, JsonRejection>,
) -> Reply<Conflict> {
    let wanted = body(wanted)?;
    let git = git_in(&state, name).await?;
    let _slot = READERS.acquire().await.map_err(|_| no_repository())?;
    let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
    let (kind, path, stages) = find(&repo, &wanted.path).await?;
    // Older than what is read now, so that solving it notices a change.
    let file = conflicted(&repo, kind, &path, &stages);
    let mut shown = look_at(&repo, kind, &path, file).await?;
    let is_by_side = shown.whole_only || !(shown.file.this && shown.file.incoming);
    shown.edited = is_by_side && is_edited(&repo, &path, &stages).await?;
    Ok(Json(shown))
}

async fn look_at(
    repo: &Repo,
    kind: MergeKind,
    path: &[u8],
    file: Conflicted,
) -> Result<Conflict, ApiFailure> {
    let mut shown = Conflict {
        file,
        edited: false,
        pieces: Vec::new(),
        whole_only: false,
        broken: false,
        cut: false,
    };
    let Some(text) = text_of(repo, path) else {
        shown.whole_only = true;
        return Ok(shown);
    };
    let lines = lines_of(&text);
    let Some(parts) = read_marks(&lines) else {
        shown.broken = true;
        return Ok(shown);
    };
    // git gives a file that it takes for binary no marks.
    shown.whole_only = parts.len() == 1 && is_binary(repo, path).await?;
    let cut = &mut shown.cut;
    for window in parts.windows(3) {
        let [
            Part::Same(before),
            Part::Conflict(ours, theirs),
            Part::Same(after),
        ] = window
        else {
            continue;
        };
        let start = before.end.saturating_sub(AROUND).max(before.start);
        let end = (after.start + AROUND).min(after.end);
        let (ours, theirs) = (
            in_words(&lines[ours.clone()], cut),
            in_words(&lines[theirs.clone()], cut),
        );
        let (this, incoming) = match sides(kind) {
            ("3", _) => (theirs, ours),
            _ => (ours, theirs),
        };
        shown.pieces.push(Piece {
            line: before.end as u32 + 1,
            before: in_words(&lines[start..before.end], cut),
            this,
            incoming,
            after: in_words(&lines[after.start..end], cut),
        });
    }
    Ok(shown)
}

async fn is_binary(repo: &Repo, path: &[u8]) -> Result<bool, ApiFailure> {
    let args = ["check-attr", "-z", "merge", "--"].map(OsStr::new);
    let args = args.into_iter().chain([os(path)]);
    let out = repo.git.read(None, args, Vec::new()).await?;
    let value = parts(&out).nth(2).unwrap_or_default().to_vec();
    Ok(value == b"unset" || value == b"binary")
}

/// The file with one side, or both, in the place of each conflict.
fn solved(text: &[u8], choices: &[Side], is_swapped: bool) -> Result<Vec<u8>, ApiFailure> {
    let lines = lines_of(text);
    let parts = read_marks(&lines).ok_or_else(stale)?;
    if parts.len() / 2 != choices.len() || choices.is_empty() {
        return Err(stale());
    }
    let mut choices = choices.iter();
    let mut out = Vec::new();
    for part in parts {
        match part {
            Part::Same(same) => out.extend_from_slice(&lines[same]),
            Part::Conflict(ours, theirs) => {
                let (this, incoming) = if is_swapped {
                    (theirs, ours)
                } else {
                    (ours, theirs)
                };
                let choice = choices.next();
                if choice != Some(&Side::Incoming) {
                    out.extend_from_slice(&lines[this]);
                }
                if choice != Some(&Side::This) {
                    out.extend_from_slice(&lines[incoming]);
                }
            }
        }
    }
    Ok(out.concat())
}

async fn solve(
    State(state): State<Shared>,
    Path(name): Path<String>,
    wanted: Result<Json<SolveRequest>, JsonRejection>,
) -> Reply<Discarding> {
    let wanted = body(wanted)?;
    let git = git_in(&state, name).await?;
    let work = async move {
        let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
        let id = make_solve(&repo, &wanted).await?;
        Ok(Discarding {
            id: Some(id),
            warning: None,
            changes: changes(&repo).await?,
        })
    };
    finish(&state, work).await.map(Json)
}

async fn make_solve(repo: &Repo, wanted: &SolveRequest) -> Result<String, ApiFailure> {
    let (kind, path, stages) = find(repo, &wanted.path).await?;
    let is_same = || conflicted(repo, kind, &path, &stages).fingerprint == wanted.fingerprint;
    if !is_same() {
        return Err(stale());
    }
    if stages.iter().any(|(mode, ..)| mode == "160000") {
        return Err(bad_request(
            "This is a submodule. Solve it in the terminal, or ask the agent.",
        ));
    }
    let on_disk = repo.top.join(os(&path));
    let staging = Staging::new(repo)?;
    // `Some` if the file is to be replaced, with what.
    let new = match &wanted.how {
        Solution::AsItIs => {
            check_marks(repo, &path)?;
            None
        }
        Solution::Pieces(choices) => {
            let text = text_of(repo, &path).ok_or_else(stale)?;
            let text = solved(&text, choices, sides(kind).0 == "3")?;
            let to = staging.path("solved");
            fs::write(&to, text).map_err(cannot)?;
            let mode = fs::symlink_metadata(&on_disk).map_err(cannot)?;
            fs::set_permissions(&to, mode.permissions()).map_err(cannot)?;
            Some(Some(to))
        }
        Solution::File(side) => {
            let (this, incoming) = sides(kind);
            let stage = match side {
                Side::This => this,
                Side::Incoming => incoming,
                Side::Both => return Err(bad_request("Only one of the two files can be taken")),
            };
            if has(&stages, stage) {
                let to = keep::write_out(repo, None, Some(stage), &[&path], &staging).await?;
                let to = to.join(os(&path));
                keep::like(Some(&on_disk), &to)?;
                Some(Some(to))
            } else {
                Some(None)
            }
        }
    };
    let keeping = keep::keep(repo, [path.clone()], KeptWhen::Solved, digest(repo)).await?;
    let result = async {
        if !is_same() || !keeping.is_fresh(repo) {
            return Err(stale());
        }
        if let Some(new) = new {
            let change = keeping.change(&path, new)?;
            keep::replace_files(repo, staging, vec![change]).await?;
        }
        Ok(())
    };
    if let Err(e) = result.await {
        keeping.forget(repo).await;
        return Err(e);
    }
    let is_there = fs::symlink_metadata(&on_disk).is_ok_and(|meta| !meta.is_dir());
    let result = mark(repo, &path, is_there).await;
    let id = keeping.seal(repo).await?;
    result.map(|()| id)
}

/// Like `git add`: tells git that the conflict is solved.
async fn mark(repo: &Repo, path: &[u8], is_there: bool) -> Result<(), ApiFailure> {
    let how = if is_there { "--add" } else { "--force-remove" };
    let mut tries = 0;
    loop {
        let args = ["update-index", how, "-z", "--stdin"];
        match repo.git.read(None, args, [path, b"\0"].concat()).await {
            Err(_) if tries < INDEX_TRIES => tries += 1,
            result => return result.map(drop),
        }
        sleep(INDEX_PAUSE).await;
    }
}

fn command_of(kind: MergeKind) -> Option<&'static str> {
    Some(match kind {
        MergeKind::Merge => "merge",
        MergeKind::Rebase => "rebase",
        MergeKind::CherryPick => "cherry-pick",
        MergeKind::Revert => "revert",
        MergeKind::Patches => "am",
        MergeKind::Loose => return None,
    })
}

async fn end(
    State(state): State<Shared>,
    Path(name): Path<String>,
    wanted: Result<Json<FinishRequest>, JsonRejection>,
) -> Result<Json<Discarding>, Stopped> {
    let wanted = body(wanted)?;
    let git = git_in(&state, name).await?;
    let shared = Shared::clone(&state);
    let work = async move {
        let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
        let place = repo.place().await?;
        let (kind, incoming) = unfinished(&repo).ok_or_else(stale)?;
        if (kind, &place.head) != (wanted.kind, &wanted.head) {
            return Err(stale().into());
        }
        let command = command_of(kind).ok_or_else(stale)?;
        let (id, warning) = if wanted.stop {
            (stop(&repo, command, incoming.as_deref()).await?, None)
        } else {
            (
                None,
                go_on(&repo, kind, command, wanted.anyway.as_deref()).await?,
            )
        };
        // The branch may be another one than during a rebase.
        shared.notify(DashboardEvent::FoldersChanged);
        Ok(Discarding {
            id,
            warning,
            changes: changes(&repo).await?,
        })
    };
    finish(&state, work).await.map(Json)
}

/// Those that were in conflict in this merge, as long as nobody has cleared that.
async fn were_in_conflict(repo: &Repo) -> Result<Vec<Vec<u8>>, ApiFailure> {
    let args = ["ls-files", "--resolve-undo", "-z"];
    let out = repo.git.read(None, args, Vec::new()).await?;
    let paths = parts(&out).filter_map(|line| line.splitn(2, |&b| b == b'\t').nth(1));
    let mut paths: Vec<_> = paths.map(<[u8]>::to_vec).collect();
    paths.dedup();
    Ok(paths)
}

/// `git add` takes a file with marks for solved, and an agent may have used it too early.
async fn check_staged(repo: &Repo) -> Result<(), ApiFailure> {
    let paths = were_in_conflict(repo).await?.into_iter();
    let paths: Vec<String> = paths.filter_map(|p| String::from_utf8(p).ok()).collect();
    if paths.is_empty() {
        return Ok(());
    }
    let staged = keep::staged(repo, &paths).await?;
    for (path, staged) in paths.iter().zip(staged) {
        let [(mode, object, _)] = &staged[..] else {
            continue;
        };
        if mode == "160000" {
            continue;
        }
        // The rest of a larger one is not worth the wait.
        let args = ["cat-file", "blob", object];
        let text = repo.git.read_some(None, args, MAX_READ).await?.out;
        let marks = read_marks(&lines_of(&text));
        if !text.contains(&0) && marks.is_some_and(|parts| parts.len() > 1) {
            return Err(bad_request(&format!(
                "{path} still has marks of a conflict in it, though it was marked as solved. \
                 Edit it and use git add in the terminal, or ask the agent."
            )));
        }
    }
    Ok(())
}

/// Answers with what the user has to know though it went well.
async fn go_on(
    repo: &Repo,
    kind: MergeKind,
    command: &str,
    anyway: Option<&str>,
) -> Result<Option<String>, Stopped> {
    if !unmerged(repo).await?.is_empty() {
        return Err(bad_request("Some files are still in conflict").into());
    }
    check_staged(repo).await?;
    // Nothing is left of this commit, and git would only ask what to do about it. Skipping it in a
    // rebase resets all files, but most rebases go on by themselves.
    let may_skip = match kind {
        MergeKind::Merge => false,
        MergeKind::CherryPick | MergeKind::Revert => true,
        _ => {
            let args = ["diff-files", "--quiet", "--ignore-submodules", "--"];
            !repo.git_dir.join("rebase-merge").exists()
                && repo.git.read_some(None, args, 1024).await?.is_ok()
        }
    };
    let is_empty = may_skip && {
        let args = ["diff-index", "--cached", "--quiet", "HEAD", "--"];
        repo.git.read_some(None, args, 1024).await?.is_ok()
    };
    let note = match is_empty {
        true => None,
        false => check_secrets(repo, None, Vec::new(), anyway).await?.0,
    };
    let before = digest(repo);
    let mut git = repo.git.plain();
    git.args([command, if is_empty { "--skip" } else { "--continue" }]);
    let ran = run(git, Vec::new(), COMMIT_LIMIT, 0).await?;
    // Of several commits, the next one may be in conflict as well. That is no failure.
    let is_next = digest(repo) != before || !unmerged(repo).await?.is_empty();
    if !ran.is_ok() && !is_next {
        return Err(failure(ran.words()).into());
    }
    Ok(note)
}

/// Goes back to before it. git leaves alone what it has not touched itself.
async fn stop(
    repo: &Repo,
    command: &str,
    incoming: Option<&str>,
) -> Result<Option<String>, ApiFailure> {
    let paths = work_in_merge(repo, incoming).await?;
    let keeping = match paths.is_empty() {
        true => None,
        false => Some(keep::keep(repo, paths, KeptWhen::Stopped, digest(repo)).await?),
    };
    let before = digest(repo);
    if keeping.as_ref().is_some_and(|kept| !kept.is_fresh(repo)) {
        if let Some(keeping) = keeping {
            keeping.forget(repo).await;
        }
        return Err(stale());
    }
    let mut git = repo.git.plain();
    git.args([command, "--abort"]);
    let ran = run(git, Vec::new(), COMMIT_LIMIT, 0).await?;
    if !ran.is_ok() {
        if let Some(keeping) = keeping {
            // It may have come halfway.
            if keeping.is_fresh(repo) && digest(repo) == before {
                keeping.forget(repo).await;
            } else {
                keeping.seal(repo).await?;
            }
        }
        return Err(failure(ran.words()));
    }
    match keeping {
        Some(keeping) => keeping.seal(repo).await.map(Some),
        None => Ok(None),
    }
}

/// Files that somebody may have worked on since the merge began: those that are neither as in
/// one of the two commits nor as git has staged them.
async fn work_in_merge(repo: &Repo, incoming: Option<&str>) -> Result<Vec<Vec<u8>>, ApiFailure> {
    let differ = async |args: &[&str]| -> Result<Vec<Vec<u8>>, ApiFailure> {
        let how = ["--name-only", "--no-renames", "--ignore-submodules", "-z"];
        let args = [args, &how, &["--"]].concat();
        // The commit goes before the end of the options, so it cannot be last.
        let out = repo.git.read(None, args, Vec::new()).await?;
        Ok(parts(&out).map(<[u8]>::to_vec).collect())
    };
    let mut paths = differ(&["diff-files"]).await?;
    let mut merged = differ(&["diff-index", "--cached", "HEAD"]).await?;
    if let Some(incoming) = incoming {
        let other = differ(&["diff-index", "--cached", incoming]).await?;
        let other: std::collections::HashSet<_> = other.into_iter().collect();
        merged.retain(|path| other.contains(path));
    }
    paths.extend(merged);
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Brings in what the remote has, when both sides have new commits. Conflicts are no failure:
/// the answer shows them.
async fn merge(
    State(state): State<Shared>,
    Path(name): Path<String>,
    wanted: Result<Json<BranchRequest>, JsonRejection>,
) -> Reply<Changes> {
    let wanted = body(wanted)?;
    let git = git_in(&state, name).await?;
    let work = async move {
        let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
        let place = repo.place().await?;
        if place.branch != wanted.branch {
            return Err(stale());
        }
        if let Some(what) = repo.unfinished() {
            return Err(bad_request(&format!("{what} is in progress")));
        }
        let Some(branch) = &place.branch else {
            return Err(bad_request("There is no branch to merge into"));
        };
        let upstream = upstream(&repo, branch).await?;
        let there = upstream.and_then(|upstream| Some((upstream.known?, upstream.short)));
        let (there, short) = there.ok_or_else(|| bad_request("This branch has no upstream yet"))?;
        if push_state(&repo, Some(branch), place.head.as_deref())
            .await?
            .behind
            == 0
        {
            return changes(&repo).await;
        }
        let mut command = repo.git.plain();
        // git would name the reference in full.
        let message = format!("Merge remote-tracking branch '{short}'");
        command.args([
            "merge",
            "--no-edit",
            "--no-autostash",
            "-m",
            &message,
            &there,
        ]);
        let ran = run(command, Vec::new(), COMMIT_LIMIT, 0).await?;
        if !ran.is_ok() && repo.unfinished().is_none() {
            return Err(failure(ran.words()));
        }
        changes(&repo).await
    };
    finish(&state, work).await.map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "a\r\n<<<<<<< HEAD\nx\n||||||| base\no\n=======\ny\n>>>>>>> side\nb\n\
                        <<<<<<< HEAD\n=======\nz\n>>>>>>> side\n";

    #[test]
    fn marks_and_choices() {
        let take = |choices: &[Side], is_swapped| {
            let text = solved(TEXT.as_bytes(), choices, is_swapped);
            String::from_utf8(text.unwrap_or_else(|e| panic!("{e:?}"))).unwrap()
        };
        use Side::*;
        assert_eq!(take(&[This, This], false), "a\r\nx\nb\n");
        assert_eq!(take(&[Incoming, Both], false), "a\r\ny\nb\nz\n");
        assert_eq!(take(&[Both, Incoming], true), "a\r\ny\nx\nb\n");
        assert!(solved(TEXT.as_bytes(), &[This], false).is_err());
        assert!(solved(b"a\n", &[], false).is_err());
    }

    #[test]
    fn broken_marks() {
        let is_ok = |text: &str| read_marks(&lines_of(text.as_bytes())).is_some();
        assert!(is_ok("Title\n=======\ntext\n<<<<<<<<< x\n"));
        assert!(!is_ok("<<<<<<< a\nx\n"));
        assert!(!is_ok("x\n>>>>>>> a\n"));
        assert!(!is_ok("<<<<<<< a\nT\n=======\n=======\nx\n>>>>>>> b\n"));
        assert!(!is_ok("<<<<<<< a\n<<<<<<< b\n=======\n>>>>>>> b\n"));
    }
}
