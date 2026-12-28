//! Commands that the files of a project offer. They are only shown: what runs is what the user
//! has added.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use protocol::{MAX_COMMAND_BYTES, MAX_COMMAND_NAME, Suggestion};
use serde_json::Value;

use super::output::is_unseen;
use crate::safe_fs;

const MAX_FILE: u64 = 512 << 10;
const MAX_SUGGESTIONS: usize = 100;
/// From one file.
const MAX_EACH: usize = 40;
const MAX_FOLDERS: usize = 60;
/// Of the folder looked at, before it is said to have too much in it.
const MAX_ENTRIES: usize = 2_000;
const MAX_ABOUT: usize = 200;
const SKIPPED: [&str; 6] = ["node_modules", "target", "dist", "build", "vendor", "venv"];

/// One folder, the project itself or one in it.
struct Place<'a> {
    root: &'a Path,
    /// Within `root`.
    folder: String,
    found: &'a mut Vec<Suggestion>,
}

/// Looks into the project and the folders right in it. `root` is canonical. Blocking.
pub fn find(root: &Path) -> Vec<Suggestion> {
    let mut found = Vec::new();
    for folder in std::iter::once(String::new()).chain(folders(root)) {
        Place {
            root,
            folder,
            found: &mut found,
        }
        .look();
        if found.len() >= MAX_SUGGESTIONS {
            break;
        }
    }
    found.truncate(MAX_SUGGESTIONS);
    found
}

fn folders(root: &Path) -> Vec<String> {
    let entries = fs::read_dir(root).into_iter().flatten().take(MAX_ENTRIES);
    let mut folders: Vec<_> = entries
        .flatten()
        // Not of a link, which may lead anywhere.
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.') && !SKIPPED.contains(&name.as_str()))
        .filter(|name| !name.contains(is_unseen))
        .collect();
    folders.sort_unstable();
    folders.truncate(MAX_FOLDERS);
    folders
}

impl Place<'_> {
    fn path(&self, name: &str) -> PathBuf {
        self.root.join(&self.folder).join(name)
    }

    fn has(&self, name: &str) -> bool {
        fs::symlink_metadata(self.path(name)).is_ok_and(|m| m.is_file())
    }

    fn read(&self, name: &str) -> Option<String> {
        let file = safe_fs::open(&self.path(name)).ok()?;
        // Not a pipe, which would never end.
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut text = String::new();
        file.take(MAX_FILE).read_to_string(&mut text).ok()?;
        Some(text)
    }

    fn add(&mut self, source: &str, name: &str, command: String, about: &str) {
        let is_usable = ![name, &command].iter().any(|text| text.contains(is_unseen))
            && command.len() <= MAX_COMMAND_BYTES
            && name.chars().count() <= MAX_COMMAND_NAME;
        let from_here = |s: &&Suggestion| s.source == source && s.folder == self.folder;
        if is_usable && self.found.iter().filter(from_here).count() < MAX_EACH {
            let about = about.split_whitespace().collect::<Vec<_>>().join(" ");
            let about = about.chars().filter(|c| !is_unseen(*c));
            self.found.push(Suggestion {
                name: name.to_owned(),
                command,
                folder: self.folder.clone(),
                source: source.to_owned(),
                about: about.take(MAX_ABOUT).collect(),
            });
        }
    }

    fn look(&mut self) {
        self.package();
        self.cargo();
        self.make();
        self.just();
        self.python();
        if self.has("go.mod") {
            for (name, command) in [
                ("Build", "go build ./..."),
                ("Test", "go test ./..."),
                ("Vet", "go vet ./..."),
            ] {
                self.add("go.mod", name, command.into(), "");
            }
        }
        let names = [
            "compose.yaml",
            "compose.yml",
            "docker-compose.yaml",
            "docker-compose.yml",
        ];
        if let Some(name) = names.into_iter().find(|name| self.has(name)) {
            self.add(name, "Docker compose", "docker compose up".into(), "");
        }
    }

    fn package(&mut self) {
        const SOURCE: &str = "package.json";
        let Some(package) = self
            .read(SOURCE)
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        else {
            return;
        };
        let manager = self.manager(&package);
        for (name, script) in package["scripts"].as_object().into_iter().flatten() {
            // Those that run by themselves, before or after another one.
            let is_hook = ["pre", "post"].iter().any(|start| {
                let rest = name.strip_prefix(start);
                rest.is_some_and(|rest| package["scripts"].get(rest).is_some())
            });
            if let (Some(script), Some(word)) = (script.as_str(), shell_word(name))
                && !is_hook
            {
                self.add(SOURCE, name, format!("{manager} run {word}"), script);
            }
        }
    }

    /// The package manager of this folder, or else of the project.
    fn manager(&self, package: &Value) -> &'static str {
        let named = package["packageManager"].as_str().unwrap_or_default();
        let known = ["pnpm", "yarn", "bun", "npm"];
        if let Some(name) = known
            .into_iter()
            .find(|name| named.starts_with(&format!("{name}@")))
        {
            return name;
        }
        let locks = [
            ("pnpm-lock.yaml", "pnpm"),
            ("yarn.lock", "yarn"),
            ("bun.lock", "bun"),
            ("bun.lockb", "bun"),
            ("package-lock.json", "npm"),
        ];
        let here = locks.iter().find(|(lock, _)| self.has(lock));
        let above = || {
            locks
                .iter()
                .find(|(lock, _)| self.root.join(lock).is_file())
        };
        here.or_else(above).map_or("npm", |(_, name)| name)
    }

    fn cargo(&mut self) {
        const SOURCE: &str = "Cargo.toml";
        // The commands of a workspace are for all of its crates.
        if !self.has(SOURCE) || (!self.folder.is_empty() && self.root.join(SOURCE).is_file()) {
            return;
        }
        for (name, command) in [
            ("Test", "cargo test"),
            ("Build", "cargo build"),
            ("Clippy", "cargo clippy --all-targets"),
        ] {
            self.add(SOURCE, name, command.into(), "");
        }
        if self.path("src/main.rs").is_file() {
            self.add(SOURCE, "Run", "cargo run".into(), "");
        }
    }

    fn make(&mut self) {
        let names = ["GNUmakefile", "Makefile", "makefile"];
        // Capital letters make no difference to the usual file system.
        let Some(source) = names.into_iter().find(|name| self.has(name)) else {
            return;
        };
        let text = self.read(source).unwrap_or_default();
        for target in text.lines().filter_map(make_target) {
            let command = format!("make {target}");
            if !self
                .found
                .iter()
                .any(|s| s.command == command && s.folder == self.folder)
            {
                self.add(source, target, command, "");
            }
        }
    }

    fn just(&mut self) {
        let names = ["justfile", "Justfile", ".justfile"];
        let Some(source) = names.into_iter().find(|name| self.has(name)) else {
            return;
        };
        let text = self.read(source).unwrap_or_default();
        for recipe in text.lines().filter_map(just_recipe) {
            self.add(source, recipe, format!("just {recipe}"), "");
        }
    }

    fn python(&mut self) {
        const SOURCE: &str = "pyproject.toml";
        let Some(text) = self.read(SOURCE) else {
            return;
        };
        let runner = match () {
            () if self.has("uv.lock") => "uv run ",
            () if self.has("poetry.lock") => "poetry run ",
            () => "",
        };
        for (tool, name, command) in [
            ("pytest", "Pytest", "pytest"),
            ("ruff", "Ruff", "ruff check"),
            ("mypy", "Mypy", "mypy ."),
        ] {
            if text.contains(tool) {
                self.add(SOURCE, name, format!("{runner}{command}"), "");
            }
        }
    }
}

/// As the shell takes it for one word that is no option.
fn shell_word(name: &str) -> Option<String> {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "_-:./@+".contains(c);
    if name.is_empty() || name.starts_with('-') || name.contains(char::is_control) {
        None
    } else if name.chars().all(is_plain) {
        Some(name.to_owned())
    } else {
        Some(format!("'{}'", name.replace('\'', "'\\''")))
    }
}

fn is_target(name: &str) -> bool {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(is_plain)
}

/// `test: build`, but not `NAME := value` or `%.o: %.c`.
fn make_target(line: &str) -> Option<&str> {
    let (name, rest) = line.split_once(':')?;
    let name = name.trim_end();
    // A file that is made is seldom what somebody asks for.
    let is_file = name.contains('.');
    (is_target(name) && !is_file && !rest.trim_start_matches(':').starts_with('=')).then_some(name)
}

/// `test filter='':`, but not one that needs something to be typed.
fn just_recipe(line: &str) -> Option<&str> {
    let (head, rest) = line.split_once(':')?;
    let mut words = head.trim_start_matches('@').split_whitespace();
    let name = words.next()?;
    let is_optional = |word: &str| word.contains('=') || word.starts_with('*');
    let is_recipe = !line.starts_with(char::is_whitespace) && !rest.starts_with('=');
    (is_recipe && is_target(name) && words.all(is_optional)).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(files: &[(&str, &str)]) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let words = |s: Suggestion| match s.folder.as_str() {
            "" => s.command,
            folder => format!("{folder}: {}", s.command),
        };
        find(&dir.path().canonicalize().unwrap())
            .into_iter()
            .map(words)
            .collect()
    }

    #[test]
    fn scripts_run_with_the_right_manager() {
        let package = r#"{"scripts":{"test":"vitest","pretest":"tsc","it's; rm":"x","-x":"y"}}"#;
        let run = |m: &str| vec![format!("{m} run 'it'\\''s; rm'"), format!("{m} run test")];
        let of = |lock| {
            let mut found = found(&[("package.json", package), (lock, "")]);
            found.sort();
            found
        };
        assert_eq!(of("pnpm-lock.yaml"), run("pnpm"));
        assert_eq!(of("yarn.lock"), run("yarn"));
        assert_eq!(of("bun.lock"), run("bun"));
        assert_eq!(of("other"), run("npm"));
        let named = r#"{"packageManager":"yarn@4.1.0","scripts":{"dev":"vite"}}"#;
        let files = [
            ("package.json", "{"),
            ("pnpm-lock.yaml", ""),
            ("web/package.json", named),
        ];
        assert_eq!(found(&files), ["web: yarn run dev"]);
    }

    #[test]
    fn many_scripts_and_hidden_characters() {
        let scripts: Vec<_> = (10..40).map(|n| format!("\"s{n}\":\"x\"")).collect();
        let package = format!("{{\"scripts\":{{{}}}}}", scripts.join(","));
        let files = [("package.json", package.as_str()), ("web/go.mod", "")];
        assert_eq!(found(&files).len(), 33);

        let dir = tempfile::tempdir().unwrap();
        let odd = "{\"scripts\":{\"a\":\"ls \u{202e}x\",\"b\u{202e}\":\"ls\"}}";
        fs::write(dir.path().join("package.json"), odd).unwrap();
        let found = find(&dir.path().canonicalize().unwrap());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].about, "ls x");
    }

    #[test]
    fn targets_and_recipes() {
        let make = ".PHONY: test\nCC := gcc\nV ::= 1\ntest: build\n\techo: hi\nbuild:\nbuild:\n%.o: %.c\nout.txt: a\n$(X): b\n";
        assert_eq!(found(&[("Makefile", make)]), ["make test", "make build"]);
        let just = "set shell := ['sh']\nname := 'x'\ntest filter='':\n  echo a: b\n@lint *args: test\ndeploy host:\n_own:\n";
        assert_eq!(found(&[("justfile", just)]), ["just test", "just lint"]);
    }

    #[test]
    fn the_other_kinds() {
        let files = [
            ("Cargo.toml", "[workspace]"),
            ("core/Cargo.toml", "[package]"),
            ("api/go.mod", "module api"),
            ("jobs/pyproject.toml", "[tool.ruff]"),
            ("jobs/uv.lock", ""),
            ("node_modules/x/Makefile", "a:"),
            ("compose.yaml", ""),
        ];
        assert_eq!(
            found(&files),
            [
                "cargo test",
                "cargo build",
                "cargo clippy --all-targets",
                "docker compose up",
                "api: go build ./...",
                "api: go test ./...",
                "api: go vet ./...",
                "jobs: uv run ruff check",
            ]
        );
    }

    #[test]
    fn links_lead_nowhere() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (inside, outside) = (root.join("in"), root.join("out"));
        fs::create_dir_all(&inside).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("Makefile"), "test:").unwrap();
        std::os::unix::fs::symlink(outside.join("Makefile"), inside.join("Makefile")).unwrap();
        std::os::unix::fs::symlink(&outside, inside.join("folder")).unwrap();
        assert_eq!(find(&inside), []);
        // Even one that takes the place of a folder once that has been listed.
        let mut found = Vec::new();
        let place = Place {
            root: &inside,
            folder: "folder".into(),
            found: &mut found,
        };
        assert_eq!(place.read("Makefile"), None);
    }
}
