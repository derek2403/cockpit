//! Cloning a repository into `WATCH_ROOT` and opening it. That says nothing about trust, not
//! even if an earlier folder of that name was trusted.

use std::time::Duration;

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
};
use protocol::{CloneRepo, DashboardEvent, FolderInfo, OpenFolder};
use tokio::sync::Semaphore;

use super::git::{Git, failure, run};
use crate::{
    folders, opened,
    routes::{ApiFailure, Reply, bad_request, blocking, not_open, not_saved},
    state::Shared,
};

const LIMIT: Duration = Duration::from_secs(30 * 60);
const MAX_URL: usize = 2_000;
static CLONES: Semaphore = Semaphore::const_new(2);

/// Goes on when the client goes away, as an iPad does that is put to sleep.
pub async fn clone(
    State(state): State<Shared>,
    body: Result<Json<CloneRepo>, JsonRejection>,
) -> Reply<FolderInfo> {
    let Json(wanted) = body.map_err(|e| ApiFailure(e.status(), e.body_text()))?;
    let source = Source::parse(&wanted.url).ok_or_else(|| {
        bad_request(
            "This is not the address of a repository. Use one like https://github.com/owner/name, \
             git@github.com:owner/name.git or owner/name",
        )
    })?;
    let permit = CLONES.try_acquire().map_err(|_| {
        ApiFailure(
            StatusCode::TOO_MANY_REQUESTS,
            "Two repositories are being cloned already".into(),
        )
    })?;
    let task = state.tasks.spawn({
        let state = state.clone();
        async move {
            let _permit = permit;
            make(&state, source).await
        }
    });
    task.await.map_err(|_| failure("The daemon is stopping"))?
}

async fn make(state: &Shared, source: Source) -> Reply<FolderInfo> {
    let root = state.opened.places().1.to_path_buf();
    let target = root.join(&source.name);
    if target.symlink_metadata().is_ok() {
        return Err(failure(format!(
            "There already is a \u{201c}{}\u{201d} in {}. Open that folder instead.",
            source.name,
            folders::last_part(&root)
        )));
    }
    let git = Git::find(state, &root)?;
    let mut command = git.remote().await?;
    command
        .args(["clone", "--quiet", "--", &source.url])
        .arg(&target);
    state.work().await?;
    // Before anything is there, so that no failure in between leaves it trusted.
    let shared = state.clone();
    let name = source.name.clone();
    blocking(move || shared.trust.doubt(&root.canonicalize()?.join(name)))
        .await?
        .map_err(|e| {
            let ApiFailure(status, _) = not_saved("trusted.json", &e);
            let words = "Nothing was cloned, as cockpit cannot save that you have yet to trust it";
            ApiFailure(status, words.into())
        })?;
    let ran = run(command, Vec::new(), LIMIT, 0).await?;
    if !ran.is_ok() {
        return Err(failure(ran.words()));
    }
    tracing::info!("cloned a repository");
    let shared = state.clone();
    let info = blocking(move || {
        let path = target.to_string_lossy().into_owned();
        let folder = shared.opened.open(&OpenFolder::Path(path))?;
        Ok(folders::describe(&shared, &folder.name))
    })
    .await?
    .map_err(|refusal| match refusal {
        opened::Refusal::NotAllowed => failure("It was cloned, but the folder cannot be opened"),
        opened::Refusal::Io(e) => not_saved("folders.json", &e),
    })?;
    state.notify(DashboardEvent::FoldersChanged);
    info.map(Json).ok_or_else(not_open)
}

/// What to clone, and the name of the new folder.
#[derive(Debug, PartialEq)]
struct Source {
    url: String,
    name: String,
}

impl Source {
    /// Only addresses of other machines, and nothing that git takes for an option or a helper.
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let text = text.strip_prefix("git clone ").unwrap_or(text).trim();
        let is_odd = |c: char| c.is_whitespace() || c.is_control() || c == '\\';
        if text.len() > MAX_URL || text.starts_with('-') || text.contains(is_odd) {
            return None;
        }
        let url = if let Some((scheme, rest)) = text.split_once("://") {
            let is_known = ["https", "http", "ssh", "git"].contains(&scheme);
            let (host, path) = rest.split_once('/')?;
            if !is_known
                || path.is_empty()
                || host.is_empty()
                || host.starts_with('-')
                || host.contains("@-")
            {
                return None;
            }
            on_github(text).unwrap_or_else(|| text.to_owned())
        } else if let Some((host, path)) = text.split_once(':') {
            let machine = host.rsplit('@').next()?;
            if host.contains('/')
                || machine.is_empty()
                || machine.starts_with('-')
                || path.is_empty()
                || path.starts_with(':')
            {
                return None;
            }
            text.to_owned()
        } else {
            let parts: Vec<&str> = text.trim_end_matches('/').split('/').collect();
            match parts[..] {
                [owner, name] if owner.starts_with(|c: char| c.is_ascii_alphanumeric()) => {
                    format!("https://github.com/{owner}/{name}")
                }
                [host, _, _, ..] if host.contains('.') && !host.starts_with('.') => {
                    let url = format!("https://{text}");
                    on_github(&url).unwrap_or(url)
                }
                _ => return None,
            }
        };
        let (_, name) = url.trim_end_matches('/').rsplit_once(['/', ':'])?;
        let name = name.strip_suffix(".git").unwrap_or(name).to_owned();
        let is_plain = !name.is_empty() && !name.starts_with(['.', '-']);
        is_plain.then_some(Self { url, name })
    }
}

/// The repository that a page of GitHub is about, such as one of its files.
fn on_github(url: &str) -> Option<String> {
    let path = ["https://github.com/", "https://www.github.com/"]
        .iter()
        .find_map(|site| url.strip_prefix(site))?;
    let path = path.split(['?', '#']).next()?;
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let (owner, name) = (parts.next()?, parts.next()?);
    Some(format!("https://github.com/{owner}/{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        for (text, url, name) in [
            (
                "https://github.com/a/b.git",
                "https://github.com/a/b.git",
                "b",
            ),
            (
                " git clone https://github.com/a/b/ ",
                "https://github.com/a/b",
                "b",
            ),
            (
                "https://github.com/a/b/tree/main/src?x=1#y",
                "https://github.com/a/b",
                "b",
            ),
            ("a/b.js", "https://github.com/a/b.js", "b.js"),
            ("github.com/a/b", "https://github.com/a/b", "b"),
            (
                "https://me:key@git.test/x/y/z.git",
                "https://me:key@git.test/x/y/z.git",
                "z",
            ),
            ("git@github.com:a/b.git", "git@github.com:a/b.git", "b"),
            ("host:b", "host:b", "b"),
            (
                "ssh://git@git.test:22/a/b",
                "ssh://git@git.test:22/a/b",
                "b",
            ),
        ] {
            let (url, name) = (url.to_owned(), name.to_owned());
            assert_eq!(Source::parse(text), Some(Source { url, name }), "{text}");
        }
        for bad in [
            "",
            "b",
            "../b",
            "/etc/b",
            "./a/b",
            "~/a",
            "file:///a/b",
            "ext::sh -c x",
            "ext::x",
            "-u/b",
            "--upload-pack=x",
            "https:///b",
            "https://github.com/",
            "https://x.test/..",
            "https://x.test/.git",
            "ssh://-oProxyCommand=x/b",
            "ssh://git@-oProxyCommand=x/b",
            "-oProxyCommand=x:b",
            "git@-oProxyCommand=x:b",
            "git clone --depth 1 https://x.test/b",
            "https://x.test/a b",
        ] {
            assert_eq!(Source::parse(bad), None, "{bad}");
        }
    }
}
