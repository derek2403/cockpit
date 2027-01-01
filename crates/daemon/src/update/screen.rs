//! Updates that leave the daemon alone: a new page, or nothing but the note of the commit.
//!
//! The daemon serves the page from a folder, so a new one is there with the next request.
//! Nothing has to wait for chats or terminals, and nothing restarts.

use std::{fs, io, path::Path, process::Stdio, time::Duration};

use protocol::UpdateStep;
use tokio::time::{Instant, sleep};

use super::{Group, INSTALL_LIMIT, Source, head, is_clean};
use crate::{changes::git::Git, routes::blocking, state::Shared};

/// How often to look whether the installer has noted the new commit.
const LOOK_EVERY: Duration = Duration::from_millis(300);

/// Builds the page and puts it in place. If the build fails, nothing is installed.
pub(super) async fn install(
    state: &Shared,
    source: &Source,
    git: &Git,
    target: &str,
) -> Result<(), String> {
    let log = || {
        source
            .log()
            .map_err(|e| format!("Cannot write the log: {e}"))
    };
    let see = || format!("See {}/logs/update.log.", source.prefix.display());
    let installer = |mode: &str| {
        let script = format!("exec /bin/bash deploy/install.sh --ui-only {mode} --prefix \"$0\"");
        let mut command = git.shell(&script);
        command.arg(&source.prefix).stdin(Stdio::null());
        command
    };

    let mut build = installer("--build-only");
    build.stdout(log()?).stderr(log()?);
    let mut child = {
        let _role = state.work().await.map_err(|e| e.1)?;
        build
            .spawn()
            .map_err(|e| format!("Cannot start the build: {e}"))?
    };
    let mut group = Group(child.id().map(|id| id as i32));
    let built = child.wait().await;
    group.0 = None;
    if !built.is_ok_and(|status| status.success()) {
        return Err(format!(
            "The new screen could not be built. Nothing was installed. {}",
            see()
        ));
    }
    if head(git, "HEAD").await.as_deref() != Some(target) || !is_clean(git).await {
        return Err("The checkout that cockpit comes from was changed meanwhile.".into());
    }

    state.updates.set(state, UpdateStep::Installing, None);
    let mut install = installer("--built");
    install.stdout(log()?).stderr(log()?);
    let mut child = {
        let _role = state.work().await.map_err(|e| e.1)?;
        install
            .spawn()
            .map_err(|_| "Cannot start the installer.".to_owned())?
    };
    let mut group = Group(child.id().map(|id| id as i32));
    let is_there = || Source::read(&state.config.state_dir).is_some_and(|now| now.commit == target);
    let failed = || format!("The new screen was not installed. {}", see());
    let limit = Instant::now() + INSTALL_LIMIT;
    loop {
        tokio::select! {
            ended = child.wait() => {
                return if ended.is_ok_and(|status| status.success()) && is_there() {
                    Ok(())
                } else {
                    Err(failed())
                };
            }
            () = sleep(LOOK_EVERY) => {}
        }
        if is_there() {
            break;
        }
        if Instant::now() > limit {
            return Err(failed());
        }
    }
    // The page is in place. What `after-update` does then may take long, and is not ours
    // to end.
    group.0 = None;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

/// Only files that nothing is built from differ, so the installed version is the new
/// one already. Writes what `deploy/install.sh` would.
pub(super) async fn note(state: &Shared, source: &Source, target: &str) -> Result<(), String> {
    let text = format!(
        "{}\n{target}\n{}\n",
        source.repo.display(),
        source.prefix.display()
    );
    let path = state.config.state_dir.join("source");
    let _role = state.work().await.map_err(|e| e.1)?;
    let written = blocking(move || replace(&path, text.as_bytes())).await;
    match written {
        Ok(Ok(())) => Ok(()),
        _ => Err("Cannot note the new version.".into()),
    }
}

/// In one step, as the standby copy reads this file at any time.
fn replace(path: &Path, content: &[u8]) -> io::Result<()> {
    let new = path.with_extension("new");
    fs::write(&new, content)?;
    fs::rename(new, path)
}
