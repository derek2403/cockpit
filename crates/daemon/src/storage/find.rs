//! Which folders can be cleared, and what of each goes. Only what is recognised here can
//! ever be deleted, and it is recognised anew right before that.

use std::{
    collections::HashSet,
    ffi::{CStr, CString, OsStr},
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
};

use protocol::StorageKind;

use super::dir::{Budget, CARGO_LOCKS, Dir, Sort, Stopped};

/// How far below an open folder, or `WATCH_ROOT`, build folders are looked for.
pub(super) const MAX_DEPTH: usize = 8;
/// How many folders are looked into for them at most.
const MAX_FOLDERS: usize = 200_000;
/// More than this are not listed.
pub(super) const MAX_ITEMS: usize = 500;
/// In a target folder, what cargo built is at most this far down: below a folder of its
/// own (`target/ui`), then one for the platform, then `debug` or `release`.
const CARGO_DEPTH: usize = 3;
/// How cargo begins the tag of its target folders.
const CARGO_TAG: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
/// What Next.js has in `.next`, in one way of working or another.
const NEXT_SIGNS: [&CStr; 5] = [
    c"BUILD_ID",
    c"build-manifest.json",
    c"cache",
    c"server",
    c"trace",
];
/// What Turborepo can make again. Its settings in the same folder stay.
const TURBO_PARTS: [&[u8]; 4] = [b"cache", b"cookies", b"daemon", b"runs"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Found {
    pub kind: StorageKind,
    pub path: PathBuf,
}

fn contains(text: &[u8], part: &[u8]) -> bool {
    text.windows(part.len()).any(|window| window == part)
}

/// The tag is one that other tools write as well, so it has to name cargo.
fn is_cargo_target(dir: &Dir) -> bool {
    // Looked for first, as most folders have neither and opening costs more.
    let start = |name: &CStr, most| {
        let is_there = dir.has_file(name);
        is_there.then(|| dir.start_of(name, most)).flatten()
    };
    let tag = start(c"CACHEDIR.TAG", 512);
    let info = || start(c".rustc_info.json", 256);
    tag.is_some_and(|tag| tag.starts_with(CARGO_TAG) && contains(&tag, b"cargo"))
        || info().is_some_and(|info| contains(&info, b"\"rustc_fingerprint\""))
}

/// What kind of build folder `dir` is, which is `name` in `parent`.
pub(super) fn build_kind(parent: &Dir, name: &CStr, dir: &Dir) -> Option<StorageKind> {
    if is_cargo_target(dir) {
        return Some(StorageKind::Rust);
    }
    let in_project = |file: &CStr| parent.has_file(file);
    match name.to_bytes() {
        b".next" if in_project(c"package.json") && NEXT_SIGNS.iter().any(|sign| dir.has(sign)) => {
            Some(StorageKind::Next)
        }
        b".turbo" if in_project(c"package.json") || in_project(c"turbo.json") => {
            Some(StorageKind::Turbo)
        }
        _ => None,
    }
}

/// Where the tools keep what they have downloaded, if nobody has told them otherwise.
pub(super) fn caches(home: &Path) -> Vec<Found> {
    use StorageKind::{Homebrew, Npm, Pip, Pnpm, Uv, Yarn};
    let mac = cfg!(target_os = "macos");
    let cache = |on_mac: &str, elsewhere: &str| match mac {
        true => home.join("Library/Caches").join(on_mac),
        false => home.join(".cache").join(elsewhere),
    };
    let pnpm = match mac {
        true => "Library/pnpm/store",
        false => ".local/share/pnpm/store",
    };
    [
        (Npm, home.join(".npm/_cacache")),
        (Yarn, cache("Yarn", "yarn")),
        (Yarn, home.join(".yarn/berry/cache")),
        (Pnpm, home.join(pnpm)),
        (Pip, cache("pip", "pip")),
        (Uv, cache("uv", "uv")),
        (Homebrew, cache("Homebrew", "Homebrew")),
    ]
    .into_iter()
    .map(|(kind, path)| Found { kind, path })
    .collect()
}

/// An item that is open, and is what it is said to be.
pub(super) struct Opened {
    pub parent: Dir,
    pub name: CString,
    pub root: Dir,
}

/// Opens an item, unless it is no longer what it was found as: a real folder at this very
/// path in the home folder, on the disk of the home folder, with the marks of its kind.
pub(super) fn open(found: &Found, home: &Path, disk: u64) -> Result<Opened, &'static str> {
    const CHANGED: &str = "It is no longer what was measured";
    let Found { kind, path } = found;
    let inside = path.strip_prefix(home).ok();
    let is_plain = |rest: &Path| {
        let mut parts = rest.components();
        parts.clone().next().is_some() && parts.all(|part| matches!(part, Component::Normal(_)))
    };
    if !inside.is_some_and(is_plain) {
        return Err("It is not in the home folder");
    }
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(CHANGED);
    };
    let meta = fs::symlink_metadata(path).map_err(|_| "It is no longer there")?;
    if meta.file_type().is_symlink() {
        return Err("It has become a link");
    }
    if !meta.is_dir() {
        return Err("It is no longer a folder");
    }
    // The system refuses a link in any part of the path, and then in the last one.
    let parent = Dir::open(folder).map_err(|_| "A link leads to it now")?;
    let name = CString::new(name.as_bytes()).map_err(|_| CHANGED)?;
    let root = parent.child(&name).map_err(|_| CHANGED)?;
    let entry = root.entry().map_err(|_| CHANGED)?;
    if entry.sort != Sort::Folder || (entry.disk, entry.inode) != (meta.dev(), meta.ino()) {
        return Err(CHANGED);
    }
    if entry.disk != disk {
        return Err("It is on another disk");
    }
    let still = match kind.is_build() {
        true => build_kind(&parent, &name, &root) == Some(*kind),
        false => caches(home).contains(found),
    };
    match still {
        true => Ok(Opened { parent, name, root }),
        false if kind.is_build() => Err("It no longer looks like a build folder"),
        false => Err("It is not a cache that cockpit knows"),
    }
}

/// Calls `each` for every entry of an item that can go, with the folder it is in. The rest
/// of the item stays.
pub(super) fn parts<E>(
    kind: StorageKind,
    root: &Dir,
    each: &mut impl FnMut(&Dir, &CStr) -> Result<(), E>,
) -> Result<(), E> {
    match kind {
        StorageKind::Rust => cargo_parts(root, 1, each),
        StorageKind::Turbo => {
            for name in root.names().unwrap_or_default() {
                let bytes = name.to_bytes();
                let is_log = || bytes.ends_with(b".log") && root.has_file(&name);
                if TURBO_PARTS.contains(&bytes) || is_log() {
                    each(root, &name)?;
                }
            }
            Ok(())
        }
        _ => {
            let mut names = root.names().unwrap_or_default();
            // What it is known by goes last, so that the rest can be cleared another time
            // if this ends early.
            names.sort_by_key(|name| NEXT_SIGNS.contains(&name.as_c_str()));
            for name in names {
                each(root, &name)?;
            }
            Ok(())
        }
    }
}

/// Whole folders with a lock of cargo in them, which it puts where it builds. Other things
/// that lie in a target folder, such as scripts of the user, are nobody's to delete.
fn cargo_parts<E>(
    dir: &Dir,
    depth: usize,
    each: &mut impl FnMut(&Dir, &CStr) -> Result<(), E>,
) -> Result<(), E> {
    for name in dir.names().unwrap_or_default() {
        if !dir.look(&name).is_ok_and(|e| e.sort == Sort::Folder) {
            continue;
        }
        let Ok(child) = dir.child(&name) else {
            continue;
        };
        if CARGO_LOCKS.iter().any(|lock| child.has_file(lock)) {
            each(dir, &name)?;
        } else if depth < CARGO_DEPTH {
            cargo_parts(&child, depth + 1, each)?;
        }
    }
    Ok(())
}

pub(super) fn has_parts(kind: StorageKind, root: &Dir) -> bool {
    parts(kind, root, &mut |_, _| Err(())).is_err()
}

/// Looks for build folders below `roots`, deepest first so that each gets its full depth.
/// The flag says whether it has looked everywhere it was meant to.
pub(super) fn build_folders(
    home: &Path,
    mut roots: Vec<PathBuf>,
    disk: u64,
    budget: &mut Budget,
) -> Result<(Vec<Found>, bool), Stopped> {
    roots.sort_by_key(|root| std::cmp::Reverse(root.components().count()));
    roots.dedup();
    let mut walk = Walk {
        home,
        disk,
        budget,
        seen: HashSet::new(),
        found: Vec::new(),
        is_whole: true,
    };
    for root in roots {
        // Clearing is for the home folder only.
        if !root.starts_with(home) {
            continue;
        }
        let Ok(dir) = Dir::open(&root) else { continue };
        let Ok(entry) = dir.entry() else { continue };
        if entry.disk != disk || !walk.seen.insert((entry.disk, entry.inode)) {
            continue;
        }
        match walk.below(&dir, &root, 1) {
            Err(Stopped::TooMuch) => walk.is_whole = false,
            other => other?,
        }
    }
    Ok((walk.found, walk.is_whole))
}

struct Walk<'a, 'b, 'c> {
    home: &'a Path,
    disk: u64,
    budget: &'b mut Budget<'c>,
    /// Folders that were looked into or found, so that none is taken twice.
    seen: HashSet<(u64, u64)>,
    found: Vec<Found>,
    is_whole: bool,
}

impl Walk<'_, '_, '_> {
    fn below(&mut self, dir: &Dir, path: &Path, depth: usize) -> Result<(), Stopped> {
        for name in dir.names().unwrap_or_default() {
            self.budget.spend()?;
            let bytes = name.to_bytes();
            // Never into what packages bring along, nor into the history of a repository.
            if bytes == b"node_modules" || bytes == b".git" {
                continue;
            }
            let Ok(entry) = dir.look(&name) else { continue };
            if entry.sort != Sort::Folder || entry.disk != self.disk {
                continue;
            }
            // Right in the home folder, these belong to apps and tools, not to projects.
            if path == self.home && (bytes.starts_with(b".") || bytes == b"Library") {
                continue;
            }
            if !self.seen.insert((entry.disk, entry.inode)) {
                continue;
            }
            let Ok(child) = dir.child(&name) else {
                continue;
            };
            let place = path.join(OsStr::from_bytes(bytes));
            if let Some(kind) = build_kind(dir, &name, &child) {
                // Never into one that was found, whatever it has.
                if has_parts(kind, &child) {
                    self.found.push(Found { kind, path: place });
                }
                if self.found.len() >= MAX_ITEMS {
                    return Err(Stopped::TooMuch);
                }
            } else if depth < MAX_DEPTH {
                if self.seen.len() > MAX_FOLDERS {
                    return Err(Stopped::TooMuch);
                }
                self.below(&child, &place, depth + 1)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::{os::unix::fs::symlink, time::Duration};
    use tokio_util::sync::CancellationToken;

    const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";

    pub fn home() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap().join("home");
        fs::create_dir_all(&home).unwrap();
        (tmp, home)
    }

    pub fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// A target folder as cargo leaves it, with a build in each of `builds`.
    pub fn target(path: &Path, builds: &[&str]) {
        write(&path.join("CACHEDIR.TAG"), TAG);
        write(
            &path.join(".rustc_info.json"),
            "{\"rustc_fingerprint\":1,\"outputs\":{}}",
        );
        for build in builds {
            write(&path.join(build).join(".cargo-lock"), "");
            write(&path.join(build).join("deps/libapp.rlib"), "built");
        }
    }

    pub fn disk(path: &Path) -> u64 {
        fs::metadata(path).unwrap().dev()
    }

    fn find(home: &Path, roots: &[&Path]) -> Vec<(StorageKind, String)> {
        let cancel = CancellationToken::new();
        let mut budget = Budget::new(&cancel, Duration::from_secs(60), 1_000_000);
        let roots = roots.iter().map(|root| root.to_path_buf()).collect();
        let (found, is_whole) = build_folders(home, roots, disk(home), &mut budget).unwrap();
        assert!(is_whole);
        let mut found: Vec<_> = found
            .into_iter()
            .map(|f| {
                let inside = f.path.strip_prefix(home).unwrap();
                (f.kind, inside.to_str().unwrap().to_owned())
            })
            .collect();
        found.sort();
        found
    }

    fn part_names(kind: StorageKind, root: &Path) -> Vec<String> {
        let mut names = Vec::new();
        let dir = Dir::open(root).unwrap();
        parts::<()>(kind, &dir, &mut |_, name| {
            names.push(name.to_str().unwrap().to_owned());
            Ok(())
        })
        .unwrap();
        names.sort();
        names
    }

    #[test]
    fn build_folders_are_known_by_what_is_in_them() {
        let (_tmp, home) = home();
        let dev = home.join("dev");
        target(&dev.join("app/target"), &["debug"]);
        // The name alone makes no target folder, and another name no other folder.
        write(&dev.join("app/docs/target/notes.md"), "mine");
        target(&dev.join("app/crates/build-here"), &["release"]);
        // Only the old file of cargo, or only the tag.
        write(
            &dev.join("old/target/.rustc_info.json"),
            "{\"rustc_fingerprint\":2}",
        );
        write(&dev.join("old/target/debug/.cargo-lock"), "");
        write(&dev.join("tagged/out/CACHEDIR.TAG"), TAG);
        write(&dev.join("tagged/out/release/.cargo-lock"), "");
        // The tag of another tool.
        let other = "Signature: 8a477f597d28d172789f06886806bc55\n# created by another tool\n";
        write(&dev.join("venv/.venv/CACHEDIR.TAG"), other);
        write(&dev.join("venv/.venv/debug/.cargo-lock"), "");

        write(&dev.join("site/package.json"), "{}");
        write(&dev.join("site/.next/BUILD_ID"), "1");
        write(&dev.join("site/.turbo/cache/a"), "x");
        // Without the project beside it, or empty.
        write(&dev.join("stray/.next/BUILD_ID"), "1");
        write(&dev.join("stray/.turbo/cache/a"), "x");
        write(&dev.join("fresh/package.json"), "{}");
        fs::create_dir_all(dev.join("fresh/.next")).unwrap();
        write(&dev.join("mono/turbo.json"), "{}");
        write(&dev.join("mono/.turbo/turbo-build.log"), "log");

        assert_eq!(
            find(&home, &[&dev]),
            [
                (StorageKind::Rust, "dev/app/crates/build-here".to_owned()),
                (StorageKind::Rust, "dev/app/target".to_owned()),
                (StorageKind::Rust, "dev/old/target".to_owned()),
                (StorageKind::Rust, "dev/tagged/out".to_owned()),
                (StorageKind::Next, "dev/site/.next".to_owned()),
                (StorageKind::Turbo, "dev/mono/.turbo".to_owned()),
                (StorageKind::Turbo, "dev/site/.turbo".to_owned()),
            ]
        );
    }

    #[test]
    fn the_search_has_its_limits() {
        let (tmp, home) = home();
        let dev = home.join("dev");
        target(&dev.join("app/target"), &["debug"]);
        // Inside an item, in packages and in the history of a repository.
        target(&dev.join("app/target/ui"), &["release"]);
        target(&dev.join("app/node_modules/pkg/target"), &["debug"]);
        target(&dev.join("app/.git/modules/target"), &["debug"]);
        // Hidden folders of a project are looked into.
        target(&dev.join("app/.worktrees/one/target"), &["debug"]);
        // Through a link, and outside the home folder.
        target(&home.join("elsewhere/target"), &["debug"]);
        symlink(home.join("elsewhere"), dev.join("linked")).unwrap();
        let outside = tmp.path().canonicalize().unwrap().join("outside");
        target(&outside.join("target"), &["debug"]);
        // Too deep below the root, but not below an open folder further down.
        let deep = dev.join("1/2/3/4/5/6/7/8");
        target(&deep.join("target"), &["debug"]);
        // Apps and tools keep their own in the home folder.
        target(&home.join("Library/x/target"), &["debug"]);
        target(&home.join(".cargo/x/target"), &["debug"]);

        let rust = |paths: &[&str]| -> Vec<_> {
            let found = paths
                .iter()
                .map(|path| (StorageKind::Rust, path.to_string()));
            found.collect()
        };
        assert_eq!(
            find(&home, &[&dev, &outside]),
            rust(&["dev/app/.worktrees/one/target", "dev/app/target"])
        );
        // Each root has its own depth, and nothing is found twice.
        assert_eq!(
            find(&home, &[&dev, &dev.join("1/2/3"), &dev.join("app"), &dev]),
            rust(&[
                "dev/1/2/3/4/5/6/7/8/target",
                "dev/app/.worktrees/one/target",
                "dev/app/target"
            ])
        );
        assert_eq!(
            find(&home, &[&home]),
            rust(&[
                "dev/app/.worktrees/one/target",
                "dev/app/target",
                "elsewhere/target"
            ])
        );

        // Given up, and said so.
        let cancel = CancellationToken::new();
        let mut short = Budget::new(&cancel, Duration::from_secs(60), 3);
        let (_, is_whole) =
            build_folders(&home, vec![dev.clone()], disk(&home), &mut short).unwrap();
        assert!(!is_whole);
        cancel.cancel();
        let mut budget = Budget::new(&cancel, Duration::from_secs(60), 1_000);
        let stopped = build_folders(&home, vec![dev], disk(&home), &mut budget);
        assert_eq!(stopped.unwrap_err(), Stopped::Cancelled);
    }

    #[test]
    fn only_what_was_built_is_a_part() {
        let (_tmp, home) = home();
        let target_dir = home.join("app/target");
        target(
            &target_dir,
            &[
                "debug",
                "release",
                "wasm32-unknown-unknown/debug",
                "ui/wasm32-unknown-unknown/wasm-release",
                "a/b/c/too-deep",
            ],
        );
        target(&target_dir.join("ui"), &[]);
        // With a build folder of its own (`build.build-dir`), cargo has only this one there.
        write(&target_dir.join("split/.cargo-build-lock"), "");
        write(&target_dir.join("browser/check.mjs"), "mine");
        write(&target_dir.join("notes.md"), "mine");
        write(&target_dir.join("doc/index.html"), "docs");
        symlink(target_dir.join("debug"), target_dir.join("latest")).unwrap();
        assert_eq!(
            part_names(StorageKind::Rust, &target_dir),
            ["debug", "debug", "release", "split", "wasm-release"]
        );
        assert!(has_parts(
            StorageKind::Rust,
            &Dir::open(&target_dir).unwrap()
        ));
        let empty = home.join("empty/target");
        target(&empty, &[]);
        write(&empty.join("tool.sh"), "mine");
        assert!(!has_parts(StorageKind::Rust, &Dir::open(&empty).unwrap()));

        let turbo = home.join("site/.turbo");
        for file in ["cache/a", "cookies/b", "daemon/c", "runs/d", "config.json"] {
            write(&turbo.join(file), "x");
        }
        write(&turbo.join("turbo-build.log"), "log");
        fs::create_dir(turbo.join("kept.log")).unwrap();
        assert_eq!(
            part_names(StorageKind::Turbo, &turbo),
            ["cache", "cookies", "daemon", "runs", "turbo-build.log"]
        );
        let next = home.join("site/.next");
        write(&next.join("BUILD_ID"), "1");
        write(&next.join("cache/x"), "x");
        assert_eq!(part_names(StorageKind::Next, &next), ["BUILD_ID", "cache"]);
    }

    #[test]
    fn caches_are_fixed_places_in_the_home_folder() {
        let home = Path::new("/home/me");
        let caches = caches(home);
        assert!(caches.iter().all(|found| !found.kind.is_build()));
        assert!(caches.iter().all(|found| found.path.starts_with(home)));
        let npm = Found {
            kind: StorageKind::Npm,
            path: home.join(".npm/_cacache"),
        };
        assert!(caches.contains(&npm));
        let kinds: HashSet<_> = caches.iter().map(|found| found.kind).collect();
        assert_eq!(kinds.len(), 6);
    }

    #[test]
    fn an_item_opens_only_as_what_it_was_found_as() {
        let (tmp, home) = home();
        let disk = disk(&home);
        let rust = |path: &Path| Found {
            kind: StorageKind::Rust,
            path: path.to_path_buf(),
        };
        let refusal = |found: &Found| open(found, &home, disk).err();
        let app = home.join("dev/app");
        target(&app.join("target"), &["debug"]);
        assert_eq!(refusal(&rust(&app.join("target"))), None);

        // Not the home folder, nothing outside of it, and no way around.
        let outside = tmp.path().canonicalize().unwrap().join("outside");
        target(&outside.join("target"), &["debug"]);
        for path in [
            home.clone(),
            outside.join("target"),
            home.join("../outside/target"),
            home.join("dev/app/../app/target"),
            PathBuf::from("dev/app/target"),
            PathBuf::from("/"),
        ] {
            assert_eq!(
                refusal(&rust(&path)),
                Some("It is not in the home folder"),
                "{path:?}"
            );
        }
        assert_eq!(
            open(&rust(&app.join("target")), &home, disk + 1).err(),
            Some("It is on another disk")
        );
        assert_eq!(
            refusal(&rust(&home.join("dev/gone/target"))),
            Some("It is no longer there")
        );

        // It, or a folder above it, has become a link to a real target folder.
        target(&home.join("real/target"), &["debug"]);
        symlink(home.join("real"), home.join("dev/alias")).unwrap();
        assert_eq!(
            refusal(&rust(&home.join("dev/alias/target"))),
            Some("A link leads to it now")
        );
        symlink(home.join("real/target"), home.join("dev/link")).unwrap();
        assert_eq!(
            refusal(&rust(&home.join("dev/link"))),
            Some("It has become a link")
        );
        write(&home.join("dev/file"), "x");
        assert_eq!(
            refusal(&rust(&home.join("dev/file"))),
            Some("It is no longer a folder")
        );

        // The marks are gone, or those of another kind.
        write(&home.join("dev/plain/target/debug/.cargo-lock"), "");
        assert_eq!(
            refusal(&rust(&home.join("dev/plain/target"))),
            Some("It no longer looks like a build folder")
        );
        let as_next = Found {
            kind: StorageKind::Next,
            path: app.join("target"),
        };
        assert_eq!(
            refusal(&as_next),
            Some("It no longer looks like a build folder")
        );
        write(&home.join("site/.next/BUILD_ID"), "1");
        let next = Found {
            kind: StorageKind::Next,
            path: home.join("site/.next"),
        };
        assert_eq!(
            refusal(&next),
            Some("It no longer looks like a build folder")
        );
        write(&home.join("site/package.json"), "{}");
        assert_eq!(refusal(&next), None);

        // A cache is one of the known places, and nothing else of that name.
        let npm = |path: PathBuf| Found {
            kind: StorageKind::Npm,
            path,
        };
        write(&home.join(".npm/_cacache/index/a"), "x");
        write(&home.join("dev/.npm/_cacache/index/a"), "x");
        assert_eq!(refusal(&npm(home.join(".npm/_cacache"))), None);
        for path in [
            home.join("dev/.npm/_cacache"),
            home.join(".npm"),
            home.join("dev"),
        ] {
            assert_eq!(
                refusal(&npm(path)),
                Some("It is not a cache that cockpit knows")
            );
        }
        let as_pip = Found {
            kind: StorageKind::Pip,
            path: home.join(".npm/_cacache"),
        };
        assert_eq!(
            refusal(&as_pip),
            Some("It is not a cache that cockpit knows")
        );
    }
}
