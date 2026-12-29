//! Runs user-configured checks for a Brain board card.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::confine::{NOTE, Places, Sandbox};
use crate::state::WebState;

const LIMIT: Duration = Duration::from_secs(10 * 60);
const GRACE: Duration = Duration::from_secs(2);
const DRAIN: Duration = Duration::from_secs(1);
const TAIL: usize = 8 << 10;

#[derive(Debug, PartialEq)]
pub(super) enum Failure {
    /// With the output that says why.
    Check(String),
    /// Nothing was run, as it would have been without protection.
    Unprotected,
}

/// Only macOS supports the project setting for unprotected checks.
pub(super) async fn run(
    state: Option<&WebState>,
    commands: &[String],
    cwd: &Path,
    places: Option<Places>,
    stop: CancellationToken,
) -> Result<String, Failure> {
    // A setting carried over from the Mac must not enable unprotected checks.
    #[cfg(target_os = "linux")]
    let places = places.unwrap_or(Places);
    #[cfg(target_os = "macos")]
    let Some(places) = places else {
        return in_order(state, commands, cwd, None, stop)
            .await
            .map_err(Failure::Check);
    };
    let sandbox = protect(cwd.to_owned(), places)
        .await
        .ok_or(Failure::Unprotected)?;
    let result = in_order(state, commands, cwd, Some(&sandbox), stop).await;
    // Its temporary folder can be large.
    #[cfg(target_os = "macos")]
    let _ = tokio::task::spawn_blocking(move || drop(sandbox)).await;
    result.map_err(|words| Failure::Check(format!("{words}\n\n{NOTE}")))
}

async fn protect(cwd: PathBuf, places: Places) -> Option<Sandbox> {
    let made = tokio::task::spawn_blocking(move || Sandbox::new(&cwd, &places)).await;
    match made.ok()? {
        Ok(sandbox) => sandbox.works().await.then_some(sandbox),
        Err(e) => {
            tracing::error!("Could not prepare the sandbox for checks: {e}");
            None
        }
    }
}

async fn in_order(
    state: Option<&WebState>,
    commands: &[String],
    cwd: &Path,
    sandbox: Option<&Sandbox>,
    stop: CancellationToken,
) -> Result<String, String> {
    if commands.is_empty()
        || commands.len() > 16
        || commands.iter().any(|c| c.is_empty() || c.len() > 16 << 10)
    {
        return Err("Check commands are empty or exceed the configured limits".into());
    }
    let deadline = tokio::time::Instant::now() + LIMIT;
    let mut output = String::new();
    for (index, command) in commands.iter().enumerate() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("Check timed out after 10 minutes".into());
        }
        let result = run_shell(state, command, cwd, sandbox, stop.clone(), remaining).await?;
        if !result.success {
            return Err(if result.words.is_empty() {
                format!("Check command {} failed", index + 1)
            } else {
                result.words
            });
        }
        if !result.words.is_empty() {
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(&result.words);
            if output.len() > TAIL {
                let mut start = output.len() - TAIL;
                while !output.is_char_boundary(start) {
                    start += 1;
                }
                output.drain(..start);
            }
        }
    }
    Ok(if output.is_empty() {
        "Check passed".into()
    } else {
        output.trim_end().to_owned()
    })
}

struct ShellResult {
    success: bool,
    words: String,
}

async fn run_shell(
    state: Option<&WebState>,
    script: &str,
    cwd: &Path,
    sandbox: Option<&Sandbox>,
    stop: CancellationToken,
    limit: Duration,
) -> Result<ShellResult, String> {
    if stop.is_cancelled() {
        return Err("Check stopped".into());
    }
    const SHELL: &str = "/bin/sh";
    let mut command = sandbox.map_or_else(|| Command::new(SHELL), |s| s.command(SHELL));
    command
        .args(["-c", script])
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", std::env::var_os("HOME").unwrap_or_default())
        .env("CI", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("CARGO_TERM_COLOR", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(sandbox) = sandbox {
        sandbox.environment(&mut command);
    }
    let role = match state {
        Some(state) => state.work().await.map_err(|e| e.1)?,
        None => None,
    };
    let mut child = command
        .spawn()
        .map_err(|_| "Could not start check".to_owned())?;
    drop(role);
    let group = child.id().ok_or("Could not identify check process")? as i32;
    let stdout = child.stdout.take().ok_or("Could not read check output")?;
    let stderr = child.stderr.take().ok_or("Could not read check output")?;
    // Drain both pipes while waiting. A detached descendant must not hold
    // the card forever, even if it left the command’s process group.
    let drain = async { tokio::join!(tail(stdout), tail(stderr)) };
    tokio::pin!(drain);
    let mut output = None;
    let wait = async {
        loop {
            tokio::select! {
                status = child.wait() => return status,
                words = &mut drain, if output.is_none() => output = Some(words),
            }
        }
    };
    let status = tokio::select! {
        _ = stop.cancelled() => {
            stop_group(group, &mut child).await;
            return Err("Check stopped".into());
        }
        result = timeout(limit, wait) => match result {
            Ok(Ok(status)) => status,
            Ok(Err(_)) => {
                stop_group(group, &mut child).await;
                return Err("Could not wait for check".into())
            }
            Err(_) => {
                stop_group(group, &mut child).await;
                return Err("Check timed out after 10 minutes".into())
            }
        }
    };
    signal_group(group, libc::SIGTERM);
    let (out, err) = match output {
        Some(words) => words,
        None => timeout(DRAIN, drain).await.unwrap_or_default(),
    };
    signal_group(group, libc::SIGKILL);
    let words = clean_output(out, err);
    Ok(ShellResult {
        success: status.success(),
        words: if words.is_empty() && !status.success() {
            format!("Check failed ({status})")
        } else {
            words
        },
    })
}
async fn tail(mut input: impl AsyncRead + Unpin) -> Vec<u8> {
    let mut kept = VecDeque::with_capacity(TAIL);
    let mut chunk = [0; 4096];
    loop {
        match input.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for byte in &chunk[..n] {
                    if kept.len() == TAIL {
                        kept.pop_front();
                    }
                    kept.push_back(*byte);
                }
            }
        }
    }
    kept.into_iter().collect()
}

fn clean_output(out: Vec<u8>, err: Vec<u8>) -> String {
    let mut bytes = out;
    bytes.extend(err);
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_matches(|c| c == '\n' || c == '\r' || c == '\u{fffd}');
    let text = crate::changes::git::redact(text);
    text.lines()
        .map(|line| {
            if super::planning::sensitive(line) {
                "[sensitive line omitted]"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn stop_group(group: i32, child: &mut Child) {
    signal_group(group, libc::SIGTERM);
    if timeout(GRACE, child.wait()).await.is_err() {
        signal_group(group, libc::SIGKILL);
        let _ = child.wait().await;
    } else {
        // The leader may exit while a descendant still holds a pipe or keeps working.
        signal_group(group, libc::SIGKILL);
    }
}

fn signal_group(group: i32, signal: i32) {
    // SAFETY: killpg has no memory effects; the group was created for this child.
    unsafe { libc::killpg(group, signal) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tokio::time::sleep;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn checks_never_start_on_linux_even_with_the_mac_opt_out() {
        let dir = tempdir().unwrap();
        for places in [Some(Places), None] {
            let result = run(
                None,
                &["touch ran".into()],
                dir.path(),
                places,
                CancellationToken::new(),
            )
            .await;
            assert_eq!(result, Err(Failure::Unprotected));
            assert!(!dir.path().join("ran").exists());
        }
    }

    #[tokio::test]
    async fn runs_sequence_and_redacts_url_credentials() {
        let dir = tempdir().unwrap();
        let cwd = dir.path().to_owned();
        let commands = vec![
            "printf 'https://user:secret@example.test/path\\n'".into(),
            "printf second".into(),
        ];
        let result = in_order(None, &commands, &cwd, None, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result, "https://example.test/path\nsecond");
    }

    #[tokio::test]
    async fn cancellation_stops_process_group() {
        let dir = tempdir().unwrap();
        let cwd = dir.path().to_owned();
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let task = tokio::spawn(async move {
            in_order(None, &["(sleep 30) & wait".into()], &cwd, None, stop).await
        });
        sleep(Duration::from_millis(100)).await;
        cancel.cancel();
        assert_eq!(task.await.unwrap().unwrap_err(), "Check stopped");
    }

    #[tokio::test]
    async fn stops_after_failure() {
        let dir = tempdir().unwrap();
        let cwd = dir.path().to_owned();
        let commands = vec!["exit 7".into(), "touch should-not-exist".into()];
        assert!(
            in_order(None, &commands, &cwd, None, CancellationToken::new())
                .await
                .is_err()
        );
        assert!(!cwd.join("should-not-exist").exists());
    }
}
