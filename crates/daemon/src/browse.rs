//! What the dialog for opening a folder shows.

use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

use protocol::{Listing, Place};

use crate::{folders, state::AppState};

const MAX_RECENT: usize = 8;

/// The folders in `path`, or in `WATCH_ROOT` along with the recent projects. Blocking.
pub fn list(state: &AppState, path: Option<&Path>) -> Result<Listing, String> {
    let (home, start) = state.opened.places();
    let here = match path {
        Some(path) => state.opened.reach(path).ok_or("There is no such folder")?,
        None => start.to_path_buf(),
    };
    let open: HashSet<PathBuf> = state.opened.paths().into_iter().collect();
    let place = |name: String, path: &Path| Place {
        name,
        path: path.to_string_lossy().into_owned(),
        is_open: open.contains(path),
    };

    let entries = fs::read_dir(&here).map_err(|e| match e.kind() {
        // What macOS answers until the user has allowed it, for Documents and the like.
        io::ErrorKind::PermissionDenied => crate::config::host_text(
            state.config.host,
            "macOS does not let the daemon look into this folder",
        ),
        _ => format!("This folder cannot be read: {e}"),
    })?;
    let mut inside: Vec<Place> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_type()
                .is_ok_and(|t| t.is_dir() || t.is_symlink())
        })
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let real = (!name.starts_with('.')).then(|| state.opened.permit(&entry.path()))??;
            Some(place(name, &real))
        })
        .collect();
    inside.sort_by_cached_key(|folder| folder.name.to_lowercase());

    let mut crumbs: Vec<Place> = here
        .ancestors()
        .take_while(|path| path.starts_with(home))
        .map(|path| {
            let name = path.file_name().filter(|_| path != home);
            let name = name.map_or("Home".into(), |name| name.to_string_lossy().into_owned());
            place(name, path)
        })
        .collect();
    crumbs.reverse();

    let recent = match path {
        Some(_) => Vec::new(),
        None => recent(state)
            .into_iter()
            .filter(|path| !open.contains(path))
            .take(MAX_RECENT)
            .map(|path| place(folders::last_part(&path), &path))
            .collect(),
    };
    Ok(Listing {
        crumbs,
        folders: inside,
        recent,
    })
}

/// The projects that Claude Code knows and has chats of, the last used first.
fn recent(state: &AppState) -> Vec<PathBuf> {
    let mut projects: Vec<_> = state
        .trust
        .known_projects()
        .iter()
        .filter_map(|path| state.opened.permit(Path::new(path)))
        .collect::<HashSet<_>>()
        .into_iter()
        .filter_map(|path| {
            let sessions = folders::session_files(state, &path);
            Some((sessions.iter().map(|s| s.modified).max()?, path))
        })
        .collect();
    projects.sort_unstable();
    projects.into_iter().rev().map(|(_, path)| path).collect()
}
