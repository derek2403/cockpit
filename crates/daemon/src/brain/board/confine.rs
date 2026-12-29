//! Checks run code that an agent has just changed, before anybody has read it. So they run
//! in the sandbox of macOS: free to work in the checkout, and closed to the rest of the Mac.

use std::{
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

#[cfg(target_os = "macos")]
use std::{
    collections::BTreeSet,
    ffi::{CStr, CString, OsString},
    fmt::Write,
    fs,
    io::{self, ErrorKind},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    process::Stdio,
    time::Duration,
};

#[cfg(target_os = "macos")]
use tokio::{process::Command, time::timeout};
#[cfg(target_os = "macos")]
use uuid::Uuid;

use crate::{
    changes::git::Git,
    config::{Config, canonical_prefix},
    routes::ApiFailure,
};

#[cfg(target_os = "macos")]
const SANDBOX: &str = "/usr/bin/sandbox-exec";
#[cfg(target_os = "macos")]
const PROFILE: &str = include_str!("checks.sb");
#[cfg(target_os = "macos")]
const MKTEMP: &str = include_str!("mktemp.sh");
#[cfg(target_os = "macos")]
const AROUND: &str = ";; private places around the checkout\n";
#[cfg(target_os = "macos")]
const WITHIN: &str = ";; private places in the checkout\n";

pub(super) const REFUSED: &str =
    "The protection for checks could not start, so nothing was run. Details are in the log.";
/// Below the output of a failed check.
pub(super) const NOTE: &str = "Checks run protected: they can change only this checkout, and \
    cannot reach the network, or hidden files and app data in the home folder. If they need \
    to, the user can turn that off under Checks.";

/// In the home folder, what tools need of its hidden part and of Library. Nearly every
/// program keeps its sign-in somewhere there, so the rest is closed.
#[cfg(target_os = "macos")]
const TOOLS: &[&str] = &[
    ".CFUserTextEncoding",
    ".asdf",
    ".avm",
    ".bun",
    ".cabal",
    ".cache/pre-commit",
    ".cache/puppeteer",
    ".cache/uv",
    ".cargo",
    ".config/git",
    ".config/mise",
    ".config/uv",
    ".deno",
    ".dotnet",
    ".editorconfig",
    ".elan",
    ".fnm",
    ".foundry/bin",
    ".foundry/versions",
    ".gem",
    ".ghcup",
    ".gitattributes",
    ".gitconfig",
    ".gitignore",
    ".gitignore_global",
    ".goenv",
    ".gradle",
    ".ivy2",
    ".jenv",
    ".julia",
    ".juliaup",
    ".konan",
    ".local/bin",
    ".local/lib",
    ".local/share/fnm",
    ".local/share/mise",
    ".local/share/pnpm",
    ".local/share/solana",
    ".local/share/uv",
    ".local/share/virtualenvs",
    ".local/state/mise",
    ".local/state/pnpm",
    ".m2",
    ".move",
    ".nodenv",
    ".nuget/packages",
    ".nvm",
    ".opam",
    ".pnpm-store",
    ".prettierrc",
    ".pyenv",
    ".python-version",
    ".rbenv",
    ".rustup",
    ".rvm",
    ".sdkman",
    ".stack",
    ".svm",
    ".swiftpm",
    ".tool-versions",
    ".virtualenvs",
    ".volta",
    ".yarn",
    "Library/Android/sdk",
    "Library/Application Support/fnm",
    "Library/Application Support/svm",
    "Library/Caches/Cypress",
    "Library/Caches/Yarn",
    "Library/Caches/deno",
    "Library/Caches/mise",
    "Library/Caches/ms-playwright",
    "Library/Caches/pypoetry",
    "Library/Developer/Toolchains",
    "Library/Developer/Xcode/DerivedData",
    "Library/Fonts",
    "Library/Java",
    "Library/Python",
    "Library/pnpm",
];

/// Closed even among the tools, and where the checkout is the home folder itself. Keys,
/// sign-ins, chats, and what a browser or a messenger knows.
#[cfg(target_os = "macos")]
const PRIVATE: &[&str] = &[
    ".cockpit",
    ".claude",
    ".claude.json",
    ".codex",
    ".ssh",
    ".gnupg",
    ".password-store",
    ".aws",
    ".azure",
    ".kube",
    ".docker/config.json",
    ".config/gh",
    ".config/glab-cli",
    ".config/gcloud",
    ".config/op",
    ".config/rclone",
    ".config/git/credentials",
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".yarnrc.yml",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".gem/credentials",
    ".m2/settings.xml",
    ".gradle/gradle.properties",
    ".terraform.d/credentials.tfrc.json",
    ".bash_history",
    ".zsh_history",
    ".zsh_sessions",
    ".mozilla",
    "Library/Keychains",
    "Library/Cookies",
    "Library/HTTPStorages",
    "Library/WebKit",
    "Library/Safari",
    "Library/Messages",
    "Library/Mail",
    "Library/Calendars",
    "Library/Containers",
    "Library/Group Containers",
    "Library/Caches/Google/Chrome",
    "Library/Caches/Firefox",
    "Library/Application Support/AddressBook",
    "Library/Application Support/Arc",
    "Library/Application Support/BraveSoftware",
    "Library/Application Support/Chromium",
    "Library/Application Support/Claude",
    "Library/Application Support/Firefox",
    "Library/Application Support/Google",
    "Library/Application Support/Microsoft Edge",
    "Library/Application Support/Orion",
    "Library/Application Support/Signal",
    "Library/Application Support/Slack",
    "Library/Application Support/Vivaldi",
    "Library/Application Support/com.operasoftware.Opera",
    "Library/Application Support/discord",
    "Library/Application Support/zen",
];

/// What the sandbox has to know of this Mac.
#[cfg(target_os = "macos")]
pub(super) struct Places {
    home: PathBuf,
    /// Not to be read, wherever they are.
    private: Vec<PathBuf>,
    /// Folders in the checkout whose own `.git` is used outside the sandbox later.
    repositories: Vec<PathBuf>,
}

#[cfg(target_os = "macos")]
impl Places {
    pub(super) fn new(config: &Config, repositories: Vec<PathBuf>) -> Self {
        let known = PRIVATE.iter().map(|name| config.home.join(name));
        // SAFETY: getuid cannot fail and touches no memory.
        let user = unsafe { libc::getuid() };
        // These can have been moved. The last has what the tasks of Claude's chats print.
        let own = [
            config.state_dir.clone(),
            config.claude_dir.clone(),
            config.claude_json.clone(),
            config.codex_home(),
            format!("/private/tmp/claude-{user}").into(),
        ];
        Self {
            home: config.home.clone(),
            private: known.chain(own).chain(config.env_file.clone()).collect(),
            repositories,
        }
    }

    /// What stays open in the home folder: tools, and the folders that anybody sees there,
    /// as a project may use its neighbours. Not single files, which can be keys.
    fn open(&self) -> Vec<PathBuf> {
        let corepack = [corepack(&self.home)];
        let visible = fs::read_dir(&self.home).into_iter().flatten().flatten();
        let visible = visible.filter(|entry| {
            let name = entry.file_name();
            entry.file_type().is_ok_and(|kind| kind.is_dir())
                && !name.as_encoded_bytes().starts_with(b".")
                && name != "Library"
        });
        let tools = TOOLS.iter().map(|name| self.home.join(name));
        tools
            .chain(corepack)
            .chain(visible.map(|entry| entry.path()))
            .collect()
    }
}

/// Where corepack keeps the versions of pnpm and yarn that it has fetched.
#[cfg(target_os = "macos")]
fn corepack(home: &Path) -> PathBuf {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    set("COREPACK_HOME").map_or_else(
        || {
            set("XDG_CACHE_HOME")
                .map_or_else(|| home.join(".cache"), PathBuf::from)
                .join("node/corepack")
        },
        PathBuf::from,
    )
}

/// Submodules, also empty ones, and other worktrees in the checkout. Git enters a submodule
/// by itself, and whoever could write its `.git` could name programs there for git to run.
pub(super) async fn repositories(git: &Git, checkout: &Path) -> Result<Vec<PathBuf>, ApiFailure> {
    let root = canonical_prefix(checkout);
    let listed = names(git, &["worktree", "list", "--porcelain", "-z"]).await?;
    let worktrees = listed
        .iter()
        .filter_map(|line| line.strip_prefix(b"worktree "))
        .map(|path| canonical_prefix(Path::new(OsStr::from_bytes(path))));
    let mut found: Vec<_> = worktrees
        .filter(|path| path.starts_with(&root) && *path != root)
        .collect();
    let mut next = found.clone();
    next.push(root.clone());
    while let Some(folder) = next.pop() {
        // An empty one would answer for the repository around it.
        if folder != root && !folder.join(".git").exists() {
            continue;
        }
        for entry in names(&git.at(folder.clone()), &["ls-files", "--stage", "-z"]).await? {
            let tab = entry.iter().position(|byte| *byte == b'\t');
            if let Some(tab) = tab.filter(|_| entry.starts_with(b"160000 ")) {
                let inner = folder.join(OsStr::from_bytes(&entry[tab + 1..]));
                found.push(inner.clone());
                next.push(inner);
            }
        }
    }
    Ok(found)
}

/// What git lists, or nothing where there is no repository.
async fn names(git: &Git, args: &[&str]) -> Result<Vec<Vec<u8>>, ApiFailure> {
    const MAX: usize = 256 << 20;
    let ran = git.read_some(None, args, MAX).await?;
    if ran.cut || ran.timed_out {
        return Err(crate::changes::git::failure("git listed too much"));
    }
    let lines = ran.out.split(|byte| *byte == 0).map(<[u8]>::to_vec);
    Ok(if ran.is_ok() { lines.collect() } else { vec![] })
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// In every macOS, but in no header. 0 if the sandbox of the process allows it, or if it
    /// has none, 1 if not.
    fn sandbox_check(
        pid: libc::pid_t,
        operation: *const libc::c_char,
        filter: libc::c_int,
        ...
    ) -> libc::c_int;
}

/// Whether a process may write this path. `None` if it is gone.
#[cfg(target_os = "macos")]
fn may_write(pid: libc::pid_t, path: &CStr) -> Option<bool> {
    /// SANDBOX_FILTER_PATH, with SANDBOX_CHECK_NO_REPORT to keep it out of the system log.
    const PATH_QUIETLY: libc::c_int = 1 | 0x4000_0000;
    // SAFETY: both strings end with a zero and outlive the call, and this filter takes one.
    match unsafe {
        sandbox_check(
            pid,
            c"file-write-data".as_ptr(),
            PATH_QUIETLY,
            path.as_ptr(),
        )
    } {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn processes() -> Vec<libc::pid_t> {
    // SAFETY: without a buffer it only counts.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    // Some may start in between.
    let mut pids = vec![0; usize::try_from(count).unwrap_or(0) + 256];
    let size = size_of_val(pids.as_slice()) as libc::c_int;
    // SAFETY: the buffer has the size that it is told.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    pids.truncate(usize::try_from(count).unwrap_or(0));
    pids.retain(|pid| *pid > 1);
    pids
}

/// The sandbox of one check, with a temporary folder that goes with it. Blocking.
#[cfg(target_os = "macos")]
pub(super) struct Sandbox {
    /// Around the temporary one. The checks cannot write here, so they cannot make either
    /// again once they are gone.
    folder: PathBuf,
    temp: PathBuf,
    corepack: PathBuf,
    arguments: Vec<OsString>,
}

#[cfg(target_os = "macos")]
impl Sandbox {
    pub(super) fn new(checkout: &Path, places: &Places) -> io::Result<Self> {
        let root = checkout.canonicalize()?;
        // Short, so that the path of a socket in it still fits.
        let id = Uuid::new_v4().simple().to_string();
        let folder = PathBuf::from("/private/tmp").join(format!("check-{}", &id[..12]));
        let private = |folder: &Path| fs::DirBuilder::new().mode(0o700).create(folder);
        private(&folder)?;
        let mut sandbox = Self {
            temp: folder.join("t"),
            folder,
            corepack: corepack(&places.home),
            arguments: Vec::new(),
        };
        private(&sandbox.temp)?;
        private(&sandbox.bin())?;
        let mktemp = sandbox.bin().join("mktemp");
        fs::write(&mktemp, MKTEMP)?;
        fs::set_permissions(&mktemp, fs::Permissions::from_mode(0o700))?;
        let mut paths = vec![
            ("ROOT".to_owned(), root.clone()),
            ("TEMP".into(), sandbox.temp.clone()),
            ("GIT".into(), root.join(".git")),
            ("GIT_REAL".into(), canonical_prefix(&root.join(".git"))),
            ("CLAUDE".into(), root.join(".claude")),
            ("CODEX".into(), root.join(".codex")),
            ("AGENTS".into(), root.join(".agents")),
            ("HOME".into(), canonical_prefix(&places.home)),
        ];
        // The checkout stays readable if it lies in a private place. A private place in the
        // checkout stays closed.
        let (mut around, mut within) = (String::new(), String::new());
        for path in places.open() {
            let name = format!("OPEN_{}", paths.len());
            let _ = writeln!(around, "(allow file-read* (subpath (param \"{name}\")))");
            paths.push((name, canonical_prefix(&path)));
        }
        for path in &places.private {
            let path = canonical_prefix(path);
            let name = format!("PRIVATE_{}", paths.len());
            let rules = if path.starts_with(&root) && path != root {
                &mut within
            } else {
                &mut around
            };
            let _ = writeln!(
                rules,
                "(deny file-read* file-write* file-link (subpath (param \"{name}\")))"
            );
            paths.push((name, path));
        }
        let mut profile = PROFILE.replace(AROUND, &around).replace(WITHIN, &within);
        // Nor may another folder take the place of one of these or of one around it.
        let mut fixed = BTreeSet::new();
        for folder in &places.repositories {
            let name = format!("REPOSITORY_{}", paths.len());
            let _ = writeln!(
                profile,
                "(deny file-write* file-link (subpath (param \"{name}\")))"
            );
            paths.push((name, folder.join(".git")));
            let inside = |folder: &&Path| folder.starts_with(&root) && *folder != root;
            fixed.extend(folder.ancestors().take_while(inside).map(Path::to_owned));
        }
        for folder in fixed {
            let name = format!("FIXED_{}", paths.len());
            let _ = writeln!(
                profile,
                "(deny file-write-unlink file-write-create (literal (param \"{name}\")))"
            );
            paths.push((name, folder));
        }
        sandbox.arguments = vec!["-p".into(), profile.into()];
        for (name, path) in paths {
            let mut value = OsString::from(format!("{name}="));
            value.push(path);
            sandbox.arguments.extend(["-D".into(), value]);
        }
        Ok(sandbox)
    }

    /// Ends what has left the process group and its parent. Only the sandbox still tells whose
    /// it is: no other one is open for the temporary folder and closed for the one around it.
    fn end_survivors(&self) {
        let name = |path: &Path| CString::new(path.as_os_str().as_bytes());
        let (Ok(folder), Ok(temp)) = (name(&self.folder), name(&self.temp)) else {
            return;
        };
        // Again, as one may have started another meanwhile.
        for _ in 0..100 {
            let mut left = processes();
            left.retain(|pid| {
                may_write(*pid, &folder) == Some(false) && may_write(*pid, &temp) == Some(true)
            });
            if left.is_empty() {
                return;
            }
            for pid in left {
                // SAFETY: kill has no memory effects, and the process is one of the check.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        tracing::warn!("Could not end all processes that a check has left behind");
    }

    /// Whether macOS takes these rules, so that a refusal is not mistaken for a failed check.
    pub(super) async fn works(&self) -> bool {
        let mut trial = self.command("/usr/bin/true");
        trial
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        match timeout(Duration::from_secs(10), trial.output()).await {
            Ok(Ok(done)) if done.status.success() => true,
            Ok(Ok(done)) => {
                let why = String::from_utf8_lossy(&done.stderr);
                tracing::error!("The sandbox for checks did not start: {}", why.trim());
                false
            }
            other => {
                tracing::error!("The sandbox for checks did not start: {other:?}");
                false
            }
        }
    }

    pub(super) fn command(&self, program: &str) -> Command {
        let mut command = Command::new(SANDBOX);
        command.args(&self.arguments).arg(program);
        command
    }

    /// Programs in place of those of macOS that do not work in here.
    fn bin(&self) -> PathBuf {
        self.folder.join("bin")
    }

    /// Tools that keep a cache in the home folder get one that they can write.
    pub(super) fn environment(&self, command: &mut Command) {
        let mut path = self.bin().into_os_string();
        if let Some(own) = std::env::var_os("PATH") {
            path.push(":");
            path.push(own);
        }
        command
            .env("PATH", path)
            .env("TMPDIR", &self.temp)
            .env("CARGO_NET_OFFLINE", "true")
            // Not in the empty cache below, as it could fetch nothing.
            .env("COREPACK_HOME", &self.corepack)
            // Git would write to its index just to be faster the next time.
            .env("GIT_OPTIONAL_LOCKS", "0");
        for (name, folder) in [
            ("XDG_CACHE_HOME", "cache"),
            ("npm_config_cache", "npm"),
            // The own one may hold a sign-in.
            ("npm_config_userconfig", "npmrc"),
            ("GOCACHE", "go"),
            ("PIP_CACHE_DIR", "pip"),
            ("CLANG_MODULE_CACHE_PATH", "clang"),
        ] {
            command.env(name, self.temp.join(folder));
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for Sandbox {
    fn drop(&mut self) {
        self.end_survivors();
        let removed = remove(&self.folder).or_else(|_| {
            // Some tools leave folders behind that are read only.
            unlock(&self.folder);
            remove(&self.folder)
        });
        if let Err(e) = removed {
            tracing::warn!("Could not remove the temporary folder of a check: {e}");
        }
    }
}

#[cfg(target_os = "macos")]
fn remove(folder: &Path) -> io::Result<()> {
    match fs::remove_dir_all(folder) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(target_os = "macos")]
fn unlock(folder: &Path) {
    let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o700));
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        // Not through links, which may lead anywhere.
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            unlock(&entry.path());
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) struct Places;

#[cfg(target_os = "linux")]
impl Places {
    pub(super) fn new(_: &Config, _: Vec<PathBuf>) -> Self {
        Self
    }
}

// No Linux check can acquire a sandbox or construct a command without one.
#[cfg(target_os = "linux")]
pub(super) enum Sandbox {}

#[cfg(target_os = "linux")]
impl Sandbox {
    pub(super) fn new(_: &Path, _: &Places) -> std::io::Result<Self> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "check isolation is unavailable on Linux",
        ))
    }

    pub(super) async fn works(&self) -> bool {
        match *self {}
    }

    pub(super) fn command(&self, _: &str) -> tokio::process::Command {
        match *self {}
    }

    pub(super) fn environment(&self, _: &mut tokio::process::Command) {
        match *self {}
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::super::verify::{Failure, run};
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use tokio_util::sync::CancellationToken;

    /// A home with secrets, and a checkout in one of its private places.
    struct Fixture {
        dir: tempfile::TempDir,
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join(".claude/wörk trees/a \"b\" (c)");
            fs::create_dir_all(&root).unwrap();
            fs::create_dir(root.join("keys")).unwrap();
            for file in [
                ".claude/secret",
                ".netrc",
                ".env",
                ".config/new/token",
                ".cargo/bin/tool",
                "Library/Application Support/new/auth.json",
                "key",
                "next/plain",
            ] {
                let file = dir.path().join(file);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, "outside").unwrap();
            }
            fs::write(root.join("keys/secret"), "inside").unwrap();
            Self { dir, root }
        }

        fn places(&self) -> Places {
            let home = self.dir.path().to_owned();
            let private = [".claude", ".netrc", ".missing/x"].map(|p| home.join(p));
            let private = private.into_iter().chain([self.root.join("keys")]);
            Places {
                private: private.collect(),
                repositories: vec![],
                home,
            }
        }

        async fn run(&self, script: &str) -> Result<String, String> {
            self.run_with(self.places(), script).await
        }

        async fn run_with(&self, places: Places, script: &str) -> Result<String, String> {
            let stop = CancellationToken::new();
            match run(None, &[script.into()], &self.root, Some(places), stop).await {
                Ok(words) => Ok(words),
                Err(Failure::Check(words)) => Err(words),
                Err(Failure::Unprotected) => panic!("no sandbox"),
            }
        }

        async fn refuses(&self, script: &str) {
            let words = self.run(script).await.expect_err(script);
            assert!(words.ends_with(NOTE), "{script}: {words}");
            assert!(!words.contains("outside") && !words.contains("inside"));
        }

        async fn allows(&self, script: &str) -> String {
            self.run(script)
                .await
                .unwrap_or_else(|e| panic!("{script}: {e}"))
        }
    }

    #[tokio::test]
    async fn reads_all_but_private_places_and_writes_only_its_own() {
        let f = Fixture::new();
        for open in ["next/plain", ".cargo/bin/tool"] {
            assert_eq!(f.allows(&format!("cat ../../../{open}")).await, "outside");
        }
        // Tools look for settings that most people do not have.
        f.allows("cat ../../../.newrc 2>&1 | grep 'No such file'")
            .await;
        assert_eq!(f.allows("cat /etc/hosts >/dev/null; pwd -P").await, {
            let root = f.root.canonicalize().unwrap();
            root.to_str().unwrap().to_owned()
        });
        f.allows("mkdir a && echo x > a/b && mv a c && rm -r c")
            .await;
        for script in [
            "cat ../../secret",
            "ls ../..",
            "cat ../../../.netrc",
            "cat ../../../.env",
            "cat ../../../.config/new/token",
            "cat '../../../Library/Application Support/new/auth.json'",
            "cat ../../../key",
            "cat keys/secret",
            "ln -s ../../secret link; cat link",
            "ln ../../../.netrc hard && cat hard",
            "echo x >> ../../../next/plain",
            "ln ../../../next/plain hard && echo x >> hard",
            "touch ../../../new",
            "touch /private/tmp/check-escape",
            "mv ../../../next/plain .",
            "chmod 777 ../../../next/plain",
            "mv \"$PWD\" ../moved",
            "cd .. && rmdir a*",
        ] {
            f.refuses(script).await;
        }
        // The same files by other names.
        let home = f.dir.path().canonicalize().unwrap();
        let by_id = |name: &str| {
            let file = fs::metadata(home.join(name)).unwrap();
            format!("cat /.vol/{}/{}", file.dev(), file.ino())
        };
        let on_disk = |name: &str| format!("cat /System/Volumes/Data{}/{name}", home.display());
        for path in [&by_id as &dyn Fn(&str) -> String, &on_disk] {
            assert_eq!(f.allows(&path("next/plain")).await, "outside");
            f.refuses(&path(".netrc")).await;
        }
        assert_eq!(
            fs::read_to_string(home.join("next/plain")).unwrap(),
            "outside"
        );
    }

    #[tokio::test]
    async fn what_later_runs_unconfined_cannot_be_planted() {
        let f = Fixture::new();
        for name in [".git", ".claude", ".codex", ".agents"] {
            f.refuses(&format!("mkdir {name}")).await;
            f.refuses(&format!("mkdir {}", name.to_uppercase())).await;
            f.refuses(&format!("mkdir x; mv x {name}")).await;
            fs::create_dir_all(f.root.join(name).join("hooks")).unwrap();
            fs::write(f.root.join(name).join("hooks/a"), "").unwrap();
            f.refuses(&format!("echo x > {name}/hooks/b")).await;
            f.refuses(&format!("echo x > {}/hooks/a", name.to_uppercase()))
                .await;
            f.refuses(&format!("ln {name}/hooks/a linked && echo x > linked"))
                .await;
            f.refuses(&format!("mv {name} moved")).await;
            f.refuses(&format!("rm -r {name}")).await;
            assert_eq!(
                fs::read(f.root.join(name).join("hooks/a")).unwrap(),
                Vec::<u8>::new()
            );
        }
        // As the file that a worktree has.
        fs::remove_dir_all(f.root.join(".git")).unwrap();
        f.refuses("echo 'gitdir: /x' > .git").await;
        // Tests may well make repositories of their own.
        f.allows("mkdir -p target/.git && echo x > target/.git/config")
            .await;
    }

    #[tokio::test]
    async fn starts_nothing_outside_and_reaches_no_other_machine() {
        let f = Fixture::new();
        let mark = f.dir.path().join("escaped");
        let app = f.root.join("T.app/Contents/MacOS");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("T"),
            format!("#!/bin/sh\ntouch '{}'\n", mark.display()),
        )
        .unwrap();
        fs::set_permissions(app.join("T"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            app.join("../Info.plist"),
            "<plist version=\"1.0\"><dict><key>CFBundleExecutable</key><string>T</string>\
             <key>CFBundleIdentifier</key><string>invalid.cockpit.t</string>\
             <key>LSUIElement</key><true/></dict></plist>",
        )
        .unwrap();
        let job = format!("invalid.cockpit.{}", Uuid::new_v4());
        // Says nothing when it is refused.
        let submit = format!(
            "launchctl submit -l {job} -- /usr/bin/touch '{}'; launchctl list {job}",
            mark.display()
        );
        let outside = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let kill = format!("kill {}", outside.id());
        let socket = format!("/private/tmp/check-{}", &job[job.len() - 8..]);
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        for script in [
            "open -g T.app",
            "osascript -e 'tell application \"Finder\" to count windows'",
            &submit,
            "echo '0 0 1 1 * true' | crontab -",
            "defaults write invalid.cockpit a b",
            &kill,
            "ps ax",
            "curl -sS -m 3 http://192.0.2.1",
            "curl -sS -m 3 http://example.com",
            &format!("nc -U {socket} </dev/null"),
            // A second sandbox would be a wider one.
            "sandbox-exec -p '(version 1)(allow default)' true",
        ] {
            f.refuses(script).await;
        }
        let mut outside = outside;
        assert!(outside.try_wait().unwrap().is_none());
        outside.kill().unwrap();
        outside.wait().unwrap();
        fs::remove_file(socket).unwrap();
        let _ = std::process::Command::new("launchctl")
            .args(["remove", &job])
            .output();
        assert!(!mark.exists());
    }

    #[tokio::test]
    async fn the_usual_tools_work() {
        let f = Fixture::new();
        // With the rules for the real home folder, where the tools are.
        let allows = async |script: &str| {
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            let private = PRIVATE.iter().map(|name| home.join(name)).collect();
            let repositories = vec![];
            let places = Places {
                home,
                private,
                repositories,
            };
            let result = f.run_with(places, script).await;
            result.unwrap_or_else(|e| panic!("{script}: {e}"))
        };
        let write = |name: &str, text: &str| {
            let path = f.root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write(
            "tiny/Cargo.toml",
            "[package]\nname=\"tiny\"\nedition=\"2024\"\n[workspace]\n",
        );
        write(
            "tiny/src/lib.rs",
            "#[test] fn works() {
                let file = std::env::temp_dir().join(\"x\");
                std::fs::write(&file, \"x\").unwrap();
                let l = std::net::TcpListener::bind(\"127.0.0.1:0\").unwrap();
                std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
            }",
        );
        assert!(
            allows("cd tiny && cargo test 2>&1")
                .await
                .contains("1 passed")
        );
        write(
            "test_it.py",
            "import os, socket, tempfile, unittest
class T(unittest.TestCase):
    def test_tcp(self):
        with socket.create_server(('', 0)) as s:
            socket.create_connection(('localhost', s.getsockname()[1])).close()
    def test_unix(self):
        with socket.socket(socket.AF_UNIX) as s, socket.socket(socket.AF_UNIX) as c:
            s.bind(os.path.join(tempfile.mkdtemp(), 'socket')); s.listen()
            c.connect(s.getsockname())
",
        );
        allows("python3 -m unittest test_it 2>&1").await;
        write("Makefile", "all:\n\tcc main.c -o main && ./main\n");
        write(
            "main.c",
            "#include <stdio.h>\nint main() { puts(\"made\"); }",
        );
        let made = allows("make").await;
        assert!(made.ends_with("made"), "{made}");
        // Their own folder of the user is closed, and they do not ask for TMPDIR.
        for made in [
            "",
            "-d",
            "-t x",
            "-qdt x",
            "-d -t x",
            "-dp /nowhere",
            "--directory",
        ] {
            let made = allows(&format!("file=$(mktemp {made}) && ls -d $file")).await;
            assert!(made.starts_with("/private/tmp/check-"), "{made}");
        }
        allows("mktemp x.XXXX && mktemp $TMPDIR/x.XXXX && ! mktemp -z 2>/dev/null").await;
        write(
            "package.json",
            "{\"name\":\"x\",\"scripts\":{\"test\":\"node it.js\"}}",
        );
        write(
            "it.js",
            "const s = require('http').createServer((_, r) => r.end('served')).listen(0, async () => {
                const page = await fetch('http://localhost:' + s.address().port);
                console.log(await page.text()); process.exit();
            });",
        );
        let served = allows("! command -v node >/dev/null && echo served || npm test").await;
        assert!(served.contains("served"));
        for manager in ["pnpm", "yarn"] {
            // It may be there and have fetched nothing yet.
            let known = std::process::Command::new(manager)
                .arg("--version")
                .env("COREPACK_ENABLE_NETWORK", "0")
                .current_dir(&f.root)
                .output();
            if known.is_ok_and(|done| done.status.success()) {
                let served = allows(&format!("{manager} test")).await;
                assert!(served.contains("served"));
            }
        }
        for args in [
            &["init", "-q"][..],
            &["-c", "user.name=a", "-c", "user.email=a@example.invalid"],
        ] {
            let mut git = std::process::Command::new("git");
            git.current_dir(&f.root).args(args);
            if args[0] == "-c" {
                git.args(["commit", "-qm", "First words", "--allow-empty"]);
            }
            assert!(git.status().unwrap().success());
        }
        let git = allows("git status --short && git log --oneline").await;
        assert!(git.contains("tiny/") && git.contains("First words"));
    }

    #[tokio::test]
    async fn the_temporary_folder_is_private_and_always_goes() {
        let f = Fixture::new();
        let words = f
            .allows("stat -f %Lp $TMPDIR; mkdir -p $TMPDIR/a/b; chmod 500 $TMPDIR/a; echo $TMPDIR")
            .await;
        let (mode, temp) = words.split_once('\n').unwrap();
        assert!(mode == "700" && temp.starts_with("/private/tmp/check-") && temp.len() < 40);
        assert!(!Path::new(temp).parent().unwrap().exists());

        let stop = CancellationToken::new();
        let commands = ["echo $TMPDIR > temp; sleep 30".to_owned()];
        let check = run(None, &commands, &f.root, Some(f.places()), stop.clone());
        let cancel = async {
            let file = f.root.join("temp");
            while !fs::read_to_string(&file).is_ok_and(|text| text.ends_with('\n')) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let temp = fs::read_to_string(file).unwrap();
            assert!(Path::new(temp.trim()).exists());
            stop.cancel();
            temp
        };
        let (result, temp) = tokio::join!(check, cancel);
        assert!(matches!(result, Err(Failure::Check(words)) if words.contains("stopped")));
        assert!(!Path::new(temp.trim()).exists());
    }

    #[tokio::test]
    async fn nothing_that_a_check_starts_outlives_it() {
        let f = Fixture::new();
        // Not of the check, and with a sandbox of its own.
        let mut other = std::process::Command::new(SANDBOX)
            .args([
                "-p",
                "(version 1)(allow default)(deny network*)",
                "/bin/sleep",
                "60",
            ])
            .spawn()
            .unwrap();
        let script = "python3 -c '
import os, time
if os.fork() == 0:
    os.setsid()
    if os.fork(): os._exit(0)
    for fd in range(3): os.close(fd)
    open(\"pid\", \"w\").write(str(os.getpid()))
    while True:
        open(\"beat\", \"a\").write(\"x\")
        os.makedirs(os.environ[\"TMPDIR\"], exist_ok=True)
        time.sleep(0.01)
'
while ! [ -s pid ] || ! [ -s beat ]; do sleep 0.05; done; echo $TMPDIR";
        let temp = f.allows(script).await;
        let beats = || fs::metadata(f.root.join("beat")).unwrap().len();
        let before = beats();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(beats(), before);
        assert!(!Path::new(&temp).parent().unwrap().exists());
        assert!(other.try_wait().unwrap().is_none());
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[tokio::test]
    async fn nothing_runs_without_the_sandbox() {
        let f = Fixture::new();
        let mut sandbox = Sandbox::new(&f.root, &f.places()).unwrap();
        assert!(sandbox.works().await);
        sandbox.arguments[1] = "(version 1)(deny default)(no such rule)".into();
        assert!(!sandbox.works().await);
        let gone = f.root.join("gone");
        let commands = ["true".to_owned()];
        let result = run(
            None,
            &commands,
            &gone,
            Some(f.places()),
            CancellationToken::new(),
        );
        assert_eq!(result.await, Err(Failure::Unprotected));
    }
}
