//! Who uses a folder right now: cockpit's own work, and the processes of this user. Names
//! come from the kernel and never from arguments, which may hold secrets.

use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
};

use protocol::StorageKind;

use crate::{config::host_text, state::AppState};

/// A shell that has started nothing only waits at its prompt.
const SHELLS: [&str; 10] = [
    "sh", "bash", "zsh", "fish", "dash", "ksh", "tcsh", "csh", "nu", "login",
];

/// A folder that may be cleared.
#[derive(Debug, Clone, Copy)]
pub(super) struct Wanted<'a> {
    pub kind: StorageKind,
    pub root: &'a Path,
}

impl Wanted<'_> {
    /// The project that a build folder belongs to. A cache belongs to none.
    fn project(&self) -> Option<&Path> {
        self.root.parent().filter(|_| self.kind.is_build())
    }

    /// The programs that fill a cache, as the kernel calls them. Those that `node` or
    /// `python` runs go by that name, and are only noticed while they have a file open.
    /// `brew` is a script that goes on in a Ruby of its own, see `is_brew`.
    fn tools(&self) -> &'static [&'static str] {
        match self.kind {
            StorageKind::Npm => &["npm", "npx"],
            StorageKind::Yarn => &["yarn"],
            StorageKind::Pnpm => &["pnpm"],
            StorageKind::Pip => &["pip", "pip3"],
            StorageKind::Uv => &["uv", "uvx"],
            StorageKind::Homebrew => &["brew"],
            StorageKind::Rust | StorageKind::Next | StorageKind::Turbo => &[],
        }
    }
}

/// Homebrew brings its own Ruby along, which runs nothing else.
fn is_brew(process: &Process) -> bool {
    let program = process.program.as_deref();
    program.is_some_and(|path| path.components().any(|c| c.as_os_str() == "portable-ruby"))
}

/// One process of this user.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Process {
    pid: i32,
    name: String,
    folder: Option<PathBuf>,
    program: Option<PathBuf>,
    /// The folders, by their place in the list, in which it has a file open.
    open_in: Vec<usize>,
}

/// The processes of this user, and every process that has started another.
#[derive(Debug, Default)]
struct Table {
    own: Vec<Process>,
    parents: HashSet<i32>,
}

/// Remembers the folders of the list that a path is in. One can lie in another.
fn note(roots: &[&Path], path: &Path, open_in: &mut Vec<usize>) {
    for (at, root) in roots.iter().enumerate() {
        if path.starts_with(root) && !open_in.contains(&at) {
            open_in.push(at);
        }
    }
}

fn user() -> u32 {
    // SAFETY: getuid has no memory effects and cannot fail.
    unsafe { libc::getuid() }
}

#[cfg(target_os = "macos")]
fn table(roots: &[&Path]) -> io::Result<Table> {
    mac::table(roots, user())
}

#[cfg(target_os = "linux")]
fn table(roots: &[&Path]) -> io::Result<Table> {
    procfs::table(Path::new("/proc"), roots, user())
}

/// Why each folder is in use by a process, if it is.
fn by_processes(table: &Table, wanted: &[Wanted]) -> Vec<Option<String>> {
    let is_idle_shell = |process: &Process| {
        let name = process.name.trim_start_matches('-');
        SHELLS.contains(&name) && !table.parents.contains(&process.pid)
    };
    let reason = |at: usize, wanted: &Wanted| {
        let within = |path: &Option<PathBuf>, folder: &Path| {
            path.as_deref().is_some_and(|path| path.starts_with(folder))
        };
        let all = || table.own.iter();
        let named = |process: &Process, what: &str| format!("{} {what}", process.name);
        // cockpit itself only reads there, to measure and to show files.
        let me = std::process::id() as i32;
        if let Some(found) = all().find(|process| within(&process.program, wanted.root)) {
            return Some(named(found, "was started from it and is running"));
        }
        if let Some(found) = all().find(|p| p.pid != me && p.open_in.contains(&at)) {
            return Some(named(found, "has files open in it"));
        }
        let works = |process: &&Process| {
            let project = wanted.project();
            project.is_some_and(|project| within(&process.folder, project))
                && !is_idle_shell(process)
        };
        if let Some(found) = all().find(works) {
            return Some(named(found, "is running in this project"));
        }
        if wanted.kind == StorageKind::Homebrew && all().any(is_brew) {
            return Some("brew is running".to_owned());
        }
        let fills = |process: &&Process| wanted.tools().contains(&process.name.as_str());
        all().find(fills).map(|found| named(found, "is running"))
    };
    let each = wanted.iter().enumerate();
    each.map(|(at, wanted)| reason(at, wanted)).collect()
}

/// What cockpit itself has going on, by the folder it is in.
#[derive(Debug, Default)]
struct Own {
    busy: Vec<(PathBuf, String)>,
    /// Something is at work, and it cannot be told where.
    somewhere: Option<String>,
    /// The checkout in which an update of cockpit was built, and what is said about it.
    update: Option<(Option<PathBuf>, &'static str)>,
}

impl Own {
    fn read(state: &AppState) -> Self {
        let folders: HashMap<String, PathBuf> = state
            .opened
            .all()
            .into_iter()
            .map(|folder| (folder.name, folder.path))
            .collect();
        let mut own = Self::default();
        for (folder, _) in state.runner.at_work() {
            match folders.get(&folder) {
                Some(path) => {
                    let why = "A chat is at work in this project";
                    own.busy.push((path.clone(), why.into()));
                }
                // The folder was closed, and the run goes on.
                None => own.somewhere = Some("A chat is at work in a folder that is closed".into()),
            }
        }
        for (name, path) in &folders {
            if state.brain.checkout_in_use(name) {
                let why = "A step of Brain is at work in this project";
                own.busy.push((path.clone(), why.into()));
            }
        }
        for terminal in state.terminals.list() {
            // A shell that waits for a command builds nothing.
            let (Some(program), Some(folder)) = (terminal.program, terminal.folder) else {
                continue;
            };
            if let Some(path) = folders.get(&folder) {
                let why = format!("{program} runs in a terminal of this project");
                own.busy.push((path.clone(), why));
            }
        }
        own.update = crate::update::building(state).map(|(checkout, is_built)| {
            let why = match is_built {
                true => "An update of cockpit that was built there waits to be installed",
                false => "An update of cockpit is being built there",
            };
            // As the scan has it, whatever the installer wrote.
            (
                checkout.map(|path| path.canonicalize().unwrap_or(path)),
                why,
            )
        });
        own
    }

    fn reason(&self, wanted: &Wanted) -> Option<String> {
        let project = wanted.project()?;
        if let Some((checkout, why)) = &self.update {
            // Without knowing where it is, it could be anywhere.
            let is_there = checkout
                .as_deref()
                .is_none_or(|checkout| project.starts_with(checkout));
            if is_there && wanted.kind == StorageKind::Rust {
                return Some((*why).to_owned());
            }
        }
        // A chat in a folder works on all of it, and a build folder above it is its own too.
        let concerns = |folder: &Path| project.starts_with(folder) || folder.starts_with(project);
        let found = self.busy.iter().find(|(folder, _)| concerns(folder));
        found
            .map(|(_, why)| why.clone())
            .or_else(|| self.somewhere.clone())
    }
}

/// Why each of these folders must not be cleared now, if there is a reason. Blocking.
pub(super) fn reasons(state: &AppState, wanted: &[Wanted]) -> Vec<Option<String>> {
    let own = Own::read(state);
    let roots: Vec<&Path> = wanted.iter().map(|wanted| wanted.root).collect();
    let by_process = match table(&roots) {
        Ok(table) => by_processes(&table, wanted),
        Err(e) => {
            tracing::warn!("cannot look at the processes: {e}");
            // Whoever cannot tell must not delete.
            let why = host_text(
                state.config.host,
                "cockpit cannot tell what is running on the Mac",
            );
            vec![Some(why); wanted.len()]
        }
    };
    let both = wanted.iter().zip(by_process);
    both.map(|(wanted, by_process)| own.reason(wanted).or(by_process))
        .collect()
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    /// `struct vnode_fdinfowithpath` of `sys/proc_info.h`, which libc lacks: what is known
    /// of an open file, which is not needed here, and where it is.
    #[repr(C)]
    struct OpenFile {
        file: [u8; 24],
        vnode: libc::vnode_info_path,
    }

    /// `PROC_PIDFDVNODEPATHINFO`
    const FILE_WITH_PATH: libc::c_int = 2;
    /// More open files than this are not looked at, and a process is not likely to have them.
    const MAX_FILES: usize = 100_000;

    /// A structure of the kernel about a process. `None` if it is gone, or not to be seen.
    fn info<T>(pid: i32, flavor: libc::c_int) -> Option<T> {
        let mut info = std::mem::MaybeUninit::<T>::zeroed();
        let size = size_of::<T>() as libc::c_int;
        // SAFETY: the kernel writes at most `size` bytes into `info`, and only plain
        // structures of numbers are asked for, for which all zeros are valid.
        unsafe {
            let n = libc::proc_pidinfo(pid, flavor, 0, info.as_mut_ptr().cast(), size);
            (n == size).then(|| info.assume_init())
        }
    }

    fn path_of(text: &[[libc::c_char; 32]; 32]) -> Option<PathBuf> {
        let bytes = text.as_flattened().iter().map(|&c| c as u8);
        let bytes: Vec<u8> = bytes.take_while(|&c| c != 0).collect();
        (!bytes.is_empty()).then(|| OsString::from_vec(bytes).into())
    }

    fn pids() -> io::Result<Vec<i32>> {
        // SAFETY: without a buffer it only counts.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        let room = usize::try_from(count)
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(io::Error::last_os_error)?
            + 256;
        let mut pids = vec![0_i32; room];
        let bytes = (room * size_of::<i32>()) as libc::c_int;
        // SAFETY: the kernel writes at most `bytes` bytes into `pids`.
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        pids.truncate(usize::try_from(count).map_err(|_| io::Error::last_os_error())?);
        Ok(pids)
    }

    fn program(pid: i32) -> Option<PathBuf> {
        let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: the pointer and the size describe `buffer`, which outlives the call.
        let length = unsafe {
            let size = buffer.len() as u32;
            libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), size)
        };
        buffer.truncate(usize::try_from(length).ok().filter(|&n| n > 0)?);
        Some(OsString::from_vec(buffer).into())
    }

    /// The folders of the list in which the process has a file open.
    fn open_in(pid: i32, roots: &[&Path]) -> Vec<usize> {
        let one = size_of::<libc::proc_fdinfo>();
        // SAFETY: without a buffer it only says how much room the list takes.
        let needed =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        let room = usize::try_from(needed).unwrap_or(0) / one + 32;
        let room = room.min(MAX_FILES);
        let mut files = vec![
            libc::proc_fdinfo {
                proc_fd: 0,
                proc_fdtype: 0
            };
            room
        ];
        let bytes = (room * one) as libc::c_int;
        // SAFETY: the kernel writes at most `bytes` bytes into `files`.
        let filled = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                files.as_mut_ptr().cast(),
                bytes,
            )
        };
        files.truncate(usize::try_from(filled).unwrap_or(0) / one);
        let mut found = Vec::new();
        for file in files {
            if file.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                continue;
            }
            let mut open = std::mem::MaybeUninit::<OpenFile>::zeroed();
            let size = size_of::<OpenFile>() as libc::c_int;
            // SAFETY: the kernel writes at most `size` bytes into `open`, for which all zeros
            // are valid.
            let open = unsafe {
                let n = libc::proc_pidfdinfo(
                    pid,
                    file.proc_fd,
                    FILE_WITH_PATH,
                    open.as_mut_ptr().cast(),
                    size,
                );
                if n != size {
                    continue;
                }
                open.assume_init()
            };
            if let Some(path) = path_of(&open.vnode.vip_path) {
                note(roots, &path, &mut found);
            }
        }
        found
    }

    pub fn table(roots: &[&Path], user: u32) -> io::Result<Table> {
        let mut table = Table::default();
        for pid in pids()? {
            // This much is told of every process, whoever it belongs to.
            let Some(short) = info::<libc::proc_bsdshortinfo>(pid, libc::PROC_PIDT_SHORTBSDINFO)
            else {
                continue;
            };
            table.parents.insert(short.pbsi_ppid as i32);
            if short.pbsi_uid != user || pid <= 0 {
                continue;
            }
            let Some(name) = crate::process::name(pid) else {
                continue;
            };
            let folder = info::<libc::proc_vnodepathinfo>(pid, libc::PROC_PIDVNODEPATHINFO);
            table.own.push(Process {
                pid,
                name,
                folder: folder.and_then(|folder| path_of(&folder.pvi_cdir.vip_path)),
                program: program(pid),
                open_in: open_in(pid, roots),
            });
        }
        Ok(table)
    }
}

/// Linux tells all of it in files.
#[cfg(any(target_os = "linux", test))]
mod procfs {
    use super::*;
    use std::{fs, os::unix::fs::MetadataExt};

    /// The parent, from `stat`: the fields after the name, which can have anything in it.
    fn parent(stat: &str) -> Option<i32> {
        let after = stat.rsplit_once(')')?.1;
        after.split_ascii_whitespace().nth(1)?.parse().ok()
    }

    pub fn table(proc_dir: &Path, roots: &[&Path], user: u32) -> io::Result<Table> {
        let mut table = Table::default();
        for entry in fs::read_dir(proc_dir)? {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|name| name.parse::<i32>().ok()) else {
                continue;
            };
            let dir = entry.path();
            let read = |file: &str| fs::read_to_string(dir.join(file)).ok();
            if let Some(parent) = read("stat").as_deref().and_then(parent) {
                table.parents.insert(parent);
            }
            // The folder of a process belongs to whoever runs it.
            if !fs::metadata(&dir).is_ok_and(|meta| meta.uid() == user) {
                continue;
            }
            // It has ended meanwhile.
            let Some(name) = read("comm") else { continue };
            let mut open_in = Vec::new();
            let files = fs::read_dir(dir.join("fd")).into_iter().flatten().flatten();
            for file in files {
                if let Ok(path) = fs::read_link(file.path()) {
                    note(roots, &path, &mut open_in);
                }
            }
            table.own.push(Process {
                pid,
                name: name.trim_end().to_owned(),
                folder: fs::read_link(dir.join("cwd")).ok(),
                program: fs::read_link(dir.join("exe")).ok(),
                open_in,
            });
        }
        Ok(table)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::symlink;

        #[test]
        fn reads_what_linux_tells_of_processes() {
            let tmp = tempfile::tempdir().unwrap();
            let proc_dir = tmp.path();
            let process = |pid: u32, stat: &str, comm: &str, cwd: &str, files: &[&str]| {
                let dir = proc_dir.join(pid.to_string());
                fs::create_dir_all(dir.join("fd")).unwrap();
                fs::write(dir.join("stat"), stat).unwrap();
                fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
                symlink(cwd, dir.join("cwd")).unwrap();
                symlink(format!("/usr/bin/{comm}"), dir.join("exe")).unwrap();
                for (n, file) in files.iter().enumerate() {
                    symlink(file, dir.join("fd").join(n.to_string())).unwrap();
                }
            };
            process(
                70,
                "70 (zsh) S 1 70 70 0",
                "zsh",
                "/home/me/app",
                &["/dev/pts/0"],
            );
            let open = [
                "/home/me/app/target/debug/a",
                "/home/me/other/target/b",
                "/home/me/app/target/c",
            ];
            process(
                71,
                "71 (my) prog) R 70 71 70 0",
                "my) prog",
                "/home/me",
                &open,
            );
            // What is not a process, and one that ended while it was read.
            fs::create_dir(proc_dir.join("sys")).unwrap();
            fs::write(proc_dir.join("uptime"), "1").unwrap();
            fs::create_dir(proc_dir.join("72")).unwrap();

            let roots = [
                Path::new("/home/me/app/target"),
                Path::new("/home/me/other/target"),
            ];
            let mut table = table(proc_dir, &roots, user()).unwrap();
            table.own.sort_by_key(|process| process.pid);
            for process in &mut table.own {
                process.open_in.sort_unstable();
            }
            let shell = Process {
                pid: 70,
                name: "zsh".into(),
                folder: Some("/home/me/app".into()),
                program: Some("/usr/bin/zsh".into()),
                open_in: vec![],
            };
            let child = Process {
                pid: 71,
                name: "my) prog".into(),
                folder: Some("/home/me".into()),
                program: Some("/usr/bin/my) prog".into()),
                open_in: vec![0, 1],
            };
            assert_eq!(table.own, [shell, child]);
            assert_eq!(table.parents, HashSet::from([1, 70]));
            // Those of somebody else are left out, but still count as started.
            let others = super::table(proc_dir, &roots, user() + 1).unwrap();
            assert!(others.own.is_empty() && others.parents.len() == 2);
            assert!(super::table(&proc_dir.join("missing"), &roots, user()).is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::{BufRead, BufReader},
        process::{Command, Stdio},
    };

    fn process(pid: i32, name: &str, folder: &str) -> Process {
        Process {
            pid,
            name: name.into(),
            folder: Some(folder.into()),
            ..Process::default()
        }
    }

    fn wanted(kind: StorageKind, root: &str) -> Wanted<'_> {
        Wanted {
            kind,
            root: Path::new(root),
        }
    }

    #[test]
    fn processes_use_a_folder_in_four_ways() {
        let target = wanted(StorageKind::Rust, "/home/me/app/target");
        let other = wanted(StorageKind::Rust, "/home/me/other/target");
        let uv = wanted(StorageKind::Uv, "/home/me/.cache/uv");
        let all = [target, other, uv];
        let why = |own: Vec<Process>, parents: &[i32]| {
            let table = Table {
                own,
                parents: parents.iter().copied().collect(),
            };
            by_processes(&table, &all)
        };
        let none = || vec![None, None, None];
        assert_eq!(why(vec![], &[]), none());

        // In the project, or anywhere below it, but not beside or above it.
        let editor = why(
            vec![process(7, "rust-analyzer", "/home/me/app/crates/ui")],
            &[],
        );
        assert_eq!(
            editor[0].as_deref(),
            Some("rust-analyzer is running in this project")
        );
        assert_eq!(editor[1..], [None, None]);
        for elsewhere in ["/home/me", "/home/me/app2", "/home/me/ap", "/"] {
            assert_eq!(
                why(vec![process(7, "node", elsewhere)], &[]),
                none(),
                "{elsewhere}"
            );
        }
        // A cache is no project.
        assert_eq!(
            why(vec![process(7, "node", "/home/me/.cache/uv/x")], &[]),
            none()
        );

        // A shell at its prompt does not count, one that has started something does.
        for shell in ["zsh", "-zsh", "bash", "sh", "fish"] {
            assert_eq!(
                why(vec![process(7, shell, "/home/me/app")], &[1, 8]),
                none(),
                "{shell}"
            );
            let busy = why(vec![process(7, shell, "/home/me/app")], &[1, 7]);
            assert!(
                busy[0]
                    .as_deref()
                    .is_some_and(|why| why.ends_with("is running in this project"))
            );
        }
        assert!(why(vec![process(7, "zshx", "/home/me/app")], &[])[0].is_some());

        // A file open in it, wherever the process runs.
        let mut reader = process(7, "node", "/");
        reader.open_in = vec![1];
        assert_eq!(
            why(vec![reader], &[]),
            [None, Some("node has files open in it".to_owned()), None]
        );
        // Started from it.
        let mut built = process(7, "app", "/");
        built.program = Some("/home/me/app/target/debug/app".into());
        assert_eq!(
            why(vec![built], &[])[0].as_deref(),
            Some("app was started from it and is running")
        );
        // The tool that fills a cache, wherever it runs.
        assert_eq!(
            why(vec![process(7, "uv", "/tmp")], &[]),
            [None, None, Some("uv is running".to_owned())]
        );
        assert_eq!(why(vec![process(7, "uvicorn", "/tmp")], &[]), none());
    }

    #[test]
    fn homebrew_is_known_by_its_ruby() {
        let brew = [wanted(
            StorageKind::Homebrew,
            "/home/me/Library/Caches/Homebrew",
        )];
        let why = |program: &str| {
            let mut ruby = process(7, "ruby", "/tmp");
            ruby.program = Some(program.into());
            let table = Table {
                own: vec![ruby],
                parents: HashSet::new(),
            };
            by_processes(&table, &brew)
        };
        let own = "/opt/homebrew/Library/Homebrew/vendor/portable-ruby/4.0.0/bin/ruby";
        assert_eq!(why(own), [Some("brew is running".to_owned())]);
        assert_eq!(why("/usr/bin/ruby"), [None]);
    }

    #[test]
    fn a_file_is_open_in_every_folder_around_it() {
        let roots = [Path::new("/a/target"), Path::new("/a/target/b/target")];
        let mut open_in = Vec::new();
        for path in ["/a/target/b/target/file", "/a/target/c", "/a/targets"] {
            note(&roots, Path::new(path), &mut open_in);
        }
        assert_eq!(open_in, [0, 1]);
    }

    #[test]
    fn cockpit_keeps_what_its_own_work_needs() {
        let target = |root| wanted(StorageKind::Rust, root);
        let mut own = Own::default();
        assert_eq!(own.reason(&target("/home/me/app/target")), None);
        own.busy.push((
            "/home/me/app".into(),
            "A chat is at work in this project".into(),
        ));
        // Also a build folder that several projects share, further up.
        for in_use in [
            "/home/me/app/target",
            "/home/me/app/crates/ui/target",
            "/home/me/app/.next",
            "/home/me/target",
        ] {
            let kind = match in_use.ends_with(".next") {
                true => StorageKind::Next,
                false => StorageKind::Rust,
            };
            assert!(own.reason(&wanted(kind, in_use)).is_some(), "{in_use}");
        }
        for free in ["/home/me/app2/target", "/home/me/other/target"] {
            assert_eq!(own.reason(&target(free)), None, "{free}");
        }
        // The chat is in a part of the project whose build folder is further up.
        own.busy = vec![("/home/me/mono/services/api".into(), "busy".into())];
        assert_eq!(
            own.reason(&target("/home/me/mono/target")).as_deref(),
            Some("busy")
        );
        assert_eq!(
            own.reason(&target("/home/me/mono/services/web/target")),
            None
        );
        // A cache belongs to no project.
        assert_eq!(
            own.reason(&wanted(StorageKind::Npm, "/home/me/mono/services/api")),
            None
        );

        // Work in a folder that cannot be found keeps every build folder.
        own.somewhere = Some("somewhere".into());
        assert_eq!(
            own.reason(&target("/home/me/other/target")).as_deref(),
            Some("somewhere")
        );
        assert_eq!(
            own.reason(&wanted(StorageKind::Pip, "/home/me/.cache/pip")),
            None
        );

        // The update lies in the target folders of its checkout, and in no other.
        let mut own = Own {
            update: Some((Some("/home/me/cockpit".into()), "being built")),
            ..Own::default()
        };
        assert_eq!(
            own.reason(&target("/home/me/cockpit/target")).as_deref(),
            Some("being built")
        );
        assert!(
            own.reason(&target("/home/me/cockpit/.claude/worktrees/a/target"))
                .is_some()
        );
        assert_eq!(own.reason(&target("/home/me/cockpit2/target")), None);
        assert_eq!(
            own.reason(&wanted(StorageKind::Next, "/home/me/cockpit/site/.next")),
            None
        );
        // Where it is built is not known.
        own.update = Some((None, "being built"));
        assert!(own.reason(&target("/home/me/any/target")).is_some());
        assert_eq!(
            own.reason(&wanted(StorageKind::Turbo, "/home/me/any/.turbo")),
            None
        );
    }

    /// The table of this very machine: a child that holds a file open, and one that runs
    /// in a folder.
    #[test]
    fn this_machine_tells_who_uses_a_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("app/target/debug")).unwrap();
        fs::create_dir_all(root.join("other/target")).unwrap();
        fs::write(root.join("app/target/debug/artifact"), "x").unwrap();
        let spawn = |script: &str, folder: &Path| {
            let mut child = Command::new("/bin/sh")
                .args(["-c", script])
                .current_dir(folder)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            // Until it says so, it may not have opened anything.
            let mut line = String::new();
            let mut output = BufReader::new(child.stdout.take().unwrap());
            output.read_line(&mut line).unwrap();
            child
        };
        // `read` is part of the shell, so it starts nothing.
        let mut reader = spawn(
            "exec 3< app/target/debug/artifact; echo ready; read line",
            &root,
        );
        let mut worker = spawn("echo ready; read line", &root.join("other"));
        let (app, other) = (root.join("app/target"), root.join("other/target"));
        let roots = [app.as_path(), other.as_path()];
        let table = table(&roots).unwrap();
        for child in [&mut reader, &mut worker] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        let of = |pid: u32| table.own.iter().find(|process| process.pid == pid as i32);
        let reader = of(reader.id()).expect("the child is listed");
        assert_eq!(reader.open_in, [0]);
        assert_eq!(reader.folder.as_deref(), Some(root.as_path()));
        assert!(
            matches!(reader.name.as_str(), "sh" | "bash" | "dash"),
            "{}",
            reader.name
        );
        assert!(reader.program.as_deref().is_some_and(Path::is_absolute));
        let worker = of(worker.id()).unwrap();
        assert_eq!(worker.folder.as_deref(), Some(root.join("other").as_path()));
        assert!(worker.open_in.is_empty());
        // This test has started both, and is itself listed.
        let me = std::process::id() as i32;
        assert!(table.parents.contains(&me) && !table.parents.contains(&worker.pid));
        assert!(of(me as u32).is_some());

        // A shell that waits is nothing to wait for, but its open file is.
        let wanted = [
            Wanted {
                kind: StorageKind::Rust,
                root: &app,
            },
            Wanted {
                kind: StorageKind::Rust,
                root: &other,
            },
        ];
        let only = Table {
            own: vec![reader.clone(), worker.clone()],
            parents: table.parents.clone(),
        };
        let why = by_processes(&only, &wanted);
        assert!(
            why[0]
                .as_deref()
                .is_some_and(|why| why.ends_with("has files open in it"))
        );
        assert_eq!(why[1], None);
    }
}
