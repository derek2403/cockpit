//! A way back. Before cockpit replaces files of the user, what is there goes into the
//! repository under references of our own, and from there it can be brought back.
//!
//! Each is a tag of a tree, which tools that list commits do not show. The tree has the bytes as
//! they were on the disk below `files/`, and what was staged below `staged/`; the message of the
//! tag says the rest.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs, io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    },
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use futures_util::{TryStreamExt, stream, stream::StreamExt};
use protocol::{Kept, KeptWhen};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;
use uuid::Uuid;

use super::{
    enter,
    git::{Scratch, failure, run},
    os, parts as pieces,
    snapshot::{Repo, joined, parts, stamp},
    stale,
};
use crate::{
    files::move_to,
    routes::{ApiFailure, bad_request, blocking},
    safe_fs,
    state::now_ms,
};

const REFS: &str = "refs/cockpit/discarded/";
/// For each checkout, of conflicts and of all else.
const MAX_KEPT: usize = 30;
const MAX_BYTES: u64 = 512 << 20;
const MAX_FILES: usize = 2000;
const MAX_OUT: usize = 32 << 20;
const LIMIT: Duration = Duration::from_secs(60);
const AT_ONCE: usize = 8;
/// Of the names in a list.
const NAMES: usize = 20;

/// What is at a path: a file or a link, by the bytes it has.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Blob {
    object: String,
    mode: u32,
    is_link: bool,
}

impl Blob {
    fn is_same(&self, other: &Self) -> bool {
        let is_program = |blob: &Self| blob.mode & 0o100 != 0;
        self.object == other.object
            && self.is_link == other.is_link
            && (self.is_link || is_program(self) == is_program(other))
    }
}

fn is_same(a: &Option<Blob>, b: &Option<Blob>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.is_same(b),
        (a, b) => a.is_none() && b.is_none(),
    }
}

/// Mode, object and stage in the user's index. In a conflict there are several.
pub type Staged = Vec<(String, String, String)>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct State {
    disk: Option<Blob>,
    index: Staged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct File {
    path: String,
    before: State,
    /// What cockpit has left there; `None` if it did not get that far.
    after: Option<State>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    when: KeptWhen,
    time_ms: u64,
    /// The checkout, as all worktrees of a repository share their references.
    top: PathBuf,
    /// The merge that was going on.
    during: Option<String>,
    files: Vec<File>,
}

/// Kept, and not yet complete: [`Keeping::seal`] says what there is after it.
pub struct Keeping {
    pub id: String,
    tag: String,
    tree: String,
    record: Record,
    /// What was read, so that nothing newer is replaced.
    stamps: Vec<Option<String>>,
}

impl Keeping {
    pub fn staged(&self, path: &[u8]) -> &Staged {
        const NONE: &Staged = &Vec::new();
        let mut files = self.record.files.iter();
        let file = files.find(|file| file.path.as_bytes() == path);
        file.map_or(NONE, |file| &file.before.index)
    }

    /// To replace a file, or with `None` to remove it.
    pub fn change(&self, path: &[u8], new: Option<PathBuf>) -> Result<Change, ApiFailure> {
        let mut files = self.record.files.iter();
        let at = files.position(|file| file.path.as_bytes() == path);
        let at = at.ok_or_else(|| failure("A file was not kept"))?;
        Ok(Change {
            path: path.to_vec(),
            was: self.stamps[at].clone(),
            new,
        })
    }

    /// Whether a file is still the one that was kept.
    pub fn is_fresh(&self, repo: &Repo) -> bool {
        let mut files = self.record.files.iter().zip(&self.stamps);
        files.all(|(file, stamp)| {
            look(&repo.top, file.path.as_bytes()).is_ok_and(|now| now == *stamp)
        })
    }

    /// Notes how everything is now, which bringing it back starts from.
    pub async fn seal(mut self, repo: &Repo) -> Result<String, ApiFailure> {
        let paths = self
            .record
            .files
            .iter()
            .map(|file| file.path.clone())
            .collect();
        let (now, _) = read(repo, paths, false).await?;
        for (file, now) in self.record.files.iter_mut().zip(now) {
            file.after = Some(now);
        }
        let tag = write_tag(repo, &self.id, &self.tree, &self.record).await?;
        let name = format!("{REFS}{}", self.id);
        let args = ["update-ref", &name, &tag, &self.tag];
        repo.git.read(None, args, Vec::new()).await?;
        prune(repo).await;
        Ok(self.id)
    }

    /// Nothing has happened after all.
    pub async fn forget(self, repo: &Repo) {
        let _ = delete(repo, &self.id, &self.tag).await;
    }
}

/// Saves how these files and their entries in the index are now. All of them are to exist or to
/// be known to git.
pub async fn keep(
    repo: &Repo,
    paths: impl IntoIterator<Item = Vec<u8>>,
    when: KeptWhen,
    during: Option<String>,
) -> Result<Keeping, ApiFailure> {
    let mut names: Vec<String> = Vec::new();
    for path in paths {
        let name = String::from_utf8(path)
            .map_err(|_| failure("A file has a name that cannot be kept, so nothing was done"))?;
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if names.len() > MAX_FILES {
        return Err(failure(format!(
            "These are more than {MAX_FILES} files, too many to keep a way back"
        )));
    }
    let (mut states, stamps) = read(repo, names.clone(), true).await?;

    // What `git add --intent-to-add` leaves is no version of the file, and nobody misses it.
    let empty = pieces::write(repo, Vec::new()).await?;
    for state in &mut states {
        let is_empty = state.disk.as_ref().is_some_and(|blob| blob.object == empty);
        state
            .index
            .retain(|(_, object, _)| is_empty || *object != empty);
    }
    let scratch = Scratch::new()?;
    let mut lines = Vec::new();
    for (name, state) in names.iter().zip(&states) {
        if let Some(blob) = &state.disk {
            let mode = match blob {
                Blob { is_link: true, .. } => "120000",
                Blob { mode, .. } if mode & 0o100 != 0 => "100755",
                _ => "100644",
            };
            lines.push(format!("{mode} {}\tfiles/{name}\0", blob.object));
        }
        for (mode, object, stage) in &state.index {
            lines.push(format!("{mode} {object}\tstaged/{stage}/{name}\0"));
        }
    }
    let index = scratch.index();
    let args = ["update-index", "--add", "-z", "--index-info"];
    let lines = lines.concat().into_bytes();
    repo.git.read(Some(&index), args, lines).await?;
    let tree = repo.git.read(Some(&index), ["write-tree"], Vec::new());
    let tree = String::from_utf8_lossy(&tree.await?).trim().to_owned();

    let files = names.into_iter().zip(states).map(|(path, before)| File {
        path,
        before,
        after: None,
    });
    let time_ms = now_ms();
    let record = Record {
        when,
        time_ms,
        top: repo.top.clone(),
        during,
        files: files.collect(),
    };
    // They sort by time.
    let id = format!(
        "{time_ms:013}-{}",
        &Uuid::new_v4().simple().to_string()[..8]
    );
    let tag = write_tag(repo, &id, &tree, &record).await?;
    // Has to be new.
    let args = ["update-ref", &format!("{REFS}{id}"), &tag, ""];
    repo.git.read(None, args, Vec::new()).await?;
    Ok(Keeping {
        id,
        tag,
        tree,
        record,
        stamps,
    })
}

async fn write_tag(
    repo: &Repo,
    id: &str,
    tree: &str,
    record: &Record,
) -> Result<String, ApiFailure> {
    let record = serde_json::to_string(record).map_err(|_| failure("Cannot keep the changes"))?;
    let tag = format!(
        "object {tree}\ntype tree\ntag {id}\ntagger cockpit <cockpit@localhost> {} +0000\n\n{record}\n",
        now_ms() / 1000
    );
    let tag = repo.git.read(None, ["mktag"], tag.into_bytes()).await?;
    Ok(String::from_utf8_lossy(&tag).trim().to_owned())
}

async fn delete(repo: &Repo, id: &str, tag: &str) -> Result<(), ApiFailure> {
    let args = ["update-ref", "-d", &format!("{REFS}{id}"), tag];
    repo.git.read(None, args, Vec::new()).await.map(drop)
}

/// Those of this checkout, the latest first, with their ids and tags.
async fn records(repo: &Repo) -> Result<Vec<(String, String, Record)>, ApiFailure> {
    let args = [
        "for-each-ref",
        "--sort=-refname",
        "--format=%(refname)%1f%(objectname)%1f%(contents)%1e",
        REFS,
    ];
    let out = repo.git.read(None, args, Vec::new()).await?;
    let out = String::from_utf8_lossy(&out);
    let record = |text: &str| {
        let mut fields = text.trim().splitn(3, '\u{1f}');
        let id = fields.next()?.strip_prefix(REFS)?.to_owned();
        let tag = fields.next()?.to_owned();
        let record: Record = serde_json::from_str(fields.next()?.trim()).ok()?;
        (record.top == repo.top).then_some((id, tag, record))
    };
    Ok(out.split('\u{1e}').filter_map(record).collect())
}

async fn prune(repo: &Repo) {
    let records = records(repo).await.unwrap_or_default();
    let is_solved = |(_, _, record): &(_, _, Record)| record.when == KeptWhen::Solved;
    // A merge with many conflicts must not push out what was discarded.
    let (solved, others): (Vec<_>, Vec<_>) = records.into_iter().partition(is_solved);
    let old = |list: Vec<_>| list.into_iter().skip(MAX_KEPT);
    for (id, tag, _) in old(solved).chain(old(others)) {
        let _ = delete(repo, &id, &tag).await;
    }
}

/// Only those that are all in the open folder. A merge is always stopped in the whole repository.
fn is_inside(repo: &Repo, record: &Record) -> bool {
    let is_wide = record.when == KeptWhen::Stopped;
    let mut files = record.files.iter();
    files.all(|file| (is_wide || file.path.starts_with(&repo.prefix)) && is_safe(&file.path))
}

/// The tag is in the repository, where others can write as well.
fn is_safe(path: &str) -> bool {
    let is_name = |part: Component| match part {
        Component::Normal(name) => !name.eq_ignore_ascii_case(".git"),
        _ => false,
    };
    !path.is_empty() && !path.contains('\0') && Path::new(path).components().all(is_name)
}

pub async fn list(repo: &Repo) -> Result<Vec<Kept>, ApiFailure> {
    let records = records(repo).await?.into_iter();
    let records = records.filter(|(_, _, record)| is_inside(repo, record));
    let kept = records.map(|(id, _, record)| Kept {
        id,
        time_ms: record.time_ms,
        when: record.when,
        total: record.files.len() as u32,
        files: record
            .files
            .into_iter()
            .take(NAMES)
            .map(|f| f.path)
            .collect(),
    });
    Ok(kept.collect())
}

/// Puts everything back as it was. Without `replace` it answers with those files that have
/// changed since, if there are any, and does nothing.
pub async fn bring_back(
    repo: &Repo,
    id: &str,
    replace: bool,
    during: Option<String>,
) -> Result<Vec<String>, ApiFailure> {
    let records = records(repo).await?.into_iter();
    let mut records = records.filter(|(_, _, record)| is_inside(repo, record));
    let (id, tag, record) = records
        .find(|(known, ..)| known == id)
        .ok_or_else(|| failure("This is not kept any more"))?;
    let names: Vec<String> = record.files.iter().map(|file| file.path.clone()).collect();
    let (states, _) = read(repo, names.clone(), false).await?;
    let is_newer = |(file, now): &(&File, &State)| {
        let expected = file.after.as_ref().map(|after| &after.disk);
        !is_same(&now.disk, &file.before.disk)
            && expected.is_none_or(|expected| !is_same(&now.disk, expected))
    };
    let files = record.files.iter().zip(&states);
    let newer: Vec<String> = files
        .filter(is_newer)
        .map(|(f, _)| f.path.clone())
        .collect();
    if !newer.is_empty() && !replace {
        return Ok(newer);
    }

    let paths = names.into_iter().map(String::into_bytes);
    let keeping = keep(repo, paths, KeptWhen::Replaced, during.clone()).await?;
    let result = async {
        let staging = Staging::new(repo)?;
        // Each takes a process, and there may be a thousand.
        let files = record.files.iter().zip(&states).enumerate();
        let mut restored = Vec::new();
        for (n, (file, now)) in files {
            if let Some(blob) = &file.before.disk
                && !is_same(&now.disk, &file.before.disk)
            {
                restored.push(restore(repo, blob, staging.path(&n.to_string())));
            }
        }
        let restored = stream::iter(restored).buffer_unordered(AT_ONCE);
        restored.try_collect::<Vec<_>>().await?;
        let mut changes = Vec::new();
        let mut lines = Vec::new();
        for ((n, file), now) in record.files.iter().enumerate().zip(&states) {
            let path = file.path.as_bytes();
            if !is_same(&now.disk, &file.before.disk) {
                let has_file = file.before.disk.is_some();
                let new = has_file.then(|| staging.path(&n.to_string()));
                changes.push(keeping.change(path, new)?);
            }
            // What the user has staged since stays, and stages of a merge only make sense in it.
            let is_ours = file
                .after
                .as_ref()
                .is_some_and(|after| after.index == now.index);
            let has_stages = file.before.index.iter().any(|(_, _, stage)| stage != "0");
            if is_ours
                && file.before.index != now.index
                && (!has_stages || (during.is_some() && during == record.during))
            {
                lines.extend(entries(path, &file.before.index, tag.len()));
            }
        }
        replace_files(repo, staging, changes).await?;
        if !lines.is_empty() {
            enter(repo, lines).await?;
        }
        Ok(())
    };
    if let Err(e) = result.await {
        keeping.forget(repo).await;
        return Err(e);
    }
    delete(repo, &id, &tag).await?;
    // After a discard, what was there is the last commit's. Anything else may be missed.
    if newer.is_empty() && record.when == KeptWhen::Discarded {
        keeping.forget(repo).await;
    } else {
        keeping.seal(repo).await?;
    }
    Ok(Vec::new())
}

/// The lines for `git update-index --index-info` that make `staged` all there is of a path.
/// `len` is that of the ids in this repository.
pub fn entries(path: &[u8], staged: &Staged, len: usize) -> Vec<u8> {
    // Mode 0 removes all stages.
    let mut lines = [format!("0 {}\t", "0".repeat(len)).as_bytes(), path, b"\0"].concat();
    for (mode, object, stage) in staged {
        lines.extend_from_slice(format!("{mode} {object} {stage}\t").as_bytes());
        lines.extend_from_slice(path);
        lines.push(0);
    }
    lines
}

/// Of what the user has staged of these.
pub async fn staged(repo: &Repo, paths: &[String]) -> Result<Vec<Staged>, ApiFailure> {
    let mut args = ["ls-files", "--stage", "-z", "--"].map(OsStr::new).to_vec();
    // Too many of them do not fit into a command.
    if paths.len() <= 200 {
        args.extend(paths.iter().map(OsStr::new));
    }
    let out = repo.git.read(None, args, Vec::new()).await?;
    let mut found = vec![Staged::new(); paths.len()];
    let at: std::collections::HashMap<&[u8], usize> = paths
        .iter()
        .enumerate()
        .map(|(n, p)| (p.as_bytes(), n))
        .collect();
    for line in parts(&out) {
        let mut halves = line.splitn(2, |&b| b == b'\t');
        let (Some(about), Some(path)) = (halves.next(), halves.next()) else {
            return Err(failure("git answered in an unknown way"));
        };
        if let Some(&n) = at.get(path) {
            let about = String::from_utf8_lossy(about);
            let mut fields = about.split(' ').map(str::to_owned);
            if let (Some(mode), Some(object), Some(stage)) =
                (fields.next(), fields.next(), fields.next())
            {
                found[n].push((mode, object, stage));
            }
        }
    }
    Ok(found)
}

/// The state of a path on the disk: `None` if no file is there. A path through a link leads out
/// of the repository, and git takes that for no file as well.
fn look(top: &Path, path: &[u8]) -> Result<Option<String>, ApiFailure> {
    Ok(find(top, path)?.map(|meta| stamp(&meta)))
}

fn find(top: &Path, path: &[u8]) -> Result<Option<fs::Metadata>, ApiFailure> {
    let path = Path::new(os(path));
    let mut at = top.to_path_buf();
    let folders = path.parent().into_iter().flat_map(Path::components);
    for folder in folders {
        at.push(folder);
        if !fs::symlink_metadata(&at).is_ok_and(|meta| meta.is_dir()) {
            return Ok(None);
        }
    }
    match fs::symlink_metadata(top.join(path)) {
        Ok(meta) if meta.is_dir() => Ok(None),
        Ok(meta) if meta.is_file() || meta.is_symlink() => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        _ => Err(failure(format!("{} cannot be read", path.display()))),
    }
}

/// Of files and links by their bytes, without any filter. With `write` they are in the repository
/// afterwards.
async fn read(
    repo: &Repo,
    paths: Vec<String>,
    write: bool,
) -> Result<(Vec<State>, Vec<Option<String>>), ApiFailure> {
    let indexes = staged(repo, &paths).await?;
    let metas = paths.iter().map(|path| find(&repo.top, path.as_bytes()));
    let metas: Vec<_> = metas.collect::<Result<_, _>>()?;
    let size: u64 = metas.iter().flatten().map(|meta| meta.len()).sum();
    if size > MAX_BYTES {
        return Err(failure(
            "This is more than 512 MB, too much to keep a way back",
        ));
    }
    let hash = |args: &[&str]| {
        let mut command = repo.git.reading(None);
        command.args(["hash-object", "--no-filters"]);
        if write {
            command.arg("-w");
        }
        command.args(args);
        command
    };
    let found = || paths.iter().zip(&metas);
    let files = found().filter(|(_, meta)| meta.as_ref().is_some_and(|m| m.is_file()));
    let names: Vec<u8> = files.flat_map(|(path, _)| quoted(path)).collect();
    let mut objects = Vec::new();
    if !names.is_empty() {
        let ran = run(hash(&["--stdin-paths"]), names, LIMIT, MAX_OUT).await?;
        if !ran.is_ok() {
            return Err(failure(ran.words()));
        }
        let text = String::from_utf8_lossy(&ran.out).into_owned();
        objects = text.lines().map(str::to_owned).collect();
    }
    let mut objects = objects.into_iter();
    let mut states = Vec::new();
    for ((path, meta), index) in found().zip(indexes) {
        let disk = match meta {
            None => None,
            Some(meta) => {
                let object = if meta.is_symlink() {
                    let link = fs::read_link(repo.top.join(path)).map_err(|_| stale())?;
                    let link = link.as_os_str().as_bytes().to_vec();
                    let ran = run(hash(&["--stdin"]), link, LIMIT, MAX_OUT).await?;
                    ran.is_ok()
                        .then(|| String::from_utf8_lossy(&ran.out).trim().to_owned())
                } else {
                    objects.next()
                };
                Some(Blob {
                    object: object.ok_or_else(|| failure("git cannot read a file"))?,
                    mode: meta.mode() & 0o777,
                    is_link: meta.is_symlink(),
                })
            }
        };
        states.push(State { disk, index });
    }
    let stamps: Vec<_> = metas.iter().map(|m| m.as_ref().map(stamp)).collect();
    // Another program may have written meanwhile.
    for (path, stamp) in paths.iter().zip(&stamps) {
        if look(&repo.top, path.as_bytes())? != *stamp {
            return Err(stale());
        }
    }
    Ok((states, stamps))
}

/// A line for `--stdin-paths`, with quotes where a name would end the line.
fn quoted(path: &str) -> Vec<u8> {
    let mut line = if path.contains(['\n', '\r']) || path.starts_with('"') {
        let mut line = String::from("\"");
        for c in path.chars() {
            match c {
                '\n' => line += "\\n",
                '\r' => line += "\\r",
                '"' | '\\' => line.extend(['\\', c]),
                c => line.push(c),
            }
        }
        line + "\""
    } else {
        path.to_owned()
    };
    line.push('\n');
    line.into_bytes()
}

/// Writes a kept file as a new one at `to`.
async fn restore(repo: &Repo, blob: &Blob, to: PathBuf) -> Result<(), ApiFailure> {
    if blob.is_link {
        let link = pieces::read(repo, &blob.object).await?;
        symlink(os(&link), &to).map_err(cannot)?;
        return Ok(());
    }
    let file = fs::File::create_new(&to).map_err(cannot)?;
    let mut command = repo.git.reading(None);
    command
        .args(["cat-file", "blob", &blob.object])
        .stdin(Stdio::null())
        .stdout(file)
        .stderr(Stdio::null());
    let mut child = command.start().await?;
    let status = timeout(LIMIT, child.wait()).await;
    if !status.is_ok_and(|status| status.is_ok_and(|status| status.success())) {
        return Err(failure("git cannot read what was kept"));
    }
    let mode = fs::Permissions::from_mode(blob.mode & 0o777);
    fs::set_permissions(&to, mode).map_err(cannot)
}

pub fn cannot(e: io::Error) -> ApiFailure {
    failure(format!("Cannot write the files: {e}"))
}

/// Beside the repository's own files, as a rename does not lead to another disk.
pub struct Staging {
    dir: PathBuf,
    keeps: bool,
}

impl Staging {
    pub fn new(repo: &Repo) -> Result<Self, ApiFailure> {
        let dir = repo.git_dir.canonicalize().map_err(cannot)?;
        let dir = dir.join(format!("cockpit-{}", Uuid::new_v4()));
        let mut new = fs::DirBuilder::new();
        new.mode(0o700).create(&dir).map_err(cannot)?;
        Ok(Self { dir, keeps: false })
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.keeps {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

pub struct Change {
    path: Vec<u8>,
    /// The file that may be replaced; `None` if there must not be one.
    was: Option<String>,
    new: Option<PathBuf>,
}

/// Replaces all these files, or none.
pub async fn replace_files(
    repo: &Repo,
    staging: Staging,
    changes: Vec<Change>,
) -> Result<(), ApiFailure> {
    let top = repo.top.clone();
    let floor = repo.top.join(&repo.prefix);
    let state = repo.git.state.clone();
    blocking(move || {
        let _role = state.work_blocking()?;
        Exchange::new(&top, &floor, staging).run(&changes)
    })
    .await?
}

struct Exchange<'a> {
    top: &'a Path,
    /// The open folder, which stays even if nothing is left in it.
    floor: &'a Path,
    staging: Staging,
    /// Where old files were, and where they are.
    out: Vec<(PathBuf, PathBuf)>,
    placed: Vec<PathBuf>,
    made: Vec<PathBuf>,
    emptied: Vec<PathBuf>,
}

impl<'a> Exchange<'a> {
    fn new(top: &'a Path, floor: &'a Path, staging: Staging) -> Self {
        Self {
            top,
            floor,
            staging,
            out: Vec::new(),
            placed: Vec::new(),
            made: Vec::new(),
            emptied: Vec::new(),
        }
    }

    fn run(mut self, changes: &[Change]) -> Result<(), ApiFailure> {
        let result = self.take_out(changes).and_then(|()| {
            self.remove_empty(changes);
            self.put_in(changes)
        });
        if result.is_err() {
            self.undo()?;
        }
        result
    }

    fn take_out(&mut self, changes: &[Change]) -> Result<(), ApiFailure> {
        for change in changes {
            if look(self.top, &change.path)? != change.was {
                return Err(stale());
            }
        }
        for change in changes.iter().filter(|change| change.was.is_some()) {
            let from = self.top.join(os(&change.path));
            let to = self.staging.path(&format!("old-{}", self.out.len()));
            move_to(&from, &to).map_err(cannot)?;
            self.out.push((from, to.clone()));
            // A rename changes nothing but the last of the times in a stamp.
            let now = fs::symlink_metadata(&to).map(|meta| stamp(&meta));
            let is_same = |a: &str, b: &str| {
                a.rsplit_once(' ').map(|(start, _)| start)
                    == b.rsplit_once(' ').map(|(start, _)| start)
            };
            if !now.is_ok_and(|now| change.was.as_ref().is_some_and(|was| is_same(was, &now))) {
                return Err(stale());
            }
        }
        Ok(())
    }

    /// git knows no empty folders, so none is to stay.
    fn remove_empty(&mut self, changes: &[Change]) {
        let gone: HashSet<PathBuf> = changes
            .iter()
            .filter(|change| change.was.is_some() && change.new.is_none())
            .map(|change| self.top.join(os(&change.path)))
            .collect();
        for path in gone {
            for folder in path.ancestors().skip(1) {
                let is_below = folder != self.floor && folder.starts_with(self.floor);
                // Fails for one that has anything in it.
                if !is_below || safe_fs::remove_dir(folder).is_err() {
                    break;
                }
                self.emptied.push(folder.to_path_buf());
            }
        }
    }

    fn put_in(&mut self, changes: &[Change]) -> Result<(), ApiFailure> {
        for change in changes {
            let Some(new) = &change.new else { continue };
            let to = self.top.join(os(&change.path));
            let folders = to.ancestors().skip(1);
            let mut missing: Vec<&Path> = folders
                .take_while(|folder| *folder != self.top && fs::symlink_metadata(folder).is_err())
                .collect();
            while let Some(folder) = missing.pop() {
                safe_fs::create_dir(folder).map_err(cannot)?;
                self.made.push(folder.to_path_buf());
            }
            // Neither replaces anything nor follows a link.
            move_to(new, &to).map_err(|e| match e.kind() {
                io::ErrorKind::AlreadyExists => failure(format!(
                    "Something else is in the way of {}",
                    String::from_utf8_lossy(&change.path)
                )),
                _ => cannot(e),
            })?;
            self.placed.push(to);
        }
        Ok(())
    }

    fn undo(&mut self) -> Result<(), ApiFailure> {
        for (n, path) in self.placed.iter().enumerate().rev() {
            let _ = move_to(path, &self.staging.path(&format!("new-{n}")));
        }
        for folder in self.made.iter().rev() {
            let _ = safe_fs::remove_dir(folder);
        }
        for folder in self.emptied.iter().rev() {
            let _ = safe_fs::create_dir(folder);
        }
        for (from, to) in self.out.iter().rev() {
            if move_to(to, from).is_err() {
                self.staging.keeps = true;
            }
        }
        match self.staging.keeps {
            true => Err(bad_request(&format!(
                "Files changed at the same moment. The earlier ones are in {}",
                self.staging.dir.display()
            ))),
            false => Ok(()),
        }
    }
}

/// So that a file which only its owner may read stays that way.
pub fn like(old: Option<&Path>, new: &Path) -> Result<(), ApiFailure> {
    let Some(Ok(old)) = old.map(fs::symlink_metadata) else {
        return Ok(());
    };
    let now = fs::symlink_metadata(new).map_err(cannot)?;
    if !old.is_file() || !now.is_file() {
        return Ok(());
    }
    let mode = old.mode() & 0o666;
    let runs = if now.mode() & 0o100 != 0 {
        mode >> 2 & 0o111
    } else {
        0
    };
    let mode = fs::Permissions::from_mode(mode | runs);
    fs::set_permissions(new, mode).map_err(cannot)
}

/// Files as an index has them, written below `to` in the staging folder, with the filters that
/// the repository has for them.
pub async fn write_out(
    repo: &Repo,
    index: Option<&Path>,
    stage: Option<&str>,
    paths: &[&[u8]],
    staging: &Staging,
) -> Result<PathBuf, ApiFailure> {
    let to = staging.path("base");
    if paths.is_empty() {
        return Ok(to);
    }
    fs::create_dir_all(&to).map_err(cannot)?;
    let mut prefix = std::ffi::OsString::from("--prefix=");
    prefix.push(&to);
    prefix.push("/");
    let mut command = repo.git.reading(index);
    command
        .args(["checkout-index", "-z", "--stdin"])
        .arg(prefix);
    if let Some(stage) = stage {
        command.arg(format!("--stage={stage}"));
    }
    let ran = run(command, joined(paths.iter().copied()), LIMIT, 0).await?;
    let is_there = |path: &&[u8]| fs::symlink_metadata(to.join(os(path))).is_ok();
    if !ran.is_ok() || !paths.iter().all(is_there) {
        return Err(failure(format!(
            "git cannot write the files\n{}",
            ran.words()
        )));
    }
    Ok(to)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_paths_inside() {
        for path in ["a", "a/b c", "\u{fc}/x", "...", "a\nb"] {
            assert!(is_safe(path), "{path}");
        }
        for path in [
            "",
            "/a",
            "../a",
            "a/../../b",
            ".git/hooks/x",
            "a/.GIT/config",
            ".",
        ] {
            assert!(!is_safe(path), "{path}");
        }
    }

    #[test]
    fn names_in_quotes() {
        assert_eq!(quoted("a b"), b"a b\n");
        assert_eq!(quoted("a\nb\"\\"), b"\"a\\nb\\\"\\\\\"\n");
        assert_eq!(quoted("\"a"), b"\"\\\"a\"\n");
    }
}
