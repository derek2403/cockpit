//! The env files of a project that are not in its repository, and which of their values are
//! secrets. Most are not: ports, modes, addresses and names stand there as well.

use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::Read,
    path::Path,
};

use super::{
    forms, is_env_name, is_template,
    shape::{self, Name},
};

const MAX_DEPTH: usize = 6;
const MAX_FOLDERS: usize = 3000;
const MAX_FILES: usize = 40;
const MAX_SIZE: u64 = 256 << 10;
const MAX_VALUES: usize = 1000;
/// Nobody keeps env files there, and they are large.
const PASSED_OVER: [&str; 14] = [
    "node_modules",
    ".git",
    "target",
    "dist",
    "build",
    "out",
    "vendor",
    "venv",
    ".venv",
    "__pycache__",
    ".next",
    ".turbo",
    ".cache",
    "Pods",
];
/// The shortest value that counts, and how many bytes of each are looked up.
const HEAD: usize = 8;

pub struct EnvValue {
    pub name: String,
    /// From the top of the working tree.
    pub from: String,
    value: String,
}

/// The env files of a working tree, the nearest first, from its top. Blocking and bounded.
pub fn files(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = VecDeque::from([(String::new(), 0)]);
    let mut seen = 0;
    while let Some((folder, depth)) = folders.pop_front() {
        seen += 1;
        if seen > MAX_FOLDERS || found.len() >= MAX_FILES {
            break;
        }
        // Another repository, or another working tree of this one.
        if depth > 0 && root.join(&folder).join(".git").exists() {
            continue;
        }
        let Ok(entries) = fs::read_dir(root.join(&folder)) else {
            continue;
        };
        let mut names: Vec<(String, bool)> = entries
            .flatten()
            .filter_map(|entry| {
                // Not into links, which may lead in circles.
                let is_folder = entry.file_type().ok()?.is_dir();
                Some((entry.file_name().into_string().ok()?, is_folder))
            })
            .collect();
        names.sort();
        for (name, is_folder) in names {
            let path = match folder.as_str() {
                "" => name.clone(),
                _ => format!("{folder}/{name}"),
            };
            if is_folder {
                if depth < MAX_DEPTH && !PASSED_OVER.contains(&name.as_str()) {
                    folders.push_back((path, depth + 1));
                }
            } else if is_env_name(&name.to_lowercase())
                && !is_template(&name.to_lowercase())
                && found.len() < MAX_FILES
            {
                found.push(path);
            }
        }
    }
    found
}

/// The name and the value of a line such as `export NAME="value" # why`.
pub fn assignment(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    let line = line.strip_prefix("export ").unwrap_or(line);
    let (name, value) = line.split_once('=')?;
    let name = name.trim();
    let is_name = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    if name.is_empty() || !name.bytes().all(is_name) {
        return None;
    }
    let value = value.trim();
    let quote = value
        .chars()
        .next()
        .filter(|c| ['"', '\'', '`'].contains(c));
    let value = match quote {
        Some(quote) => value[1..].split(quote).next().unwrap_or_default(),
        None => value.split(" #").next().unwrap_or_default().trim_end(),
    };
    Some((name, value))
}

/// The password in `scheme://user:password@host`, unless it is one that everybody uses for a
/// database of their own.
fn password_in(address: &str) -> Option<&str> {
    let (_, rest) = address.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    let (user, _) = host.rsplit_once('@')?;
    let (user, password) = user.split_once(':')?;
    (password != user && shape::looks_chosen(password) || shape::looks_random(password))
        .then_some(password)
}

/// A part of an address that only its owner should know, as in the addresses of nodes.
fn key_in(address: &str) -> Option<&str> {
    let (_, rest) = address.split_once("://")?;
    let mut parts = rest.split(['/', '?', '&', '=', '#']).skip(1);
    parts.find(|part| shape::looks_random(part) && !shape::is_address(part))
}

/// What of a value would give a secret away. Whoever reads the page or the chain knows many
/// others, so a name that says so, an address and a plain word do not count.
fn secret_in<'a>(name: &str, value: &'a str) -> Option<&'a str> {
    if value.len() < HEAD || shape::is_placeholder(value) && !shape::is_phrase(value) {
        return None;
    }
    if value.contains("://") {
        // `NEXT_PUBLIC_RPC_URL` is in every page, but `RPC_URL` is not.
        let is_open = shape::words(name)
            .iter()
            .any(|w| ["public", "vite"].contains(&w.as_str()));
        return password_in(value).or_else(|| key_in(value).filter(|_| !is_open));
    }
    if forms::is_published(value) {
        return None;
    }
    let is_secret = match shape::name(name) {
        Name::Open => false,
        Name::Secret if shape::is_address(value) => shape::names_key(name),
        Name::Secret => {
            shape::looks_random(value) || shape::looks_chosen(value) || shape::is_phrase(value)
        }
        Name::Plain => shape::looks_random(value) && !shape::is_address(value),
    };
    is_secret.then_some(value)
}

pub fn is_secret(name: &str, value: &str) -> bool {
    secret_in(name, value).is_some()
}

/// Adds the secrets of one file. What cannot be read is left out.
pub fn read(root: &Path, path: &str, values: &mut Vec<EnvValue>) {
    let mut text = Vec::new();
    // Not a pipe, which would never end.
    let file = root.join(path);
    if !fs::metadata(&file).is_ok_and(|m| m.is_file() && m.len() <= MAX_SIZE) {
        return;
    }
    let read = fs::File::open(&file).and_then(|file| file.take(MAX_SIZE).read_to_end(&mut text));
    if read.is_err() {
        return;
    }
    for line in String::from_utf8_lossy(&text).lines() {
        let Some((name, value)) = assignment(line) else {
            continue;
        };
        let Some(value) = secret_in(name, value) else {
            continue;
        };
        if values.len() < MAX_VALUES && values.iter().all(|known| known.value != value) {
            values.push(EnvValue {
                name: name.to_owned(),
                from: path.to_owned(),
                value: value.to_owned(),
            });
        }
    }
}

/// The values by how they begin, so that a line is gone through once, however many there are.
pub struct Values<'a>(HashMap<[u8; HEAD], Vec<&'a EnvValue>>);

impl<'a> Values<'a> {
    pub fn new(values: &'a [EnvValue]) -> Self {
        let mut heads: HashMap<_, Vec<_>> = HashMap::new();
        for value in values {
            if let Some(head) = value.value.as_bytes().first_chunk() {
                heads.entry(*head).or_default().push(value);
            }
        }
        Self(heads)
    }

    /// Those that stand in the line, each once.
    pub fn find(&self, line: &str) -> Vec<&'a EnvValue> {
        let mut found: Vec<&EnvValue> = Vec::new();
        if self.0.is_empty() {
            return found;
        }
        let bytes = line.as_bytes();
        for (at, head) in bytes.windows(HEAD).enumerate() {
            let Some(values) = <&[u8; HEAD]>::try_from(head)
                .ok()
                .and_then(|h| self.0.get(h))
            else {
                continue;
            };
            for value in values {
                let wanted = value.value.as_bytes();
                // A short one may be part of a longer word by chance.
                let end = at + wanted.len();
                let goes_on = |at: Option<usize>| {
                    let byte = at.and_then(|at| bytes.get(at));
                    byte.is_some_and(u8::is_ascii_alphanumeric)
                };
                let is_apart = !goes_on(at.checked_sub(1)) && !goes_on(Some(end));
                if bytes[at..].starts_with(wanted)
                    && (is_apart || shape::looks_random(&value.value))
                    && !found.iter().any(|known| std::ptr::eq(*known, *value))
                {
                    found.push(value);
                }
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::super::shape::tests::{random, random_hex};
    use super::*;

    #[test]
    fn lines_of_env_files() {
        for (line, wanted) in [
            ("A=b", Some(("A", "b"))),
            ("  export A_1 = b c # why", Some(("A_1", "b c"))),
            ("A=\"b # c\" # d", Some(("A", "b # c"))),
            ("A='b'", Some(("A", "b"))),
            ("A=b#c", Some(("A", "b#c"))),
            ("A=\u{fc}", Some(("A", "\u{fc}"))),
            ("A=", Some(("A", ""))),
            ("# A B=b", None),
            ("words", None),
            ("if [ a = b ]", None),
        ] {
            assert_eq!(assignment(line), wanted, "{line}");
        }
    }

    #[test]
    fn which_values_are_secrets() {
        let (key, hex) = (random(40), random_hex(64));
        let words = ["apple", "brick", "cloud", "drift", "ember", "frost"];
        for (name, value) in [
            ("API_KEY", key.clone()),
            ("SOMETHING", key.clone()),
            ("PRIVATE_KEY", format!("0x{hex}")),
            ("SUPPLIER", hex.clone()),
            ("DB_PASSWORD", "hunter2hunter".into()),
            ("MNEMONIC", words.repeat(2).join(" ")),
            (
                "RPC_URL",
                format!("https://node.internal/v2/{}", random(32)),
            ),
            (
                "DATABASE_URL",
                format!("postgres://app:{}@db:5432/app", "s3cr3tP4ss"),
            ),
        ] {
            assert!(is_secret(name, &value), "{name}");
        }
        for (name, value) in [
            ("PORT", "3000"),
            ("NODE_ENV", "production"),
            ("HOST", "localhost:3000"),
            ("API_KEY", ""),
            ("API_KEY", "your-key-here-1234"),
            ("DB_PASSWORD", "postgres"),
            ("DB_PASSWORD", "short1"),
            ("AUTH_METHOD", "password"),
            ("API_URL", "https://api.internal/v1/users"),
            (
                "DATABASE_URL",
                "postgres://postgres:postgres@localhost:5432/app",
            ),
            ("REGION", "eu-central-1"),
            ("APP_NAME", "my-application-2"),
            ("LOG_FORMAT", "%h %l %u %t"),
            ("NEXT_PUBLIC_API_KEY", &key),
            ("TOKEN_ADDRESS", &key),
            (
                "NEXT_PUBLIC_RPC_URL",
                &format!("https://node.internal/{key}"),
            ),
            ("ADMIN_CAP", &format!("0x{hex}")),
            ("TOKEN", &format!("0x{}", &hex[..40])),
            ("TREASURY", &random(44)),
            (
                "EXPLORER_URL",
                &format!("https://scan.internal/object/0x{hex}"),
            ),
        ] {
            assert!(!is_secret(name, value), "{name}");
        }
    }

    #[test]
    fn values_in_lines() {
        let value = |name: &str, value: &str| EnvValue {
            name: name.into(),
            from: ".env".into(),
            value: value.into(),
        };
        let long = random(40);
        let list = [value("A", &long), value("B", "s3cr3tP4ss")];
        let values = Values::new(&list);
        let names = |line: &str| {
            let found = values.find(line);
            found.iter().map(|v| v.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(names(&format!("x = '{long}' + 's3cr3tP4ss'")), ["A", "B"]);
        assert_eq!(names(&format!("\u{fc}x{long}y {long}")), ["A"]);
        assert_eq!(names("s3cr3tP4ss"), ["B"]);
        assert!(names("s3cr3tP4ssage and mys3cr3tP4ss").is_empty());
        assert!(names(&long[..39]).is_empty() && names("").is_empty());
    }

    #[test]
    fn where_env_files_are_looked_for() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for path in [
            ".env",
            ".env.example",
            "app/.env.local",
            "app/prod.env",
            "node_modules/x/.env",
            "other/.git/HEAD",
            "other/.env",
            "a/b/c/d/e/f/g/.env",
        ] {
            fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            fs::write(root.join(path), "A=b\n").unwrap();
        }
        std::os::unix::fs::symlink(root, root.join("app/loop")).unwrap();
        assert_eq!(files(root), [".env", "app/.env.local", "app/prod.env"]);
    }
}
