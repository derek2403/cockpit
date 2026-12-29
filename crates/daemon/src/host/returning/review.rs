//! Each decision travels with the journal entry for the corresponding
//! exchange. A restart must never reconstruct it from already replaced files.
use super::*;
use crate::{safe_fs, state::Shared};
use axum::{body::Body, http::header, response::IntoResponse};
use install::Exchange;
use std::collections::BTreeMap;
use tokio_util::io::ReaderStream;

#[derive(Serialize, Deserialize)]
pub(super) struct Export {
    pub id: String,
    pub path: PathBuf,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Item {
    #[serde(default)]
    pub unchanged: bool,
    pub action: String,
    pub locations: Vec<String>,
    pub entries: Vec<String>,
    exports: Vec<Export>,
}

pub(super) type Report = BTreeMap<String, Item>;

impl Item {
    pub(super) fn new(action: impl Into<String>) -> Self {
        Self {
            action: action.into(),
            ..Self::default()
        }
    }

    pub(super) fn download(&mut self, path: PathBuf) {
        self.exports.push(Export {
            id: Uuid::new_v4().to_string(),
            path,
        });
    }

    pub(super) fn backups(&mut self, home: &Path, changes: &[Exchange]) {
        for c in changes.iter().filter(|c| c.before.is_some()) {
            self.locations.push(format!(
                "Previous Mac {} — ~/{}",
                c.rel.display(),
                c.stage.strip_prefix(home).unwrap().display()
            ));
        }
    }

    pub(super) fn incoming(&mut self, home: &Path, source: &Path, part: &Part) {
        let path = match part {
            Part::Project(p) | Part::Chat(p) | Part::State(p) => p.as_path(),
            Part::Codex => Path::new(".codex"),
        };
        self.locations.push(format!(
            "Server copy — ~/{}/{}",
            source.strip_prefix(home).unwrap().display(),
            path.display()
        ));
    }
}

async fn current(state: Shared) -> Result<Report, ApiFailure> {
    let web = Web::Active(state);
    let role = web
        .role
        .as_ref()
        .filter(|r| r.active == HostKind::Mac && web.config.role_file.is_some())
        .ok_or_else(|| refuse("There is no return to review."))?;
    let path = journal(&web);
    let j = blocking(move || read_json::<Journal>(&path))
        .await?
        .map_err(failed)?
        .filter(|j| !j.confirmed && j.activate.as_ref() == Some(role))
        .ok_or_else(|| refuse("There is no return to review."))?;
    Ok(j.results)
}

pub(crate) async fn results(State(state): State<Shared>) -> Reply<Report> {
    Ok(Json(current(state).await?))
}

// Only opaque IDs from the current report. Never accept a filesystem path
// from a browser, or follow a symlink substituted after the exchange.
pub(crate) async fn export(
    State(state): State<Shared>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<impl IntoResponse, ApiFailure> {
    let home = state.config.home.canonicalize().map_err(failed)?;
    let path = current(state)
        .await?
        .into_values()
        .flat_map(|item| item.exports)
        .find(|entry| entry.id == id)
        .ok_or_else(|| refuse("Unknown return export."))?
        .path;
    let valid = (path.starts_with(".claude/projects")
        && path.extension().is_some_and(|s| s == "md"))
        || (path.starts_with(".cockpit/standby/incoming")
            && path.extension().is_some_and(|s| s == "jsonl"));
    if !valid
        || !path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return Err(refuse("Invalid return export."));
    }
    let file = safe_fs::open(&home.join(path)).map_err(failed)?;
    if !file.metadata().map_err(failed)?.is_file() {
        return Err(refuse("Missing return export."));
    }
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CONTENT_DISPOSITION, "attachment"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(ReaderStream::new(tokio::fs::File::from_std(file))),
    ))
}
