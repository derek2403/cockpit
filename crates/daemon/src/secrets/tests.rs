use std::fs;

use super::{
    shape::tests::{random, random_hex},
    *,
};

struct Repo(tempfile::TempDir);

impl Repo {
    fn new() -> Self {
        let repo = Self(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "-b", "main"]);
        repo.write("readme.md", "hello\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "first"]);
        repo
    }

    fn place(&self, dir: &str) -> Place {
        Place {
            git: "git".into(),
            dir: self.0.path().join(dir),
            env: [
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_AUTHOR_NAME", "t"),
                ("GIT_AUTHOR_EMAIL", "t@example.com"),
                ("GIT_COMMITTER_NAME", "t"),
                ("GIT_COMMITTER_EMAIL", "t@example.com"),
            ]
            .map(|(key, value)| (key.into(), Some(value.into())))
            .to_vec(),
            confirmed: Vec::new(),
        }
    }

    fn git_in(&self, dir: &str, args: &[&str]) {
        let place = self.place(dir);
        let done = place.command(&place.dir).args(args).output().unwrap();
        assert!(done.status.success(), "git {args:?}");
    }

    fn git(&self, args: &[&str]) {
        self.git_in("", args);
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.0.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn check(&self, dir: &str) -> SecretsFound {
        self.place(dir).check().unwrap()
    }

    /// In words, as the user reads them.
    fn found(&self) -> Vec<String> {
        let found = self.check("").findings;
        found
            .iter()
            .map(|f| format!("{} {}", f.place(), f.what()))
            .collect()
    }
}

#[test]
fn kinds_of_files() {
    for (path, kind) in [
        (".env", Some("an env file")),
        ("a/.env.local", Some("an env file")),
        ("x.PEM", Some("a key file")),
        ("target/deploy/app-keypair.json", Some("a keystore")),
        ("UTC--2024-01-01T00-00-00.0Z--ab", Some("a keystore")),
        (".npmrc", Some("a file for sign-ins")),
        (".env.example", None),
        (".env.sample", None),
        ("id_rsa.pub", None),
        ("environment.ts", None),
    ] {
        assert_eq!(file_kind(path), kind, "{path}");
    }
}

#[test]
fn a_change_without_secrets_is_clean() {
    let repo = Repo::new();
    assert!(repo.found().is_empty());
    repo.write(
        ".env",
        "PORT=3000\nNODE_ENV=production\nHOST=localhost\nNAME=cockpit\n",
    );
    repo.write(".env.example", "API_KEY=your-key-here\nPORT=3000\n");
    repo.write(
        "a.ts",
        "const port = 3000; // production on localhost, cockpit\n",
    );
    repo.git(&["add", "a.ts", ".env.example"]);
    assert!(repo.found().is_empty());
}

#[test]
fn files_that_should_not_be_committed() {
    let repo = Repo::new();
    repo.write(".env", "PORT=3000\n");
    repo.write("a b/server.key", "x\n");
    repo.write(".npmrc", "save-exact=true\n");
    repo.write("b/.npmrc", "//registry.example.org/:_authToken=${TOKEN}\n");
    repo.write(
        "cert.pem",
        "-----BEGIN CERTIFICATE-----\nabc\n-----END CERTIFICATE-----\n",
    );
    repo.git(&["add", "."]);
    assert_eq!(
        repo.found(),
        [
            ".env an env file, which should not be committed",
            "a b/server.key a key file, which should not be committed",
            "b/.npmrc a file for sign-ins, which should not be committed"
        ]
    );
    // Once it is there, only what is new in it counts. Chosen passwords do as well.
    repo.git(&["commit", "-qm", "anyway"]);
    repo.write(".env", "PORT=3001\nDB_PASSWORD=hunter2hunter\n");
    repo.git(&["add", "."]);
    assert_eq!(
        repo.found(),
        [".env:2 value of DB_PASSWORD, which looks like a secret"]
    );
}

#[test]
fn values_of_env_files_by_name_only() {
    let repo = Repo::new();
    let (key, other) = (random(40), random_hex(64));
    repo.write(".env", &format!("PORT=3000\nSOME_KEY={key}\n"));
    repo.write("apps/web/.env.local", &format!("WALLET=\"{other}\"\n"));
    repo.write(
        "src/a.ts",
        &format!("// one\ncall(3000, '{key}');\nuse(`{other}`)\n"),
    );
    repo.git(&["add", "src"]);
    let found = repo.check("src");
    assert_eq!(
        repo.found(),
        [
            "src/a.ts:2 value of SOME_KEY from .env",
            "src/a.ts:3 value of WALLET from apps/web/.env.local"
        ]
    );
    let text = serde_json::to_string(&found).unwrap();
    assert!(!text.contains(&key) && !text.contains(&other));
    assert!(!found.seen.is_empty());
    // What is taken away is no finding.
    repo.git(&["commit", "-qm", "anyway"]);
    repo.write("src/a.ts", "// one\n");
    repo.git(&["add", "src"]);
    assert!(repo.found().is_empty());
}

#[test]
fn a_linked_working_tree_knows_the_env_files_of_the_main_one() {
    let repo = Repo::new();
    let key = random(40);
    repo.write(".env", &format!("SOME_KEY={key}\n"));
    repo.git(&["worktree", "add", "-q", "--detach", "side tree"]);
    repo.write("side tree/a.txt", &format!("{key}\n"));
    repo.git_in("side tree", &["add", "a.txt"]);
    let found = repo.check("side tree").findings;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].what(), "value of SOME_KEY from .env");
}

#[test]
fn keys_over_several_lines_and_in_templates() {
    let repo = Repo::new();
    let begin = format!("-----BEGIN {} KEY-----", "PRIVATE");
    repo.write("a.txt", &format!("x\n{begin}\n{}\n", random(64)));
    repo.write("b.txt", &format!("looks for {begin}\nand nothing else\n"));
    repo.write(".env.example", &format!("API_TOKEN={}\n", random(40)));
    repo.git(&["add", "."]);
    assert_eq!(
        repo.found(),
        [
            ".env.example:1 value of API_TOKEN, which looks like a secret",
            "a.txt:2 private key"
        ]
    );
}

#[test]
fn a_merge_is_only_asked_about_what_is_new() {
    let repo = Repo::new();
    let line = |name: &str| format!("const {name} = \"{}\";\n", random(40));
    repo.git(&["switch", "-qc", "side"]);
    repo.write("side.ts", &line("sideKey"));
    repo.git(&["add", "."]);
    repo.git(&["commit", "-qm", "side"]);
    repo.git(&["switch", "-q", "main"]);
    repo.write("main.ts", "x\n");
    repo.git(&["add", "."]);
    repo.git(&["commit", "-qm", "main"]);
    repo.git(&["merge", "-q", "--no-commit", "--no-ff", "side"]);
    assert!(repo.found().is_empty());
    repo.write("main.ts", &line("mainKey"));
    repo.git(&["add", "."]);
    assert_eq!(
        repo.found(),
        ["main.ts:1 value of mainKey, which looks like a secret"]
    );
}

#[test]
fn what_is_not_looked_into_is_said() {
    let repo = Repo::new();
    repo.write("a.bin", "a\0b");
    repo.write("big.txt", &"some words\n".repeat(500_000));
    repo.git(&["add", "."]);
    let found = repo.check("");
    assert!(found.findings.is_empty());
    assert_eq!(found.skipped, ["a.bin", "big.txt"]);
    assert_eq!(
        not_checked(&found).unwrap(),
        "Not checked for secrets, as binary or very large: a.bin, big.txt."
    );
}

#[test]
fn many_findings_are_counted() {
    let repo = Repo::new();
    let line = format!("const apiKey = \"{}\";\n", random(40));
    repo.write("a.ts", &line.repeat(60));
    repo.git(&["add", "."]);
    let found = repo.check("");
    assert_eq!((found.findings.len(), found.more), (50, 10));
}

#[test]
fn a_first_commit_and_no_repository() {
    let repo = Repo(tempfile::tempdir().unwrap());
    assert!(repo.place("").check().is_err());
    repo.git(&["init", "-q"]);
    repo.write(".env", "A=b\n");
    repo.git(&["add", "."]);
    assert_eq!(repo.found().len(), 1);
}

#[test]
fn settings_of_the_user_hide_no_line() {
    let repo = Repo::new();
    repo.git(&["config", "diff.interHunkContext", "5"]);
    repo.git(&["config", "diff.noprefix", "true"]);
    repo.write("a.ts", "one\ntwo\nthree\n");
    repo.git(&["add", "."]);
    repo.git(&["commit", "-qm", "a"]);
    repo.write(
        "a.ts",
        &format!("1\ntwo\nconst apiKey = \"{}\";\n", random(40)),
    );
    repo.git(&["add", "."]);
    assert_eq!(
        repo.found(),
        ["a.ts:3 value of apiKey, which looks like a secret"]
    );
}
