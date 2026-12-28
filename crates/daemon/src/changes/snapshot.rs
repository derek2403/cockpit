//! The files of a repository that differ from its last commit.

use std::{
    ffi::OsStr,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use protocol::{ChangeKind, ChangedFile};
use sha2::{Digest, Sha256};

use super::{
    git::{Git, Scratch, failure},
    os,
};
use crate::routes::ApiFailure;

const MAX_FILES: usize = 1000;
const SUBMODULE: &str = "160000";
const LINK: &str = "120000";
const EXECUTABLE: &str = "100755";
/// Compares with our index, which is that of the last commit. Naming the commit gives the same, but
/// takes git a second for a file in the first folders of a large repository.
/// Text converters and external diff programs would run what the repository says.
pub const DIFF: [&str; 7] = [
    "diff",
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--ignore-submodules=dirty",
    "--submodule=short",
    "--find-renames",
];

pub struct Repo {
    /// At the top of the repository, as all paths begin there.
    pub git: Git,
    pub(super) top: PathBuf,
    pub(super) git_dir: PathBuf,
    /// Of the folder, with a slash at the end; empty at the top.
    pub(super) prefix: String,
}

/// Where the repository is now.
#[derive(Debug, PartialEq)]
pub struct Place {
    pub branch: Option<String>,
    pub head: Option<String>,
    /// The last commit, or the empty tree before the first one.
    pub base: String,
}

impl Repo {
    /// `None` if the folder is in no repository.
    pub async fn open(git: &Git) -> Result<Option<Self>, ApiFailure> {
        let args = [
            "rev-parse",
            "--show-toplevel",
            "--show-prefix",
            "--absolute-git-dir",
        ];
        let ran = git.read_some(None, args, 64 << 10).await?;
        if !ran.is_ok() {
            let words = ran.words();
            let is_none = ["not a git repository", "must be run in a work tree"];
            return match is_none.iter().any(|part| words.contains(part)) {
                true => Ok(None),
                false => Err(failure(words)),
            };
        }
        let text = String::from_utf8(ran.out).unwrap_or_default();
        let lines: Vec<&str> = text.split('\n').collect();
        let [top, prefix, git_dir, ""] = lines[..] else {
            return Err(failure(
                "The path of this folder is too unusual for this view",
            ));
        };
        Ok(Some(Self {
            git: git.at(top.into()),
            top: top.into(),
            git_dir: git_dir.into(),
            prefix: prefix.into(),
        }))
    }

    pub fn within(&self) -> String {
        self.prefix.trim_end_matches('/').to_owned()
    }

    /// What has to be finished before anything else can be committed.
    pub fn unfinished(&self) -> Option<&'static str> {
        [
            ("rebase-merge", "A rebase"),
            ("rebase-apply", "A rebase"),
            ("MERGE_HEAD", "A merge"),
            ("CHERRY_PICK_HEAD", "A cherry-pick"),
            ("REVERT_HEAD", "A revert"),
        ]
        .into_iter()
        .find(|(file, _)| self.git_dir.join(file).exists())
        .map(|(_, what)| what)
    }

    pub async fn place(&self) -> Result<Place, ApiFailure> {
        let branch = ["symbolic-ref", "-q", "--short", "HEAD"];
        let head = ["rev-parse", "-q", "--verify", "HEAD^{commit}"];
        let (branch, head) = tokio::join!(self.git.line(&branch), self.git.line(&head));
        let (branch, head) = (branch?, head?);
        let base = match &head {
            Some(head) => head.clone(),
            None if branch.is_none() => return Err(failure("git cannot read the last commit")),
            None => self.nothing().await?,
        };
        Ok(Place { branch, head, base })
    }

    /// The id of the empty tree, which depends on the kind of ids in this repository.
    pub async fn nothing(&self) -> Result<String, ApiFailure> {
        let args = ["hash-object", "-t", "tree", "--stdin"];
        let id = self.git.line(&args).await?;
        id.ok_or_else(|| failure("git does not answer"))
    }
}

/// One changed file, with what the wire does not need.
pub struct Entry {
    pub file: ChangedFile,
    pub path: Vec<u8>,
    pub from: Option<Vec<u8>>,
    /// Mode and object in the last commit.
    before: String,
    pub(super) is_submodule: bool,
    /// Not a link or the like, neither before nor now.
    pub(super) is_plain: bool,
}

impl Entry {
    /// Mode and object in the last commit, if it is there.
    pub(super) fn base(&self) -> Option<(&str, &str)> {
        let base = self.before.split_once(' ')?;
        (base.0 != "000000").then_some(base)
    }

    /// Of what the last commit has and of the file on the disk. The latter by its times, size
    /// and inode, like git itself does it, as reading them all may take long.
    async fn fingerprint(&self, repo: &Repo) -> String {
        let on_disk = repo.top.join(os(&self.path));
        let now = match fs::symlink_metadata(&on_disk) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => "gone".to_owned(),
            Err(e) => e.kind().to_string(),
            // Its files are another repository's; only the commit there counts.
            Ok(_) if self.is_submodule => {
                let git = repo.git.at(on_disk);
                let head = git.line(&["rev-parse", "-q", "--verify", "HEAD"]).await;
                head.ok().flatten().unwrap_or_default()
            }
            Ok(meta) => stamp(&meta),
        };
        let from = self.from.as_deref().unwrap_or_default();
        digest(&[&self.path, from, self.before.as_bytes(), now.as_bytes()])
    }

    pub async fn is_unchanged(&self, repo: &Repo) -> bool {
        self.fingerprint(repo).await == self.file.fingerprint
    }
}

/// Another one for whatever changes in a file, without reading it.
pub(super) fn stamp(meta: &fs::Metadata) -> String {
    format!(
        "{} {} {} {}.{} {}.{}",
        meta.ino(),
        meta.mode(),
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec()
    )
}

pub(super) fn digest(parts: &[&[u8]]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.len().to_le_bytes());
        hash.update(part);
    }
    let hash = hash.finalize();
    hash[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub struct Snapshot {
    scratch: Scratch,
    pub entries: Vec<Entry>,
    pub total: u32,
}

impl Snapshot {
    /// Of the whole folder, or of these paths only.
    pub async fn take(
        repo: &Repo,
        place: &Place,
        only: Option<&Vec<Vec<u8>>>,
    ) -> Result<Self, ApiFailure> {
        let scratch = Scratch::new()?;
        let index = scratch.index();
        let git = &repo.git;
        reset(repo, place, &index).await?;

        let prefix = [repo.prefix.as_bytes().to_vec()];
        let scope: Vec<&OsStr> = match only {
            Some(paths) => paths.iter().map(|path| os(path)).collect(),
            None if repo.prefix.is_empty() => Vec::new(),
            None => prefix.iter().map(|path| os(path)).collect(),
        };
        let args = |args: &[&'static str]| -> Vec<&OsStr> {
            let args = args.iter().map(|arg| OsStr::new(*arg));
            args.chain([OsStr::new("--")])
                .chain(scope.iter().copied())
                .collect()
        };
        let others = args(&["ls-files", "--others", "--exclude-standard", "-z"]);
        let conflicts = args(&["ls-files", "--unmerged", "-z"]);
        // Staged in spite of a .gitignore, as they would not be among the others.
        let mut staged = vec![
            "diff-index",
            "--cached",
            "--name-only",
            "--no-renames",
            "-z",
        ];
        staged.extend(["--diff-filter=A", "--ignore-submodules=dirty"]);
        let mut staged: Vec<&OsStr> = staged.into_iter().map(OsStr::new).collect();
        staged.push(OsStr::new(&place.base));
        staged.push(OsStr::new("--"));
        staged.extend(&scope);
        let (others, conflicts, staged) = tokio::try_join!(
            git.read(Some(&index), others, Vec::new()),
            git.read(None, conflicts, Vec::new()),
            git.read(None, staged, Vec::new()),
        )?;

        let is_nested = |path: &&[u8]| path.ends_with(b"/");
        let nested: Vec<&[u8]> = parts(&others).filter(is_nested).collect();
        let mut new: Vec<&[u8]> = parts(&others).filter(|path| !is_nested(path)).collect();
        for path in parts(&staged) {
            let is_file = fs::symlink_metadata(repo.top.join(os(path)))
                .is_ok_and(|meta| !meta.is_dir() || meta.is_symlink());
            if is_file && !new.contains(&path) {
                new.push(path);
            }
        }
        let left_out = new.len().saturating_sub(MAX_FILES);
        new.truncate(MAX_FILES);
        if !new.is_empty() {
            let mut add = vec!["add", "--intent-to-add", "--force"];
            add.extend(["--pathspec-from-file=-", "--pathspec-file-nul"]);
            git.read(Some(&index), add, joined(new.iter().copied()))
                .await?;
        }

        let compare = |finds: &'static str| {
            let mut args: Vec<&OsStr> = DIFF.iter().map(OsStr::new).collect();
            args.extend(["--raw", "--no-abbrev", "-z", finds].map(OsStr::new));
            args.push(OsStr::new("--"));
            args.extend(&scope);
            git.read(Some(&index), args, Vec::new())
        };
        let raw = match compare("--numstat").await {
            Ok(raw) => raw,
            // One file that cannot be read must not hide the others.
            Err(_) => compare("--no-renames").await?,
        };
        let mut entries = parse(&raw)?;
        let total = entries.len() + left_out + nested.len();
        entries.truncate(MAX_FILES);
        let conflicts: Vec<&[u8]> = parts(&conflicts)
            .filter_map(|line| line.splitn(2, |&b| b == b'\t').nth(1))
            .collect();
        for entry in &mut entries {
            if conflicts.contains(&entry.path.as_slice()) {
                entry.file.blocked = Some("Has a conflict that is not marked as solved".into());
            }
            entry.file.fingerprint = entry.fingerprint(repo).await;
        }
        entries.extend(nested.into_iter().take(MAX_FILES).map(nested_repository));
        Ok(Self {
            scratch,
            entries,
            total: total as u32,
        })
    }

    pub fn index(&self) -> PathBuf {
        self.scratch.index()
    }

    pub fn find(&self, path: &str, fingerprint: &str) -> Option<&Entry> {
        let mut entries = self.entries.iter();
        entries.find(|e| e.file.path == path && e.file.fingerprint == fingerprint)
    }

    /// Makes the index that of the last commit with only `picked` changed.
    pub async fn stage(
        &self,
        repo: &Repo,
        place: &Place,
        picked: &[&Entry],
    ) -> Result<(), ApiFailure> {
        let index = self.index();
        reset(repo, place, &index).await?;
        let is_gone = |entry: &&&Entry| entry.file.kind == ChangeKind::Deleted;
        let gone = picked.iter().filter(is_gone).map(|e| e.path.as_slice());
        let gone = gone.chain(picked.iter().filter_map(|e| e.from.as_deref()));
        let there = picked.iter().filter(|entry| !is_gone(entry));
        for (how, paths) in [
            ("--force-remove", joined(gone)),
            ("--add", joined(there.map(|e| e.path.as_slice()))),
        ] {
            if !paths.is_empty() {
                let args = ["update-index", "--replace", how, "-z", "--stdin"];
                repo.git.read(Some(&index), args, paths).await?;
            }
        }
        Ok(())
    }
}

/// Fills `index` with the last commit. It starts as a copy of the user's, so that git need not
/// read the files that have not changed.
async fn reset(repo: &Repo, place: &Place, index: &Path) -> Result<(), ApiFailure> {
    let copy = || {
        let own = repo.git_dir.join("index");
        // Git takes a file changed no earlier than its index for one that it has to read. With
        // the time of the copy, one changed right after a commit could pass for unchanged.
        let modified = fs::metadata(&own)?.modified()?;
        fs::copy(own, index)?;
        fs::File::open(index)?.set_modified(modified)
    };
    match copy() {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(failure(format!("Cannot read git's index: {e}")));
        }
        _ => {}
    }
    let args = match &place.head {
        Some(head) => vec!["read-tree", "--reset", head],
        None => vec!["read-tree", "--empty"],
    };
    repo.git.read(Some(index), args, Vec::new()).await.map(drop)
}

pub(super) fn parts(list: &[u8]) -> impl Iterator<Item = &[u8]> {
    list.split(|&b| b == 0).filter(|part| !part.is_empty())
}

pub(super) fn joined<'a>(paths: impl Iterator<Item = &'a [u8]>) -> Vec<u8> {
    paths
        .flat_map(|path| [path, b"\0"])
        .flatten()
        .copied()
        .collect()
}

fn nested_repository(path: &[u8]) -> Entry {
    let path = path.strip_suffix(b"/").unwrap_or(path);
    let mut entry = Entry {
        file: file(path, None, ChangeKind::Added),
        path: path.to_vec(),
        from: None,
        before: String::new(),
        is_submodule: true,
        is_plain: false,
    };
    entry.file.secret = false;
    entry.file.blocked = Some("Is a repository of its own, inside this one".into());
    entry
}

fn file(path: &[u8], from: Option<&[u8]>, kind: ChangeKind) -> ChangedFile {
    let text = |path: &[u8]| String::from_utf8_lossy(path).into_owned();
    let path = text(path);
    ChangedFile {
        secret: kind != ChangeKind::Deleted && is_secret(&path),
        from: from.map(text),
        kind,
        added: None,
        removed: None,
        note: None,
        blocked: None,
        fingerprint: String::new(),
        path,
    }
}

/// Reads the output of `git diff --raw --numstat -z`: first all of the one, then of the other.
pub fn parse(raw: &[u8]) -> Result<Vec<Entry>, ApiFailure> {
    let odd = || failure("git answered in an unknown way");
    let mut entries: Vec<Entry> = Vec::new();
    let mut fields = raw.split(|&b| b == 0);
    while let Some(field) = fields.next() {
        if field.is_empty() {
            continue;
        }
        if let Some(meta) = field.strip_prefix(b":") {
            let meta = String::from_utf8_lossy(meta);
            let [old, new, object, _, status] = meta.split(' ').collect::<Vec<_>>()[..] else {
                return Err(odd());
            };
            let first = fields.next().ok_or_else(odd)?;
            let kind = match status.as_bytes().first() {
                Some(b'A') => ChangeKind::Added,
                Some(b'D') => ChangeKind::Deleted,
                Some(b'R') => ChangeKind::Renamed,
                Some(b'T') => ChangeKind::TypeChanged,
                _ => ChangeKind::Modified,
            };
            let (path, from) = match kind {
                ChangeKind::Renamed => (fields.next().ok_or_else(odd)?, Some(first)),
                _ => (first, None),
            };
            let mut file = file(path, from, kind);
            file.note = note(old, new).map(str::to_owned);
            entries.push(Entry {
                file,
                path: path.to_vec(),
                from: from.map(<[u8]>::to_vec),
                before: format!("{old} {object}"),
                is_submodule: [old, new].contains(&SUBMODULE),
                is_plain: kind != ChangeKind::TypeChanged
                    && ![old, new]
                        .iter()
                        .any(|mode| [SUBMODULE, LINK].contains(mode)),
            });
            continue;
        }
        let mut stat = field.splitn(3, |&b| b == b'\t');
        let mut count = || std::str::from_utf8(stat.next()?).ok()?.parse().ok();
        let (added, removed) = (count(), count());
        let path = match stat.next() {
            Some(b"") => fields.nth(1),
            path => path,
        };
        let path = path.ok_or_else(odd)?;
        // Both lists have the same order.
        if let Some(entry) = entries.iter_mut().find(|entry| entry.path == path) {
            (entry.file.added, entry.file.removed) = (added, removed);
        }
    }
    Ok(entries)
}

fn note(old: &str, new: &str) -> Option<&'static str> {
    match (old, new) {
        (SUBMODULE, _) | (_, SUBMODULE) => Some("submodule"),
        (_, LINK) => Some("symbolic link"),
        (LINK, EXECUTABLE) => Some("no longer a symbolic link"),
        ("000000", EXECUTABLE) => Some("executable"),
        (_, EXECUTABLE) if old != EXECUTABLE => Some("executable now"),
        (EXECUTABLE, "100644") => Some("no longer executable"),
        (LINK, "100644") => Some("no longer a symbolic link"),
        _ => None,
    }
}

/// Judged by the name alone, so it errs in both directions.
pub(crate) fn is_secret(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    let (stem, extension) = name.rsplit_once('.').unwrap_or((&name, ""));
    let is_template = ["example", "sample", "template", "dist"].contains(&extension);
    let is_env = name == ".env" || name.starts_with(".env.") || extension == "env";
    let is_key = ["pem", "key", "p12", "pfx", "p8", "jks", "keystore"].contains(&extension);
    let is_ssh_key = ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"]
        .iter()
        .any(|key| name.starts_with(key))
        && extension != "pub";
    let is_credentials = extension == "json"
        && [
            "credentials",
            "client_secret",
            "service-account",
            "service_account",
        ]
        .iter()
        .any(|start| stem.starts_with(start));
    let is_known = [".netrc", ".npmrc", ".pypirc", ".pgpass", ".git-credentials"];
    (is_env && !is_template)
        || is_key
        || is_ssh_key
        || is_credentials
        || is_known.contains(&name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_by_name() {
        for name in [
            ".env",
            "a/.env.local",
            "prod.env",
            "x.PEM",
            "tls/server.key",
            "id_rsa",
            "id_ed25519_work",
            "credentials.json",
            "credentials-prod.json",
            ".npmrc",
        ] {
            assert!(is_secret(name), "{name}");
        }
        for name in [
            ".env.example",
            "id_rsa.pub",
            "keys.rs",
            "id_card.png",
            "environment.ts",
            "credentials.rs",
            "a.key/readme.md",
        ] {
            assert!(!is_secret(name), "{name}");
        }
    }

    #[test]
    fn raw_and_counts() {
        let raw = b":100644 100755 aa 00 M\0a\tb\nc\0:100644 100644 bb 00 R090\0old\0new\0\
                    1\t2\ta\tb\nc\0-\t-\t\0old\0new\0";
        let entries = parse(raw).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(entries.len(), 2);
        let a = &entries[0];
        assert_eq!(a.path, b"a\tb\nc");
        assert_eq!((a.file.added, a.file.removed), (Some(1), Some(2)));
        assert_eq!(a.file.note.as_deref(), Some("executable now"));
        let b = &entries[1].file;
        assert_eq!((b.path.as_str(), b.from.as_deref()), ("new", Some("old")));
        assert_eq!((b.kind, b.added), (ChangeKind::Renamed, None));
    }
}
