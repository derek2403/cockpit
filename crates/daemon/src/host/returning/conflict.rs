//! Publish a second checkout by exclusive rename. Until publication the
//! journal and the copy history are the only places that refer to it.
use super::*;
use crate::{
    changes::git::{self, Git},
    safe_fs,
    standby::compare::Manifest,
};
use install::{Exchange, Snapshot, clone_to, excluded, inode, is_env};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    os::unix::fs::symlink,
    sync::Arc,
};

type Tips = BTreeMap<String, String>;

fn changed_env(home: &Path, path: &Path, server: &Manifest) -> io::Result<bool> {
    let file = home.join(path);
    let Some(entry) = server.files.get(path) else {
        return Ok(true);
    };
    let meta = match file.symlink_metadata() {
        Ok(meta) => meta,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(true);
        }
        Err(e) => return Err(e),
    };
    if meta.is_symlink() && entry.0 == 'l' {
        return Ok(fs::read_link(file)? != Path::new(&entry.4));
    }
    if !meta.is_file() || entry.0 != 'f' || meta.len() != entry.3 {
        return Ok(true);
    }
    let mut hash = Sha256::new();
    io::copy(&mut safe_fs::open(&file)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()) != entry.4)
}

pub(super) fn env_notes(
    home: &Path,
    mut paths: BTreeSet<PathBuf>,
    server: &Manifest,
) -> io::Result<Vec<String>> {
    paths.extend(server.files.keys().filter(|p| is_env(p)).cloned());
    let mut notes = vec![];
    for path in paths {
        if changed_env(home, &path, server)? {
            notes.push(format!(
                "{} differs. No existing .env was replaced.",
                path.display()
            ));
        }
    }
    Ok(notes)
}

fn invalid() -> io::Error {
    io::Error::other("Cannot safely relocate the copied Git metadata.")
}

fn write(path: &Path, text: &str) -> io::Result<()> {
    let mut file = safe_fs::create_new(path, 0o600)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

fn rewrite(path: &Path, prefix: &str, to: &Path) -> io::Result<()> {
    // Only pointer files in our unpublished clone, never the original.
    let value = to
        .to_str()
        .filter(|s| !s.contains(['\n', '\r']))
        .ok_or_else(invalid)?;
    if !path.symlink_metadata()?.is_file() {
        return Err(invalid());
    }
    safe_fs::remove_file(path)?;
    write(path, &format!("{prefix}{value}\n"))
}

fn destination(home: &Path, root: &Path, id: &str) -> io::Result<PathBuf> {
    let date = id
        .get(..8)
        .filter(|d| d.bytes().all(|c| c.is_ascii_digit()))
        .ok_or_else(invalid)?;
    let name = root
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(invalid)?;
    let dated = format!("{name} {}-{}-{}", &date[..4], &date[4..6], &date[6..]);
    for n in 1..=10000 {
        let name = if n == 1 {
            dated.clone()
        } else {
            format!("{dated} ({n})")
        };
        let rel = Path::new("Cockpit Returned").join(name);
        if inode(&home.join(&rel))?.is_none() {
            return Ok(rel);
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

// Match against manifest entries only. Absolute paths in gitdir may refer
// to the container mount, the original Mac home or the server's real home.
fn worktree(server: &Manifest, admin: &Path, path: &Path) -> Option<PathBuf> {
    let mut resolved = if path.is_absolute() {
        PathBuf::new()
    } else {
        admin.to_owned()
    };
    for c in path.components() {
        use std::path::Component::*;
        match c {
            ParentDir => {
                resolved.pop();
            }
            Normal(n) => resolved.push(n),
            _ => {}
        }
    }
    let mut suffix = resolved.components();
    while !suffix.as_path().as_os_str().is_empty() {
        let tree = suffix.as_path();
        if server
            .files
            .get(&tree.join(".git"))
            .is_some_and(|e| e.0 == 'f')
        {
            return Some(tree.to_owned());
        }
        suffix.next();
    }
    None
}

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

struct Link {
    admin: PathBuf,
    tree: PathBuf,
}
pub(super) struct Plan {
    links: BTreeMap<PathBuf, Vec<Link>>,
    pub skipped: BTreeSet<PathBuf>,
    pub blocked: BTreeSet<PathBuf>,
}
impl Plan {
    /// A linked checkout can be a separate top-level copy part. Keep it
    /// with its owner when either of them needs a conflict copy.
    pub fn new(server: &Manifest, sides: &mut BTreeMap<Part, Sides>) -> Self {
        let mut plan = Self {
            links: BTreeMap::new(),
            skipped: BTreeSet::new(),
            blocked: server.case_conflicts.clone(),
        };
        for (root, repos) in &server.projects {
            for (dir, repo) in repos {
                for (name, path) in repo.links() {
                    let admin = dir.join("worktrees").join(name);
                    if let Some(tree) = worktree(server, &root.join(&admin), path) {
                        let wt: PathBuf = tree.iter().take(2).collect();
                        let owner = Part::Project(root.clone());
                        let linked = Part::Project(wt.clone());
                        let a = sides.get(&owner).copied().unwrap_or(Sides::Neither);
                        let b = sides.get(&linked).copied().unwrap_or(Sides::Neither);
                        if plan.blocked.contains(&wt) || plan.blocked.contains(root) {
                            plan.blocked.insert(root.clone());
                            plan.blocked.insert(wt.clone());
                        }
                        if a == Sides::Both
                            || b == Sides::Both
                            || matches!(
                                (a, b),
                                (Sides::Mac, Sides::Server) | (Sides::Server, Sides::Mac)
                            )
                        {
                            sides.insert(owner, Sides::Both);
                        }
                        plan.links
                            .entry(root.clone())
                            .or_default()
                            .push(Link { admin, tree });
                    }
                }
            }
        }
        for (root, links) in &plan.links {
            if sides.get(&Part::Project(root.clone())) == Some(&Sides::Both) {
                for link in links {
                    if !link.tree.starts_with(root) && link.tree.components().count() == 2 {
                        plan.skipped.insert(link.tree.clone());
                    }
                }
            }
        }
        plan
    }

    pub async fn prepare(
        &mut self,
        state: &Web,
        home: &Path,
        source: &Path,
        root: &Path,
        snapshot: &Arc<Snapshot>,
    ) -> Result<(Exchange, String), ApiFailure> {
        let links = self.links.remove(root).unwrap_or_default();
        let (folder, source, project, copy) = (
            home.to_owned(),
            source.to_owned(),
            root.to_owned(),
            snapshot.clone(),
        );
        let (exchange, imports, note) =
            blocking(move || stage(&folder, &source, &project, &copy.server, links))
                .await?
                .map_err(failed)?;
        for import in imports {
            import.fetch(state, home, &snapshot.id).await?;
        }
        Ok((exchange, note))
    }
}

fn stage(
    home: &Path,
    source: &Path,
    root: &Path,
    server: &Manifest,
    links: Vec<Link>,
) -> io::Result<(Exchange, Vec<Import>, String)> {
    let rel = destination(home, root, &server.id)?;
    let dest = home.join(&rel);
    let scratch = source.parent().ok_or_else(invalid)?;
    let stage = scratch.join(Uuid::new_v4().to_string());
    clone_to(&source.join(root), &stage)?;
    let mut handled = BTreeSet::new();
    let mut extra = None;
    for link in links {
        if !relative(&link.admin) || !relative(&link.tree) {
            return Err(invalid());
        }
        let tree = if link.tree.starts_with(root) && !excluded(&link.tree) {
            link.tree.strip_prefix(root).unwrap().to_owned()
        } else {
            // A checkout in a build folder is stored separately on transfer.
            // Bring just the checkout, without recreating that build folder.
            let area = extra
                .get_or_insert_with(|| PathBuf::from(format!(".worktrees-{}", Uuid::new_v4())));
            if inode(&stage.join(&*area))?.is_none() {
                safe_fs::create_dir(&stage.join(&*area))?;
            }
            let tree = area.join(link.admin.file_name().ok_or_else(invalid)?);
            let from = if excluded(&link.tree) {
                scratch.join("linked")
            } else {
                source.to_owned()
            };
            clone_to(&from.join(&link.tree), &stage.join(&tree))?;
            tree
        };
        let pointer = tree.join(".git");
        let common = link
            .admin
            .parent()
            .and_then(Path::parent)
            .ok_or_else(invalid)?;
        rewrite(&stage.join(&pointer), "gitdir: ", &dest.join(&link.admin))?;
        rewrite(
            &stage.join(&link.admin).join("gitdir"),
            "",
            &dest.join(&pointer),
        )?;
        rewrite(
            &stage.join(&link.admin).join("commondir"),
            "",
            &dest.join(common),
        )?;
        handled.insert(link.admin);
    }
    let mut imports = vec![];
    let mut gone = vec![];
    for (dir, repo) in server.projects.get(root).into_iter().flatten() {
        if !relative(dir) || !dir.iter().any(|n| n == ".git") {
            return Err(invalid());
        }
        if excluded(dir) {
            continue;
        }
        for (name, _) in repo.links() {
            let admin = dir.join("worktrees").join(name);
            if !handled.contains(&admin) {
                // Its checkout is in no copy: deleted, or outside the copied
                // folders. The commits are imported below.
                if !relative(&admin) || !stage.join(&admin).symlink_metadata()?.is_dir() {
                    return Err(invalid());
                }
                fs::remove_dir_all(stage.join(&admin))?;
                gone.push(name.to_owned());
            }
        }
        let mac = home.join(root).join(dir);
        // A deleted or replaced checkout has no local destination. Never
        // redirect the import through a symlink in the original project.
        if !safe_fs::open(&mac).is_ok_and(|f| f.metadata().is_ok_and(|m| m.is_dir())) {
            continue;
        }
        for name in ["objects", "refs"] {
            if !safe_fs::open(&mac.join(name))?.metadata()?.is_dir() {
                return Err(invalid());
            }
        }
        let tips = repo.tips();
        if !tips.is_empty() {
            imports.push(Import::new(scratch, &stage.join(dir), mac, tips)?);
        }
    }
    let mut note = format!(
        "{} — server version saved in ~/{}",
        root.display(),
        rel.display()
    );
    if !gone.is_empty() {
        note += &format!(
            ". Without the files of these worktrees: {}",
            gone.join(", ")
        );
    }
    Ok((Exchange::publish(rel, stage)?, imports, note))
}

// A private bare view exposes exactly the manifest tips. Upload-pack never
// reads the copy's config, hooks, checkout pointers, or remote definitions.
struct Import {
    mac: PathBuf,
    bare: PathBuf,
    tips: Tips,
}
impl Import {
    fn new(scratch: &Path, dir: &Path, mac: PathBuf, tips: Tips) -> io::Result<Self> {
        let bare = scratch.join(Uuid::new_v4().to_string());
        safe_fs::create_dir(&bare)?;
        safe_fs::create_dir(&bare.join("refs"))?;
        write(&bare.join("HEAD"), "ref: refs/tip-0\n")?;
        if tips.values().next().is_some_and(|oid| oid.len() == 64) {
            write(
                &bare.join("config"),
                "[core]\nrepositoryformatversion=1\n[extensions]\nobjectFormat=sha256\n",
            )?;
        }
        for (idx, (name, oid)) in tips.iter().enumerate() {
            if !matches!(oid.len(), 40 | 64)
                || !oid.bytes().all(|b| b.is_ascii_hexdigit())
                || name.contains([':', '*', '\\'])
                || name.bytes().any(|b| b.is_ascii_control() || b == b' ')
            {
                return Err(invalid());
            }
            write(&bare.join(format!("refs/tip-{idx}")), &format!("{oid}\n"))?;
        }
        let objects = dir.join("objects");
        if !objects.symlink_metadata()?.is_dir() {
            return Err(invalid());
        }
        symlink(objects, bare.join("objects"))?;
        Ok(Self { mac, bare, tips })
    }

    async fn fetch(self, state: &Web, home: &Path, id: &str) -> Result<(), ApiFailure> {
        if !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        {
            return Err(failed(invalid()));
        }
        // Locks of an import that was cut off. Only this import writes here.
        let refs = self.mac.join("refs/cockpit/server").join(id);
        blocking(move || unlock(&refs)).await?.map_err(failed)?;
        let mut cmd = Git::for_web(state, home)?.reading(None);
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "file")
            .arg("--git-dir")
            .arg(&self.mac)
            .args([
                "fetch",
                "--atomic",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-auto-maintenance",
                "--no-recurse-submodules",
                "--no-write-commit-graph",
                "--stdin",
            ])
            .arg(&self.bare);
        let input: String = self
            .tips
            .keys()
            .enumerate()
            .map(|(i, name)| format!("refs/tip-{i}:refs/cockpit/server/{id}/{name}\n"))
            .collect();
        let result = git::run(cmd, input.into_bytes(), Duration::from_secs(300), 1 << 20).await?;
        if !result.is_ok() || result.timed_out {
            return Err(refuse(format!(
                "Cannot import server history. {}",
                result.words()
            )));
        }
        Ok(())
    }
}

fn unlock(dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            unlock(&entry.path())?;
        } else if kind.is_file() && entry.path().extension().is_some_and(|e| e == "lock") {
            safe_fs::remove_file(&entry.path())?;
        }
    }
    Ok(())
}
