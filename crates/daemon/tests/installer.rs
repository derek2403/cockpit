//! `deploy/install.sh --ui-only` on a temporary prefix. The tools that build and launchd
//! are stand-ins, and the page is one file.
#![cfg(target_os = "macos")]

use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

use tempfile::TempDir;

/// Builds a page that names the commit, unless there is a file `broken`.
const TRUNK: &str = r#"#!/bin/bash
echo "trunk $*" >> "$HOME/calls"
[ ! -e "$HOME/broken" ] || { echo "no such icon" >&2; exit 1; }
mkdir -p dist && git rev-parse HEAD > dist/index.html && touch dist/.trunk-lock
"#;
/// Stands for `xcrun swiftc`, and fails if there is a file `no-speech`.
const XCRUN: &str = r#"#!/bin/bash
[ "$1" = swiftc ] || exit 0
[ ! -e "$HOME/no-speech" ] || { echo "no such module" >&2; exit 1; }
while [ "$1" != -o ]; do shift; done
echo "the helper" > "$2" && chmod +x "$2"
"#;
const OTHERS: &str = "#!/bin/bash\necho \"${0##*/} $*\" >> \"$HOME/calls\"\nexit 1\n";

struct Place(TempDir);

impl Place {
    fn new() -> Self {
        let place = Self(tempfile::tempdir().unwrap());
        for dir in [
            "tools",
            "repo/deploy",
            "prefix/bin",
            "prefix/state",
            "prefix/ui",
        ] {
            fs::create_dir_all(place.path(dir)).unwrap();
        }
        let real = concat!(env!("CARGO_MANIFEST_DIR"), "/../../deploy/install.sh");
        fs::copy(real, place.path("repo/deploy/install.sh")).unwrap();
        fs::write(place.path("repo/.gitignore"), "target\ndist\n").unwrap();
        place.script("tools/trunk", TRUNK);
        // None of these may be needed for a page.
        place.script("tools/sw_vers", "#!/bin/bash\necho 26.1\n");
        place.script("tools/xcrun", XCRUN);
        for tool in ["cargo", "launchctl"] {
            place.script(&format!("tools/{tool}"), OTHERS);
        }
        place.script("tools/rustup", "#!/bin/bash\necho wasm32-unknown-unknown\n");
        place.script("prefix/bin/cockpit", "the daemon");
        fs::write(place.path("prefix/ui/index.html"), "old page").unwrap();
        fs::write(place.path("prefix/ui/gone.js"), "old").unwrap();
        fs::write(place.path("prefix/state/source"), "as before").unwrap();
        place.script(
            "prefix/after-update",
            "#!/bin/bash\necho \"after-update\" >> \"$HOME/calls\"\n",
        );
        place.git(&["init", "-qb", "main"]);
        place.commit();
        place
    }

    fn path(&self, path: &str) -> PathBuf {
        // The installer names the real place of a folder, not a link to it.
        self.0.path().canonicalize().unwrap().join(path)
    }

    fn script(&self, path: &str, text: &str) {
        fs::write(self.path(path), text).unwrap();
        fs::set_permissions(self.path(path), fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.path(path)).unwrap_or_default()
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=a", "-c", "user.email=a@example.com"])
            .args(args)
            .current_dir(self.path("repo"))
            .env("HOME", self.path(""))
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn commit(&self) -> String {
        self.git(&["add", "."]);
        self.git(&["commit", "-qm", "Next", "--allow-empty"]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// Whether it worked, and what it said.
    fn install(&self, args: &[&str]) -> (bool, String) {
        let out = Command::new("/bin/bash")
            .arg(self.path("repo/deploy/install.sh"))
            .args(args)
            .arg("--prefix")
            .arg(self.path("prefix"))
            .env_clear()
            .env("HOME", self.path(""))
            .env("TMPDIR", self.path(""))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("tools").display()),
            )
            .output()
            .unwrap();
        let said = [out.stdout, out.stderr].concat();
        (out.status.success(), String::from_utf8(said).unwrap())
    }

    fn is_untouched(&self) -> bool {
        self.read("prefix/ui/index.html") == "old page"
            && self.read("prefix/state/source") == "as before"
    }
}

#[test]
fn only_the_page_is_built_and_swapped() {
    let place = Place::new();
    let commit = place.commit();
    let (done, said) = place.install(&["--ui-only", "--build-only"]);
    assert!(done, "{said}");
    assert!(place.is_untouched());

    let (done, said) = place.install(&["--ui-only", "--built"]);
    assert!(done, "{said}");
    assert_eq!(place.read("prefix/ui/index.html").trim(), commit);
    for gone in [
        "ui/gone.js",
        "ui/.trunk-lock",
        "ui.old",
        "ui.new",
        "state/source.new",
    ] {
        assert!(!place.path("prefix").join(gone).exists(), "{gone}");
    }
    let (repo, prefix) = (place.path("repo"), place.path("prefix"));
    let source = format!("{}\n{commit}\n{}\n", repo.display(), prefix.display());
    assert_eq!(place.read("prefix/state/source"), source);
    // The daemon, its settings and launchd were left alone.
    assert_eq!(place.read("prefix/bin/cockpit"), "the daemon");
    assert!(!place.path("prefix/env").exists() && !place.path("Library").exists());
    assert_eq!(place.read("calls"), "trunk build --release\nafter-update\n");
}

#[test]
fn a_page_that_cannot_be_built_leaves_the_old_one() {
    let place = Place::new();
    fs::write(place.path("broken"), "").unwrap();
    for args in [&["--ui-only"][..], &["--ui-only", "--build-only"]] {
        let (done, said) = place.install(args);
        assert!(!done && said.contains("no such icon"), "{said}");
        assert!(said.contains("nothing was installed"), "{said}");
    }
    let (done, said) = place.install(&["--ui-only", "--built"]);
    assert!(!done && said.contains("no finished build"), "{said}");
    assert!(place.is_untouched());
}

#[test]
fn a_build_of_the_page_is_no_build_of_the_daemon_or_of_another_commit() {
    let place = Place::new();
    let (done, said) = place.install(&["--ui-only", "--build-only"]);
    assert!(done, "{said}");
    let (done, said) = place.install(&["--built", "--no-load"]);
    assert!(!done && said.contains("no finished build"), "{said}");
    place.commit();
    let (done, said) = place.install(&["--ui-only", "--built"]);
    assert!(!done && said.contains("no finished build"), "{said}");
    assert!(place.is_untouched());

    fs::remove_file(place.path("prefix/bin/cockpit")).unwrap();
    let (done, said) = place.install(&["--ui-only"]);
    assert!(!done && said.contains("not installed"), "{said}");
}

/// A place where the daemon can be built too.
fn full() -> Place {
    let place = Place::new();
    for file in [
        ".env.example",
        "deploy/login-url.sh",
        "deploy/local.cockpit.plist",
    ] {
        let real = format!("{}/../../{file}", env!("CARGO_MANIFEST_DIR"));
        fs::copy(real, place.path("repo").join(file)).unwrap();
    }
    place.script(
        "tools/cargo",
        "#!/bin/bash\nmkdir -p target/release && echo new > target/release/cockpit && chmod +x target/release/cockpit\n",
    );
    place.script("tools/claude", "#!/bin/bash\n");
    place
}

#[test]
fn the_helper_for_speech_comes_with_the_daemon_and_an_old_one_goes() {
    let place = full();
    let helper = "prefix/bin/cockpit-speech";
    place.commit();
    let (done, said) = place.install(&["--build-only"]);
    assert!(done && !place.path(helper).exists(), "{said}");
    let (done, said) = place.install(&["--built", "--no-load"]);
    assert!(done, "{said}");
    assert_eq!(place.read(helper), "the helper\n");
    // A new page alone leaves it where it is.
    let (done, said) = place.install(&["--ui-only"]);
    assert!(done && place.path(helper).exists(), "{said}");

    // One that cannot be built is no reason to stay with the old version.
    fs::write(place.path("no-speech"), "").unwrap();
    let (done, said) = place.install(&["--no-load"]);
    assert!(done && said.contains("no such module"), "{said}");
    assert!(said.contains("Dictate is left out"), "{said}");
    assert!(!place.path(helper).exists());
    assert!(!place.path("prefix/bin/cockpit-speech.new").exists());

    fs::remove_file(place.path("no-speech")).unwrap();
    assert!(place.install(&["--no-load"]).0 && place.path(helper).exists());
    place.script("tools/sw_vers", "#!/bin/bash\necho 15.7.1\n");
    let (done, said) = place.install(&["--no-load"]);
    assert!(done && said.contains("needs macOS 26"), "{said}");
    assert!(!place.path(helper).exists());
}

#[test]
fn a_full_install_replaces_the_page_too_and_notes_the_commit() {
    let place = full();
    let commit = place.commit();
    let (done, said) = place.install(&["--build-only"]);
    assert!(done && place.is_untouched(), "{said}");
    let (done, said) = place.install(&["--built", "--no-load"]);
    assert!(done, "{said}");
    assert_eq!(place.read("prefix/bin/cockpit"), "new\n");
    assert_eq!(place.read("prefix/ui/index.html").trim(), commit);
    assert_eq!(
        place.read("prefix/state/source").lines().nth(1),
        Some(&*commit)
    );
    for gone in ["ui/gone.js", "ui.old", "ui.new", "state/source.new"] {
        assert!(!place.path("prefix").join(gone).exists(), "{gone}");
    }
    assert!(!place.read("calls").contains("launchctl"));
}
