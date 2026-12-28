//! Making files as they are in the last commit, all of them or by blocks, and taking that back.

use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    routing::{get, post},
};
use protocol::{
    BringBack, BroughtBack, ChangeKind, DiscardRequest, Discarding, Kept, KeptWhen, PickedFile,
};

use super::{
    READERS, body, changes, conflicts, enter, finish,
    git::failure,
    git_in,
    keep::{self, Keeping, Staged, Staging, cannot},
    no_repository, os,
    parts::{self, Choice},
    snapshot::{Entry, Place, Repo, Snapshot},
    stale,
};
use crate::{
    routes::{ApiFailure, Reply, bad_request},
    safe_fs,
    state::Shared,
};

pub fn router() -> Router<Shared> {
    Router::new()
        .route("/api/folders/{name}/changes/discard", post(discard))
        .route("/api/folders/{name}/changes/discarded", get(list))
        .route("/api/folders/{name}/changes/bring-back", post(bring_back))
}

async fn list(State(state): State<Shared>, Path(name): Path<String>) -> Reply<Vec<Kept>> {
    let git = git_in(&state, name).await?;
    let _slot = READERS.acquire().await.map_err(|_| no_repository())?;
    let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
    keep::list(&repo).await.map(Json)
}

async fn bring_back(
    State(state): State<Shared>,
    Path(name): Path<String>,
    wanted: Result<Json<BringBack>, JsonRejection>,
) -> Reply<BroughtBack> {
    let wanted = body(wanted)?;
    let git = git_in(&state, name).await?;
    let work = async move {
        let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
        let during = conflicts::digest(&repo);
        let newer = keep::bring_back(&repo, &wanted.id, wanted.replace, during).await?;
        Ok(BroughtBack {
            newer,
            changes: changes(&repo).await?,
        })
    };
    finish(&state, work).await.map(Json)
}

async fn discard(
    State(state): State<Shared>,
    Path(name): Path<String>,
    wanted: Result<Json<DiscardRequest>, JsonRejection>,
) -> Reply<Discarding> {
    let wanted = body(wanted)?;
    if wanted.files.is_empty() {
        return Err(bad_request("No file is chosen"));
    }
    let git = git_in(&state, name).await?;
    let work = async move {
        let repo = Repo::open(&git).await?.ok_or_else(no_repository)?;
        if let Some(what) = repo.unfinished() {
            return Err(bad_request(&format!("{what} is in progress")));
        }
        let place = repo.place().await?;
        if (&place.branch, &place.head) != (&wanted.branch, &wanted.head) {
            return Err(stale());
        }
        let (id, warning) = make(&repo, &place, &wanted.files).await?;
        tracing::info!("discarded changes of {} files", wanted.files.len());
        Ok(Discarding {
            id: Some(id),
            warning,
            changes: changes(&repo).await?,
        })
    };
    finish(&state, work).await.map(Json)
}

/// Whether nothing of the file is left to choose from. A new or deleted file is one block.
fn is_whole(choice: &Choice<'_>) -> bool {
    let kind = choice.entry.file.kind;
    choice.is_whole() || matches!(kind, ChangeKind::Added | ChangeKind::Deleted)
}

fn refuse(entry: &Entry) -> Option<ApiFailure> {
    let is_other = entry.is_submodule || entry.file.blocked.is_some();
    is_other.then(|| bad_request(&format!("{} cannot be discarded here", entry.file.path)))
}

async fn make(
    repo: &Repo,
    place: &Place,
    wanted: &[PickedFile],
) -> Result<(String, Option<String>), ApiFailure> {
    let snapshot = Snapshot::take(repo, place, None).await?;
    let choices = parts::choose(repo, &snapshot, wanted).await?;
    if let Some(failure) = choices.iter().find_map(|choice| refuse(choice.entry)) {
        return Err(failure);
    }
    let (whole, partly): (Vec<_>, Vec<_>) = choices.iter().partition(|choice| is_whole(choice));

    let staging = Staging::new(repo)?;
    // Where the last commit has a file: for one with another name now, that is the old name.
    let bases = whole.iter().filter(|choice| choice.entry.base().is_some());
    let bases: Vec<&[u8]> = bases
        .map(|c| c.entry.from.as_ref().unwrap_or(&c.entry.path).as_slice())
        .collect();
    let index = snapshot.index();
    let base = keep::write_out(repo, Some(&index), None, &bases, &staging).await?;
    let entries: Vec<&Entry> = partly.iter().map(|choice| choice.entry).collect();
    snapshot.stage(repo, place, &entries).await?;
    let mut narrowed = Vec::new();
    for (n, choice) in partly.iter().enumerate() {
        let to = staging.path(&format!("part-{n}"));
        narrowed.push((
            choice.entry,
            narrow(repo, &snapshot, choice, &to).await?,
            to,
        ));
    }

    let mut paths = Vec::new();
    for choice in &choices {
        paths.push(choice.entry.path.clone());
        if is_whole(choice) {
            paths.extend(choice.entry.from.clone());
        }
    }
    let keeping = keep::keep(repo, paths, KeptWhen::Discarded, None).await?;
    let result = async {
        // What was kept just now is what was shown.
        for choice in &choices {
            if !choice.entry.is_unchanged(repo).await {
                return Err(stale());
            }
        }
        if repo.place().await? != *place || !keeping.is_fresh(repo) {
            return Err(stale());
        }
        let mut files = Vec::new();
        for choice in &whole {
            let entry = choice.entry;
            let from = entry.from.as_ref().unwrap_or(&entry.path);
            let new = entry.base().map(|_| base.join(os(from)));
            if let Some(new) = &new {
                keep::like(Some(&repo.top.join(os(&entry.path))), new)?;
            }
            if entry.from.is_some() {
                files.push(keeping.change(&entry.path, None)?);
            }
            files.push(keeping.change(from, new)?);
        }
        for (entry, _, new) in &narrowed {
            keep::like(Some(&repo.top.join(os(&entry.path))), new)?;
            files.push(keeping.change(&entry.path, Some(new.clone()))?);
        }
        keep::replace_files(repo, staging, files).await
    };
    if let Err(e) = result.await {
        keeping.forget(repo).await;
        return Err(e);
    }

    let mut lines = Vec::new();
    for choice in &whole {
        lines.extend(unstage(choice.entry, &keeping, place.base.len()));
    }
    for (entry, objects, _) in &narrowed {
        // Staged as a whole, it is so without the block. Staged in part, it stays as it is.
        if let [(mode, object, stage)] = &keeping.staged(&entry.path)[..]
            && *object == objects.0
        {
            let now = vec![(mode.clone(), objects.1.clone(), stage.clone())];
            lines.extend(keep::entries(&entry.path, &now, place.base.len()));
        }
    }
    let mut warning = None;
    if !lines.is_empty()
        && let Err(e) = enter(repo, lines).await
    {
        warning = Some(format!(
            "The changes are discarded, but git's index still has them: {}",
            e.1
        ));
    }
    Ok((keeping.seal(repo).await?, warning))
}

/// Takes a discarded file out of what the user has staged. Lines for the index; none if it is
/// not staged.
fn unstage(entry: &Entry, keeping: &Keeping, len: usize) -> Vec<u8> {
    let base: Staged = entry
        .base()
        .into_iter()
        .map(|(mode, object)| (mode.to_owned(), object.to_owned(), "0".to_owned()))
        .collect();
    let mut lines = Vec::new();
    let mut set = |path: &[u8], wanted: Staged| {
        if *keeping.staged(path) != wanted || wanted.is_empty() {
            lines.extend(keep::entries(path, &wanted, len));
        }
    };
    match &entry.from {
        Some(from) => {
            set(from, base);
            set(&entry.path, Vec::new());
        }
        None => set(&entry.path, base),
    }
    lines
}

/// Writes a file without the chosen blocks, with the filters that the repository has for it.
/// Returns the objects of the whole file and of this one.
async fn narrow(
    repo: &Repo,
    snapshot: &Snapshot,
    choice: &Choice<'_>,
    to: &std::path::Path,
) -> Result<(String, String), ApiFailure> {
    let entry = choice.entry;
    let (_, now) = parts::staged(repo, &snapshot.index(), &entry.path).await?;
    let (_, old) = entry.base().ok_or_else(stale)?;
    let (old, new) = (
        parts::read(repo, old).await?,
        parts::read(repo, &now).await?,
    );
    let content = choice.assemble(&old, &new, false)?;
    let object = parts::write(repo, content.clone()).await?;

    let on_disk = safe_fs::read(&repo.top.join(os(&entry.path)), u64::MAX).map_err(cannot)?;
    let mut path = std::ffi::OsString::from("--path=");
    path.push(os(&entry.path));
    let filtered = async |object: &str| {
        let args = [
            "cat-file".into(),
            "--filters".into(),
            path.clone(),
            object.into(),
        ];
        repo.git.read(None, args, Vec::new()).await
    };
    let content = if filtered(&now).await? == on_disk {
        filtered(&object).await?
    } else if new == on_disk {
        content
    } else {
        return Err(failure(format!(
            "git changes the line ends or the content of {} when it is committed. Discard the \
             whole file, or edit it.",
            entry.file.path
        )));
    };
    std::fs::write(to, content).map_err(cannot)?;
    // Whether it can be run is taken from its new mode.
    let mode = std::fs::symlink_metadata(repo.top.join(os(&entry.path))).map_err(cannot)?;
    std::fs::set_permissions(to, mode.permissions()).map_err(cannot)?;
    Ok((now, object))
}
