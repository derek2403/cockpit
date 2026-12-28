//! Pictures and documents that an agent names in a chat. Most of them lie in a temporary folder outside
//! the home folder, or are named without their folder, so they have to be looked for.

use super::*;
use crate::{folders, routes::session_id};
use base64::{Engine, engine::general_purpose::STANDARD};
use protocol::{Agent, ImageKind};
use std::{
    collections::VecDeque,
    io::{Read, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
};
use uuid::Uuid;

const MAX_PICTURE: u64 = 20 << 20;
/// How much of the end of a chat is searched for the full path of a picture.
const MAX_HISTORY: u64 = 64 << 20;
const MAX_WALK: usize = 60_000;

#[derive(Deserialize)]
pub struct PictureQuery {
    folder: String,
    name: String,
}

/// `GET /api/sessions/{id}/picture`: a data URL.
pub async fn picture(
    State(state): State<Shared>,
    axum::extract::Path(id): axum::extract::Path<String>,
    query: Result<Query<PictureQuery>, QueryRejection>,
) -> Reply<String> {
    let PictureQuery { folder, name } = parsed(query)?;
    let id = session_id(&id)?;
    let cwd = crate::routes::resolve(&state, &folder).await?;
    work(move || {
        let found = find(&state, &cwd, id, &name).ok_or_else(|| {
            bad_request(
                "This picture is no longer on the Mac, or it was never saved. The Mac clears \
                 temporary files after a while.",
            )
        })?;
        Area::new(&state).picture(&found)
    })
    .await
    .map(Json)
}

/// `GET /api/sessions/{id}/page`: where a page or another document is, which is then opened as other files are.
pub async fn page(
    State(state): State<Shared>,
    axum::extract::Path(id): axum::extract::Path<String>,
    query: Result<Query<PictureQuery>, QueryRejection>,
) -> Reply<String> {
    let PictureQuery { folder, name } = parsed(query)?;
    if !is_document(&name) {
        return Err(bad_request("This is no document to look for"));
    }
    let id = session_id(&id)?;
    let cwd = crate::routes::resolve(&state, &folder).await?;
    work(move || {
        let found = find(&state, &cwd, id, &name).ok_or_else(|| {
            bad_request(
                "This file is no longer on the Mac, or it was never saved. The Mac clears \
                 temporary files after a while.",
            )
        })?;
        let real = Area::new(&state).readable(&found)?;
        Ok(Json(real.to_string_lossy().into_owned()))
    })
    .await
}

fn find(state: &AppState, cwd: &Path, id: Uuid, name: &str) -> Option<PathBuf> {
    let exists = |path: &PathBuf| path.is_file();
    let home = &state.config.home;
    if let Some(rest) = name.strip_prefix("~/") {
        return Some(home.join(rest)).filter(exists);
    }
    // An absolute path stays what it is.
    let direct = cwd.join(name);
    if direct.is_file() || name.starts_with('/') {
        return Some(direct).filter(exists);
    }
    let name = name.trim_start_matches("./");
    let said = history(state, cwd, id).and_then(|path| tail(&path).ok());
    let said = said.map(|text| paths(&text, name)).unwrap_or_default();
    said.into_iter().find(exists).or_else(|| walk(cwd, name))
}

/// The file with the messages of this chat.
fn history(state: &AppState, cwd: &Path, id: Uuid) -> Option<PathBuf> {
    let Some(chat) = state.chats.get(id).filter(|c| c.agent == Agent::Codex) else {
        let mut files = folders::session_files(state, cwd).into_iter();
        return files.find(|file| file.id == id).map(|file| file.path);
    };
    let ending = format!("-{}.jsonl", chat.thread?);
    let mut dirs = vec![(state.config.codex_home().join("sessions"), 0)];
    while let Some((dir, depth)) = dirs.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let kind = entry.file_type().ok()?;
            // By year, month and day.
            if kind.is_dir() && depth < 3 {
                dirs.push((entry.path(), depth + 1));
            } else if kind.is_file() && entry.file_name().to_string_lossy().ends_with(&ending) {
                return Some(entry.path());
            }
        }
    }
    None
}

fn tail(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(MAX_HISTORY)))?;
    let mut raw = Vec::new();
    file.take(MAX_HISTORY).read_to_end(&mut raw)?;
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

/// Every absolute path in the text that ends with this name, the last one first.
fn paths(text: &str, name: &str) -> Vec<PathBuf> {
    let name = format!("/{name}");
    let is_edge =
        |c: char| c.is_whitespace() || c.is_control() || "\"'`<>()[]{}|;,=\\*:".contains(c);
    let mut found = Vec::new();
    for (at, _) in text.rmatch_indices(&name) {
        let end = at + name.len();
        let goes_on = |c: char| c.is_alphanumeric() || "_-/".contains(c);
        if text[end..].starts_with(goes_on) {
            continue;
        }
        let before = &text[..at];
        let start = before
            .char_indices()
            .rev()
            .take(1024)
            .find(|(_, c)| is_edge(*c));
        let start = start.map_or(0, |(i, c)| i + c.len_utf8());
        let path = PathBuf::from(&text[start..end]);
        if path.is_absolute() && !found.contains(&path) {
            found.push(path);
            if found.len() == 100 {
                break;
            }
        }
    }
    found
}

/// The newest file of this name in the project; folders near the top come first.
fn walk(root: &Path, name: &str) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    let mut dirs = VecDeque::from([root.to_owned()]);
    let mut left = MAX_WALK;
    while let Some(dir) = dirs.pop_front() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            left = left.saturating_sub(1);
            if left == 0 {
                return best.map(|(_, path)| path);
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if !matches!(entry.file_name().to_str(), Some("node_modules" | ".git")) {
                    dirs.push_back(path);
                }
            } else if kind.is_file()
                && path.ends_with(name)
                && let Ok(at) = entry.metadata().and_then(|meta| meta.modified())
                && best.as_ref().is_none_or(|(newest, _)| at > *newest)
            {
                best = Some((at, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

impl Area<'_> {
    fn picture(&self, path: &Path) -> Result<String, ApiFailure> {
        let real = path.canonicalize().map_err(|e| failed(&e))?;
        if !TEMPORARY.iter().any(|dir| real.starts_with(dir)) {
            self.reach(&real)?;
        }
        self.refuse_secret(&real)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
            .open(&real)
            .map_err(|e| failed(&e))?;
        let meta = file.metadata().map_err(|e| failed(&e))?;
        if !meta.is_file() || meta.len() > MAX_PICTURE {
            return Err(bad_request("This picture is too large to show here"));
        }
        let mut raw = Vec::new();
        file.take(MAX_PICTURE)
            .read_to_end(&mut raw)
            .map_err(|e| failed(&e))?;
        let mime = mime(&real, &raw).ok_or_else(|| bad_request("This file is not a picture"))?;
        Ok(format!("data:{mime};base64,{}", STANDARD.encode(raw)))
    }
}

/// By what is in it, so that nothing else can be read this way.
fn mime(path: &Path, raw: &[u8]) -> Option<&'static str> {
    if let Some(kind) = ImageKind::sniff(raw) {
        return Some(kind.mime());
    }
    // In an <img> it runs no scripts and loads nothing.
    let is_svg = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"));
    let start = str::from_utf8(raw)
        .ok()?
        .trim_start_matches('\u{feff}')
        .trim_start();
    let is_markup =
        start.starts_with("<svg") || start.starts_with("<?xml") || start.starts_with("<!");
    (is_svg && is_markup && start.contains("<svg")).then_some("image/svg+xml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_full_path_of_a_name_comes_first() {
        let text = r#"{"a":"/tmp/one/x.png"} saved (/tmp/two/x.png). /tmp/x.png.bak /tmp/ax.png ../b/x.png /tmp/one/x.png"#;
        let found = paths(text, "x.png");
        assert_eq!(
            found,
            ["/tmp/one/x.png", "/tmp/x.png", "/tmp/two/x.png"].map(PathBuf::from)
        );
        assert_eq!(paths(text, "two/x.png"), [PathBuf::from("/tmp/two/x.png")]);
    }

    #[test]
    fn only_pictures_count() {
        let mime = |name: &str, raw: &str| mime(Path::new(name), raw.as_bytes());
        assert_eq!(mime("a.svg", "<?xml?><svg/>"), Some("image/svg+xml"));
        assert_eq!(mime("a.txt", "<svg/>"), None);
        assert_eq!(mime("a.svg", "KEY=<svg"), None);
        assert_eq!(mime("a.png", "KEY=1"), None);
    }
}
