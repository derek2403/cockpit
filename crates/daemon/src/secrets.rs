//! Looks for secrets in what a commit is about to take: files that should not be committed at
//! all, keys and tokens in known forms, and values of the project's own env files. It reports
//! places and names, never a value.
//!
//! It runs on every commit, so all that it reads is bounded, and what it leaves out it says.

mod diff;
mod env;
mod forms;
pub mod hooks;
mod shape;

use std::{
    collections::HashSet,
    ffi::OsString,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::mpsc,
    time::Duration,
};

use protocol::{SecretFinding, SecretKind, SecretsFound};
use sha2::{Digest, Sha256};

use diff::{File, Staged};
use env::EnvValue;

/// For all of it. git and the disk may be slow, and the commit waits.
const LIMIT: Duration = Duration::from_secs(20);
const MAX_LISTED: usize = 50;
const MAX_SKIPPED: usize = 1000;
/// What git lists besides the change, such as the names of env files that it has.
const MAX_NAMES: usize = 1 << 20;
/// How many lines after its first one a key in PEM form may begin.
const PEM_REACH: usize = 4;
/// Set to `off` for one commit, or for the daemon in its env file.
pub const SWITCH: &str = "COCKPIT_COMMIT_CHECK";

/// Which kind of file it is, if its name says that it holds secrets. It errs in both directions.
pub fn file_kind(path: &str) -> Option<&'static str> {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    let (stem, extension) = name.rsplit_once('.').unwrap_or((&name, ""));
    let is_ssh_key = ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"]
        .iter()
        .any(|key| name.starts_with(key))
        && extension != "pub";
    let is_keystore = ["p12", "pfx", "jks", "keystore", "kdbx"].contains(&extension)
        // As Ethereum's own tools name them.
        || name.starts_with("utc--")
        || (extension == "json" && stem.ends_with("keypair"));
    let is_credentials = extension == "json"
        && [
            "credentials",
            "client_secret",
            "service-account",
            "service_account",
        ]
        .iter()
        .any(|start| stem.starts_with(start));
    let is_sign_in = [".netrc", ".npmrc", ".pypirc", ".pgpass", ".git-credentials"];
    if is_env_name(&name) && !is_template(&name) {
        Some("an env file")
    } else if ["pem", "key", "p8"].contains(&extension) || is_ssh_key {
        Some("a key file")
    } else if is_keystore {
        Some("a keystore")
    } else if is_credentials || is_sign_in.contains(&name.as_str()) {
        Some("a file for sign-ins")
    } else {
        None
    }
}

fn is_env_name(name: &str) -> bool {
    name == ".env" || name.starts_with(".env.") || name.ends_with(".env")
}

fn is_template(name: &str) -> bool {
    let extension = name.rsplit('.').next().unwrap_or_default();
    ["example", "sample", "template", "dist"].contains(&extension)
}

/// Files in which a value needs no quotes.
fn is_settings(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    let extension = name.rsplit('.').next().unwrap_or_default();
    is_env_name(&name)
        || file_kind(path).is_some()
        || name.contains("dockerfile")
        || [
            "ini",
            "toml",
            "yaml",
            "yml",
            "properties",
            "cfg",
            "conf",
            "sh",
            "bash",
            "zsh",
            "fish",
        ]
        .contains(&extension)
}

/// Whether the lines of a file show that it is not what its name says: a certificate or a public
/// key, or settings of npm without a sign-in, which many projects share.
fn is_harmless(file: &File) -> bool {
    let has = |mark: &str| file.lines.iter().any(|(_, line)| line.contains(mark));
    let is_public = has("-----BEGIN CERTIFICATE") || has("-----BEGIN PUBLIC KEY");
    let name = file.path.rsplit('/').next().unwrap_or_default();
    !file.skipped
        && match name {
            ".npmrc" => !has("_auth") && !has("_password"),
            _ => is_public && !has("PRIVATE KEY"),
        }
}

/// Whether the key that the line at `at` announces really follows, here or in the next lines.
fn has_pem_key(lines: &[(u32, String)], at: usize) -> bool {
    let Some(end) = forms::pem_begin(&lines[at].1) else {
        return false;
    };
    let next = lines[at + 1..].iter().take(PEM_REACH);
    forms::has_pem_body(&lines[at].1[end..])
        || next.into_iter().any(|(_, l)| forms::has_pem_body(l))
}

fn scan_file(file: &File, values: &env::Values, findings: &mut Vec<SecretFinding>) {
    let mut report = |line, kind, name: &str, from: Option<&str>| {
        findings.push(SecretFinding {
            path: file.path.clone(),
            line,
            kind,
            name: name.to_owned(),
            from: from.map(str::to_owned),
        });
    };
    let of_secrets = file_kind(&file.path);
    if let Some(what) = of_secrets.filter(|_| file.is_new && !is_harmless(file)) {
        // Its lines would only say the same again.
        return report(None, SecretKind::File, what, None);
    }
    let is_settings = is_settings(&file.path);
    let name = file.path.rsplit('/').next().unwrap_or_default();
    let is_env = is_env_name(&name.to_lowercase());
    for (at, (number, line)) in file.lines.iter().enumerate() {
        let number = Some(*number);
        let known: Vec<&EnvValue> = values.find(line);
        for value in &known {
            report(number, SecretKind::EnvValue, &value.name, Some(&value.from));
        }
        let mut found = forms::find(line, is_settings);
        if has_pem_key(&file.lines, at) {
            found.push(forms::pem());
        }
        // In a file of this kind also what is no more than a password that somebody has chosen.
        if found.is_empty()
            && is_env
            && let Some((name, _)) =
                env::assignment(line).filter(|(name, v)| env::is_secret(name, v))
        {
            found.push((SecretKind::Assigned, name.to_owned()));
        }
        // That it only looks like a secret is no news then.
        found.retain(|(kind, _)| known.is_empty() || *kind != SecretKind::Assigned);
        for (kind, name) in found {
            report(number, kind, &name, None);
        }
    }
}

/// All that looks like a secret in the change, by file and line.
fn scan(staged: &Staged, values: &[EnvValue]) -> Vec<SecretFinding> {
    let values = env::Values::new(values);
    let mut findings = Vec::new();
    for file in &staged.files {
        scan_file(file, &values, &mut findings);
    }
    findings.sort();
    findings.dedup();
    findings
}

fn report(mut findings: Vec<SecretFinding>, staged: &Staged) -> SecretsFound {
    let seen = if findings.is_empty() {
        String::new()
    } else {
        let text = serde_json::to_vec(&findings).unwrap_or_default();
        Sha256::digest(text)[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    };
    let more = findings.len().saturating_sub(MAX_LISTED) as u32;
    findings.truncate(MAX_LISTED);
    // A file that is reported for its name needs no second word.
    let named: HashSet<&str> = findings.iter().map(|f| f.path.as_str()).collect();
    let skipped = staged.files.iter().filter(|file| file.skipped);
    let skipped = skipped.filter(|file| !named.contains(file.path.as_str()));
    let skipped = skipped.take(MAX_SKIPPED).map(|f| f.path.clone()).collect();
    SecretsFound {
        findings,
        more,
        skipped,
        cut: staged.cut,
        seen,
    }
}

/// Where and how git is run.
#[derive(Debug, Clone)]
pub struct Place {
    pub git: PathBuf,
    /// Anywhere in the working tree.
    pub dir: PathBuf,
    /// In place of the inherited ones; `None` removes one.
    pub env: Vec<(OsString, Option<OsString>)>,
    /// Files that the user has confirmed by name. What they hold is no news.
    pub confirmed: Vec<String>,
}

impl Place {
    fn command(&self, dir: &Path) -> Command {
        let mut command = Command::new(&self.git);
        command.args(["-c", "core.fsmonitor=false", "-c", diff::BIG_FILE]);
        for (key, value) in &self.env {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        command
            .current_dir(dir)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    /// The first `max` bytes, and whether there were more.
    fn read(mut command: Command, max: usize) -> Result<(Vec<u8>, bool), String> {
        let fail = |e: std::io::Error| format!("cannot run git: {e}");
        let mut child = command.stdout(Stdio::piped()).spawn().map_err(fail)?;
        let mut out = Vec::new();
        let read = match child.stdout.take() {
            Some(stdout) => stdout.take(max as u64 + 1).read_to_end(&mut out),
            None => Ok(0),
        };
        let cut = out.len() > max;
        if cut || read.is_err() {
            out.truncate(max);
            let _ = child.kill();
        }
        let status = child.wait().map_err(fail)?;
        read.map_err(fail)?;
        if !cut && !status.success() {
            return Err("git could not say what is staged".into());
        }
        Ok((out, cut))
    }

    fn line(&self, args: &[&str]) -> Option<String> {
        let mut command = self.command(&self.dir);
        command.args(args);
        let (out, _) = Self::read(command, MAX_NAMES).ok()?;
        let line = String::from_utf8_lossy(&out)
            .trim_end_matches('\n')
            .to_owned();
        Some(line).filter(|line| !line.is_empty())
    }

    /// What the commit would add to `base`, or to the last commit.
    fn staged(&self, base: Option<&str>) -> Result<Staged, String> {
        let mut command = self.command(&self.dir);
        command.args(["diff", "--cached"]).args(diff::ARGS);
        command.args(base).arg("--");
        let (out, cut) = Self::read(command, diff::MAX_OUTPUT)?;
        Ok(diff::parse(&out, cut))
    }

    /// Those of these paths that the last commit of the working tree at `root` has.
    fn committed(&self, root: &Path, paths: &[String]) -> HashSet<String> {
        if paths.is_empty() {
            return HashSet::new();
        }
        let mut command = self.command(root);
        // A hook is told about its own working tree only, and this may be another one.
        for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
            command.env_remove(key);
        }
        command.args(["ls-tree", "-r", "-z", "--name-only", "HEAD", "--"]);
        command.args(paths);
        // Without a commit there are none.
        let (out, _) = Self::read(command, MAX_NAMES).unwrap_or_default();
        let names = out.split(|&b| b == 0).filter(|name| !name.is_empty());
        names
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect()
    }

    fn env_values(&self) -> Vec<EnvValue> {
        let Some(root) = self.line(&["rev-parse", "--show-toplevel"]) else {
            return Vec::new();
        };
        let mut roots = vec![PathBuf::from(root)];
        // A linked working tree seldom has env files, but whoever works there knows the others.
        let common = self.line(&["rev-parse", "--path-format=absolute", "--git-common-dir"]);
        let main = common.map(PathBuf::from);
        let main = main
            .filter(|dir| dir.ends_with(".git"))
            .and_then(|dir| Some(dir.parent()?.to_owned()));
        roots.extend(main.filter(|main| *main != roots[0]));
        let mut values = Vec::new();
        for root in roots {
            let files = env::files(&root);
            let committed = self.committed(&root, &files);
            for path in files.iter().filter(|path| !committed.contains(*path)) {
                env::read(&root, path, &mut values);
            }
        }
        values
    }

    fn look(&self) -> Result<SecretsFound, String> {
        let staged = self.staged(None)?;
        if staged.files.is_empty() {
            return Ok(report(Vec::new(), &staged));
        }
        let values = self.env_values();
        let mut findings = scan(&staged, &values);
        findings.retain(|finding| !self.confirmed.contains(&finding.path));
        // What a merge, a cherry-pick or a rebase brings in has been committed already. New is
        // what neither side has.
        for other in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REBASE_HEAD"] {
            if findings.is_empty() {
                break;
            }
            if let Some(other) = self.line(&["rev-parse", "--quiet", "--verify", other]) {
                let other = scan(&self.staged(Some(&other))?, &values);
                findings.retain(|finding| other.contains(finding));
            }
        }
        Ok(report(findings, &staged))
    }

    /// Looks at what is staged. Blocking, but not for longer than [`LIMIT`].
    pub fn check(self) -> Result<SecretsFound, String> {
        let (done, result) = mpsc::channel();
        // A thread of its own, so that neither a slow disk nor a mistake in here stops a commit.
        std::thread::spawn(move || {
            let _ = done.send(self.look());
        });
        result.recv_timeout(LIMIT).map_err(|e| match e {
            mpsc::RecvTimeoutError::Timeout => "it took too long".to_owned(),
            mpsc::RecvTimeoutError::Disconnected => "it failed".to_owned(),
        })?
    }
}

/// A name for a terminal: without characters that would move its cursor.
fn plain(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

/// What was left out, in one line.
pub fn not_checked(found: &SecretsFound) -> Option<String> {
    let mut words = Vec::new();
    if !found.skipped.is_empty() {
        let first: Vec<String> = found
            .skipped
            .iter()
            .take(3)
            .map(|path| plain(path))
            .collect();
        let rest = found.skipped.len() - first.len();
        let rest = if rest > 0 {
            format!(" and {rest} more")
        } else {
            String::new()
        };
        words.push(format!(
            "Not checked for secrets, as binary or very large: {}{rest}.",
            first.join(", ")
        ));
    }
    if found.cut {
        words.push(
            "The change is very large, so only its beginning was checked for secrets.".into(),
        );
    }
    (!words.is_empty()).then(|| words.join(" "))
}

/// `cockpit check-commit`, in the repository of the current directory.
pub fn check_commit() -> ExitCode {
    if std::env::var_os(SWITCH).is_some_and(|value| value == "off") {
        return ExitCode::SUCCESS;
    }
    let place = Place {
        git: "git".into(),
        dir: ".".into(),
        env: Vec::new(),
        confirmed: Vec::new(),
    };
    let found = match place.check() {
        Ok(found) => found,
        // A check that is broken must not keep anybody from working.
        Err(e) => {
            eprintln!("cockpit: the check for secrets did not work, so nothing was checked: {e}");
            return ExitCode::SUCCESS;
        }
    };
    if let Some(words) = not_checked(&found) {
        eprintln!("cockpit: {words}");
    }
    if found.findings.is_empty() {
        return ExitCode::SUCCESS;
    }
    eprintln!("cockpit stopped this commit, as it seems to hold secrets:");
    for finding in &found.findings {
        eprintln!("  {}  {}", plain(&finding.place()), plain(&finding.what()));
    }
    if found.more > 0 {
        eprintln!("  and {} more", found.more);
    }
    eprintln!(
        "Take each one out of the file, or unstage the file, and commit again. If one is truly \
         not a secret, ask the user before you skip this check. Only if they agree, put \
         {SWITCH}=off before the git command of this one commit."
    );
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests;
