//! Runs git: found in spite of launchd's short PATH, with a time limit and without questions.

use std::{
    ffi::{OsStr, OsString},
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::http::StatusCode;
use protocol::SecretsFound;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command as Process,
    time::timeout,
};
use uuid::Uuid;

use crate::{
    config::scrubbed_env,
    routes::ApiFailure,
    runner::signal,
    secrets,
    state::{Shared, Web, lock},
};

const READ_LIMIT: Duration = Duration::from_secs(15);
const MAX_READ: usize = 32 << 20;
/// Of what git or a hook says.
const MAX_WORDS: usize = 8 << 10;
/// Between asking a git that takes too long to end and killing it. It removes its locks.
const GRACE: Duration = Duration::from_secs(2);
/// For output after the end: something in the background may hold on to the pipes.
const DRAIN: Duration = Duration::from_secs(1);
const USUAL_DIRS: [&str; 5] = [
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
];
/// For everything but commit and push. Nothing here writes into the repository by the way or
/// runs a program that it configures, other than the filters for its files.
const READING: [&str; 12] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.splitIndex=false",
    "-c",
    "core.quotePath=false",
    "-c",
    "core.bigFileThreshold=5m",
    // Empty lines keep their sign in a diff.
    "-c",
    "diff.suppressBlankEmpty=false",
];

/// What git said when it was not content.
pub fn failure(words: impl Into<String>) -> ApiFailure {
    ApiFailure(StatusCode::UNPROCESSABLE_ENTITY, words.into())
}

pub struct Ran {
    pub code: Option<i32>,
    pub out: Vec<u8>,
    pub err: Vec<u8>,
    /// There was more output than wanted.
    pub cut: bool,
    pub timed_out: bool,
}

impl Ran {
    pub fn is_ok(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }

    /// Both outputs, as somebody at a terminal would see them, without credentials.
    pub fn words(&self) -> String {
        let mut words = String::new();
        for part in [&self.out, &self.err] {
            let start = part.len().saturating_sub(MAX_WORDS);
            let text = String::from_utf8_lossy(&part[start..]);
            let text = text.trim_matches(|c| c == '\n' || c == '\r' || c == '\u{fffd}');
            if !words.is_empty() && !text.is_empty() {
                words.push('\n');
            }
            words += text;
        }
        if self.timed_out {
            words = format!("git took too long and was stopped.\n{words}");
        }
        redact(words.trim_end())
    }
}

/// Removes user names, passwords and tokens from the addresses in a text.
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        out += before;
        let ends = |c: char| c.is_whitespace() || matches!(c, '/' | '\'' | '"' | '<' | '>');
        let host = after.find(ends).unwrap_or(after.len());
        rest = after[..host]
            .rfind('@')
            .map_or(after, |at| &after[at + 1..]);
    }
    out + rest
}

/// git in one directory, for reading or for work on an index of our own.
#[derive(Clone)]
pub struct Git {
    pub(super) state: Web,
    pub(super) host: protocol::HostKind,
    pub(super) confirm_push: bool,
    bin: PathBuf,
    path: OsString,
    dir: PathBuf,
}

impl Git {
    pub fn find(state: &Shared, dir: &Path) -> Result<Self, ApiFailure> {
        Self::for_web(&Web::Active(state.clone()), dir)
    }

    pub(crate) fn for_web(state: &Web, dir: &Path) -> Result<Self, ApiFailure> {
        let config = &state.config;
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs: Vec<PathBuf> = std::env::split_paths(&inherited).collect();
        // Hooks may need `node`, which often is where `claude` is.
        let extra = config.claude_bin.parent().map(Path::to_path_buf);
        for dir in extra
            .into_iter()
            .chain(USUAL_DIRS.iter().map(PathBuf::from))
        {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        let bin = dirs
            .iter()
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("git"))
            .find(|bin| is_git(bin))
            .ok_or_else(|| {
                failure(crate::config::host_text(
                    config.host,
                    "git is not installed on this Mac",
                ))
            })?;
        Ok(Self {
            bin,
            state: state.clone(),
            host: config.host,
            confirm_push: false,
            path: std::env::join_paths(&dirs).unwrap_or(inherited),
            dir: dir.to_path_buf(),
        })
    }

    pub fn at(&self, dir: PathBuf) -> Self {
        Self {
            dir,
            ..self.clone()
        }
    }

    /// Looks for secrets in what is staged, in `index` or else in the user's own.
    pub async fn check_secrets(
        &self,
        index: Option<PathBuf>,
        confirmed: Vec<String>,
    ) -> Result<SecretsFound, String> {
        let inherited = std::env::vars_os().map(|(key, _)| key);
        let removed = inherited.filter(|key| key.as_encoded_bytes().starts_with(b"GIT_"));
        let mut env: Vec<_> = scrubbed_env()
            .into_iter()
            .chain(removed)
            .map(|key| (key, None))
            .collect();
        env.push(("PATH".into(), Some(self.path.clone())));
        if let Some(index) = index {
            env.push(("GIT_INDEX_FILE".into(), Some(index.into())));
        }
        let place = secrets::Place {
            git: self.bin.clone(),
            dir: self.dir.clone(),
            env,
            confirmed,
        };
        tokio::task::spawn_blocking(move || place.check())
            .await
            .map_err(|_| "it failed".to_owned())?
    }

    /// As the user would run it, except that nothing can ask for a password.
    pub fn plain(&self) -> Command {
        self.program(&self.bin)
    }

    /// A script for `sh`, in the same directory and environment.
    pub fn shell(&self, script: &str) -> Command {
        let mut command = self.program(Path::new("/bin/sh"));
        command.args(["-c", script]);
        command
    }

    pub fn github(&self) -> Option<Command> {
        let bin = std::env::split_paths(&self.path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("gh"))
            .find(|bin| is_git(bin))?;
        let mut command = self.program(&bin);
        command
            .env_remove("GH_REPO")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("GH_NO_EXTENSION_UPDATE_NOTIFIER", "1");
        Some(command)
    }

    fn program(&self, bin: &Path) -> Command {
        let mut command = Process::new(bin);
        for key in scrubbed_env() {
            command.env_remove(key);
        }
        for (key, _) in std::env::vars_os() {
            let key_bytes = key.as_encoded_bytes();
            if key_bytes.starts_with(b"GIT_") && !key_bytes.starts_with(b"GIT_SSH") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(&self.dir)
            .env("PATH", &self.path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", ":")
            // Empty, they also keep git from the next one that it would try.
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("GCM_INTERACTIVE", "never")
            .process_group(0)
            .kill_on_drop(true);
        Command {
            state: self.state.clone(),
            process: command,
            reading: false,
        }
    }

    /// `plain`, for talking to another machine. Nothing can answer ssh here, so it must not
    /// ask. The agent and the credential helper are those of the user's session: launchd
    /// passes on SSH_AUTH_SOCK.
    pub async fn remote(&self) -> Result<Command, ApiFailure> {
        let own = self.line(&["config", "--get", "core.sshCommand"]).await?;
        let inherited = std::env::var("GIT_SSH_COMMAND").ok();
        let ssh = inherited.or(own).unwrap_or_else(|| "ssh".into());
        let mut command = self.plain();
        command.env(
            "GIT_SSH_COMMAND",
            format!("{ssh} -o BatchMode=yes -o ConnectTimeout=20"),
        );
        Ok(command)
    }

    pub fn reading(&self, index: Option<&Path>) -> Command {
        let mut command = self.plain();
        command
            .args(READING)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("LC_ALL", "C");
        command.reading = true;
        if let Some(index) = index {
            command.env("GIT_INDEX_FILE", index);
        }
        command
    }

    /// The output of a git that must succeed.
    pub async fn read<A: AsRef<OsStr>>(
        &self,
        index: Option<&Path>,
        args: impl IntoIterator<Item = A>,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, ApiFailure> {
        let mut command = self.reading(index);
        command.args(args);
        let ran = run(command, input, READ_LIMIT, MAX_READ).await?;
        if ran.cut {
            return Err(failure("There are too many changes to show here"));
        }
        if !ran.is_ok() {
            return Err(failure(ran.words()));
        }
        Ok(ran.out)
    }

    /// The first `max` bytes of the output.
    pub async fn read_some<A: AsRef<OsStr>>(
        &self,
        index: Option<&Path>,
        args: impl IntoIterator<Item = A>,
        max: usize,
    ) -> Result<Ran, ApiFailure> {
        let mut command = self.reading(index);
        command.args(args);
        run(command, Vec::new(), READ_LIMIT, max).await
    }

    /// One line of output, or `None` if git says no.
    pub async fn line(&self, args: &[&str]) -> Result<Option<String>, ApiFailure> {
        let ran = self.read_some(None, args, MAX_READ).await?;
        let text = String::from_utf8_lossy(&ran.out);
        let text = text.trim_end_matches('\n').to_owned();
        Ok(Some(text).filter(|text| ran.is_ok() && !text.is_empty()))
    }
}

fn is_git(bin: &Path) -> bool {
    let is_program =
        fs::metadata(bin).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    // Without the developer tools, macOS's own only opens a window that offers them.
    let is_stub = cfg!(target_os = "macos")
        && bin == Path::new("/usr/bin/git")
        && ![
            "/var/db/xcode_select_link",
            "/Library/Developer/CommandLineTools/usr/bin/git",
            "/Applications/Xcode.app",
        ]
        .iter()
        .any(|path| Path::new(path).exists());
    is_program && !is_stub
}

/// Reads to the end, but keeps `max` bytes. The writer notices when it is cut off.
async fn keep(
    mut from: impl AsyncRead + Unpin,
    kept: Arc<Mutex<Vec<u8>>>,
    max: usize,
    tail: bool,
) -> bool {
    let mut chunk = vec![0; 32 << 10];
    while let Ok(n @ 1..) = from.read(&mut chunk).await {
        let mut kept = lock(&kept);
        kept.extend_from_slice(&chunk[..n]);
        let over = kept.len().saturating_sub(max);
        if tail && over > max {
            kept.drain(..over);
        } else if !tail && over > 0 {
            kept.truncate(max);
            return true;
        }
    }
    false
}

/// Carry the role check to the actual spawn, including the last command
/// of a multi-command operation. A slow remote never holds the role lock.
pub(crate) struct Command {
    state: Web,
    process: Process,
    reading: bool,
}

impl std::ops::Deref for Command {
    type Target = Process;
    fn deref(&self) -> &Process {
        &self.process
    }
}
impl std::ops::DerefMut for Command {
    fn deref_mut(&mut self) -> &mut Process {
        &mut self.process
    }
}

impl Command {
    pub(crate) async fn start(&mut self) -> Result<tokio::process::Child, ApiFailure> {
        let _role = match &self.state {
            Web::Standby(_) if self.reading => self.state.return_guard().await?,
            _ => self.state.work().await?,
        };
        self.process
            .spawn()
            .map_err(|e| failure(format!("Cannot start git: {e}")))
    }
}

/// With `max` 0 the ends of the outputs are kept, for [`Ran::words`].
pub async fn run(
    mut command: Command,
    input: Vec<u8>,
    limit: Duration,
    max: usize,
) -> Result<Ran, ApiFailure> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.start().await?;
    let group = child.id().map(|pid| pid as i32);
    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(failure("Lost contact with git"));
    };
    tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
    });
    let (out, err) = (Arc::<Mutex<_>>::default(), Arc::<Mutex<_>>::default());
    let head = if max == 0 { MAX_WORDS } else { max };
    let mut out_task = tokio::spawn(keep(stdout, Arc::clone(&out), head, max == 0));
    let mut err_task = tokio::spawn(keep(stderr, Arc::clone(&err), MAX_WORDS, true));

    let mut timed_out = false;
    let status = match timeout(limit, child.wait()).await {
        Ok(status) => status,
        Err(_) => {
            timed_out = true;
            signal(group, libc::SIGTERM);
            let ended = timeout(GRACE, child.wait()).await;
            signal(group, libc::SIGKILL);
            match ended {
                Ok(status) => status,
                Err(_) => child.wait().await,
            }
        }
    };
    let status = status.map_err(|e| failure(format!("Lost contact with git: {e}")))?;
    let drained = timeout(DRAIN, async {
        let _ = (&mut err_task).await;
        (&mut out_task).await.unwrap_or(false)
    });
    let cut = drained.await.unwrap_or(false);
    out_task.abort();
    err_task.abort();
    Ok(Ran {
        code: status.code(),
        out: std::mem::take(&mut lock(&out)),
        err: std::mem::take(&mut lock(&err)),
        cut,
        timed_out,
    })
}

/// A directory for an index of our own, gone when this is dropped.
pub struct Scratch(PathBuf);

impl Scratch {
    pub fn new() -> Result<Self, ApiFailure> {
        let dir = std::env::temp_dir().join(format!("cockpit-git-{}", Uuid::new_v4()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| failure(format!("Cannot create a temporary folder: {e}")))?;
        Ok(Self(dir))
    }

    pub fn index(&self) -> PathBuf {
        self.0.join("index")
    }

    /// For objects that must not get into the repository.
    pub fn objects(&self) -> PathBuf {
        self.0.join("objects")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_stay_here() {
        for (text, safe) in [
            ("https://me:secret@host/a.git", "https://host/a.git"),
            (
                "fatal: 'https://token@host' and ssh://git@h:22/x",
                "fatal: 'https://host' and ssh://h:22/x",
            ),
            ("https://a:p@ss@host/x", "https://host/x"),
            ("git@host:me/a.git", "git@host:me/a.git"),
            ("https://host/@scope", "https://host/@scope"),
            ("://", "://"),
        ] {
            assert_eq!(redact(text), safe);
        }
    }
}
