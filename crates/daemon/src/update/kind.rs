//! What an update has to replace: the daemon, only the page, or nothing that is installed.
//!
//! It follows from the files that differ between the installed commit and `main`. A file
//! counts for the daemon unless it is certain that neither `cargo build -p cockpit` nor
//! `deploy/install.sh` reads it. In doubt the update is a full one.

use protocol::UpdateKind;

use crate::changes::git::Git;

/// Read by `trunk build` alone. `crates/ui` is a member of the workspace, but the daemon
/// compiles none of it and includes no file of it, and its manifest can bring the daemon
/// nothing new without a change of `Cargo.lock`. What both are built from is not here:
/// `crates/protocol`, `Cargo.toml` and `Cargo.lock`.
const SCREEN: [&str; 2] = ["crates/ui/", "Trunk.toml"];

/// Read by no build and copied by no installer. A name that ends with `/` is a folder.
const NOTES: [&str; 8] = [
    "docs/",
    ".github/",
    "README.md",
    "SETUP.md",
    "LICENSE",
    ".gitignore",
    ".gitleaks.toml",
    ".gitleaksignore",
];

fn is_in(list: &[&str], path: &str) -> bool {
    list.iter().any(|known| match known.strip_suffix('/') {
        Some(_) => path.starts_with(known),
        None => path == *known,
    })
}

fn of_path(path: &str) -> UpdateKind {
    if is_in(&NOTES, path) {
        UpdateKind::Docs
    } else if is_in(&SCREEN, path) {
        UpdateKind::Screen
    } else {
        UpdateKind::Full
    }
}

/// The most that any of the paths asks for. Without a path nothing is to be built.
pub(super) fn of_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> UpdateKind {
    let rank = |kind| match kind {
        UpdateKind::Docs => 0,
        UpdateKind::Screen => 1,
        UpdateKind::Full => 2,
    };
    let kinds = paths.into_iter().map(of_path);
    kinds
        .max_by_key(|kind| rank(*kind))
        .unwrap_or(UpdateKind::Docs)
}

/// What differs between two commits. Whatever git cannot tell means a full update.
pub(super) async fn between(git: &Git, installed: &str, main: &str) -> UpdateKind {
    // A moved file counts at both of its places.
    let args = [
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        installed,
        main,
        "--",
    ];
    let Ok(names) = git.read(None, args, Vec::new()).await else {
        return UpdateKind::Full;
    };
    let Ok(names) = String::from_utf8(names) else {
        return UpdateKind::Full;
    };
    of_paths(names.split_terminator('\0'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use UpdateKind::{Docs, Full, Screen};

    #[test]
    fn only_what_the_daemon_is_not_built_from_spares_it() {
        for path in [
            "crates/ui/src/update.rs",
            "crates/ui/assets/app.css",
            "crates/ui/index.html",
            "crates/ui/vendor/xterm.js",
            "crates/ui/build.rs",
            "crates/ui/Cargo.toml",
            "Trunk.toml",
        ] {
            assert_eq!(of_path(path), Screen, "{path}");
        }
        for path in [
            "docs/DESIGN.md",
            "docs/pictures/a.png",
            "README.md",
            "SETUP.md",
            "LICENSE",
            ".github/workflows/security.yml",
            ".gitignore",
            ".gitleaks.toml",
        ] {
            assert_eq!(of_path(path), Docs, "{path}");
        }
        for path in [
            "crates/daemon/src/update.rs",
            "crates/daemon/src/brain/board/checks.sb",
            "crates/daemon/tests/daemon.rs",
            "crates/daemon/Cargo.toml",
            "crates/protocol/src/lib.rs",
            "crates/protocol/Cargo.toml",
            "Cargo.toml",
            "Cargo.lock",
            "deploy/speech.swift",
            "deploy/install.sh",
            "deploy/local.cockpit.plist",
            "deploy/standby/app.py",
            ".env.example",
            // Nobody knows what these would be for.
            "rust-toolchain.toml",
            ".cargo/config.toml",
            "build.rs",
            "crates/new/src/lib.rs",
            "crates/ui",
            "crates/uiux/src/main.rs",
            "Docs/DESIGN.md",
            "docs",
            "notes/README.md",
            "crates/daemon/README.md",
            "Trunk.toml.bak",
            "",
        ] {
            assert_eq!(of_path(path), Full, "{path}");
        }
    }

    #[test]
    fn one_file_of_the_daemon_makes_it_a_full_update() {
        assert_eq!(of_paths([]), Docs);
        assert_eq!(of_paths(["docs/a.md", "README.md"]), Docs);
        assert_eq!(of_paths(["docs/a.md", "crates/ui/src/a.rs"]), Screen);
        assert_eq!(of_paths(["crates/ui/src/a.rs", "Trunk.toml"]), Screen);
        let mixed = [
            "crates/ui/src/a.rs",
            "crates/protocol/src/lib.rs",
            "docs/a.md",
        ];
        assert_eq!(of_paths(mixed), Full);
        assert_eq!(of_paths(["docs/a.md", "Cargo.lock"]), Full);
    }
}
