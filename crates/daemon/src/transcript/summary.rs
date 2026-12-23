//! Session list entries, kept current by reading only what was appended.

use std::{
    collections::HashMap,
    fs::File,
    io,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use serde::Deserialize;

use super::{
    lines::{self, LineClass},
    record::{Record, human_prompt},
};
use crate::state::lock;

const TITLE_CHARS: usize = 120;
/// Bytes before the scanned offset that must be unchanged for a file to count as appended.
const TAIL: u64 = 64;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub title: Option<String>,
    pub message_count: u32,
}

#[derive(Default)]
struct Scan {
    inode: u64,
    modified: Option<SystemTime>,
    size: u64,
    offset: u64,
    tail: Vec<u8>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    first_prompt: Option<String>,
    message_count: u32,
}

impl Scan {
    fn is_continued_by(&self, file: &File, inode: u64, size: u64) -> io::Result<bool> {
        if self.inode != inode || size <= self.size || self.offset < self.tail.len() as u64 {
            return Ok(false);
        }
        Ok(read_tail(file, self.offset)? == self.tail)
    }

    fn update(&mut self, path: &Path) -> io::Result<()> {
        let file = File::open(path)?;
        let meta = file.metadata()?;
        let (inode, size, modified) = (meta.ino(), meta.len(), meta.modified()?);
        if self.inode == inode && self.size == size && self.modified == Some(modified) {
            return Ok(());
        }
        if !self.is_continued_by(&file, inode, size)? {
            *self = Self {
                inode,
                ..Self::default()
            };
        }
        self.offset = lines::for_each(
            &file,
            self.offset,
            size,
            |class| class == LineClass::Candidate,
            |line| {
                if let Ok(record) = serde_json::from_slice(line) {
                    self.add(record);
                }
                true
            },
        )?;
        self.tail = read_tail(&file, self.offset)?;
        self.size = size;
        self.modified = Some(modified);
        Ok(())
    }

    fn add(&mut self, record: Record) {
        match record.kind.as_str() {
            "ai-title" => self.ai_title = record.ai_title.or(self.ai_title.take()),
            "custom-title" => self.custom_title = record.custom_title,
            "assistant" if record.is_visible() && record.has_assistant_text() => {
                self.message_count += 1;
            }
            "user" => {
                if let Some(prompt) = human_prompt(record) {
                    self.message_count += 1;
                    if self.first_prompt.is_none() {
                        self.first_prompt = title_from_prompt(&prompt);
                    }
                }
            }
            _ => {}
        }
    }

    fn summary(&self) -> Summary {
        let title = [&self.custom_title, &self.ai_title, &self.first_prompt]
            .into_iter()
            .flatten()
            .find_map(|t| title_from_prompt(t));
        Summary {
            title,
            message_count: self.message_count,
        }
    }
}

fn read_tail(file: &File, offset: u64) -> io::Result<Vec<u8>> {
    let len = offset.min(TAIL);
    let mut tail = vec![0; len as usize];
    file.read_exact_at(&mut tail, offset - len)?;
    Ok(tail)
}

/// The first non-blank line, shortened.
pub fn title_from_prompt(prompt: &str) -> Option<String> {
    let line = prompt.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut title: String = line.chars().take(TITLE_CHARS).collect();
    if title.len() < line.len() {
        title.push('…');
    }
    Some(title)
}

#[derive(Default)]
pub struct TranscriptCache {
    scans: Mutex<HashMap<PathBuf, Arc<Mutex<Scan>>>>,
    /// Inode and first working directory; the latter never changes once written.
    origins: Mutex<HashMap<PathBuf, (u64, PathBuf)>>,
}

impl TranscriptCache {
    /// Blocking; reads only what is new since the last call.
    pub fn summary(&self, path: &Path) -> io::Result<Summary> {
        let scan = Arc::clone(lock(&self.scans).entry(path.to_path_buf()).or_default());
        let mut scan = lock(&scan);
        scan.update(path)?;
        Ok(scan.summary())
    }

    /// Whether the session in `path` was started in `folder`. True if it does not say.
    pub fn began_in(&self, path: &Path, inode: u64, folder: &Path) -> bool {
        let known = lock(&self.origins)
            .get(path)
            .filter(|(cached, _)| *cached == inode)
            .map(|(_, cwd)| cwd.clone());
        let cwd = match known {
            Some(cwd) => cwd,
            None => {
                let Some(cwd) = first_cwd(path) else {
                    return true;
                };
                // Resolved once, for sessions started through a symlink.
                let cwd = cwd.canonicalize().unwrap_or(cwd);
                lock(&self.origins).insert(path.to_path_buf(), (inode, cwd.clone()));
                cwd
            }
        };
        cwd == folder
    }

    /// Forgets files that are gone.
    pub fn prune(&self) {
        lock(&self.scans).retain(|path, _| path.exists());
        lock(&self.origins).retain(|path, _| path.exists());
    }
}

fn first_cwd(path: &Path) -> Option<PathBuf> {
    #[derive(Deserialize)]
    struct Origin {
        cwd: Option<PathBuf>,
    }
    let file = File::open(path).ok()?;
    let end = file.metadata().ok()?.len();
    let mut found = None;
    lines::for_each(
        &file,
        0,
        end,
        |class| class != LineClass::Bookkeeping,
        |line| {
            found = serde_json::from_slice::<Origin>(line)
                .ok()
                .and_then(|o| o.cwd);
            found.is_none()
        },
    )
    .ok()?;
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::{fs, io::Write};

    fn append(path: &Path, text: &str) {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    fn line(v: Value) -> String {
        format!("{v}\n")
    }

    fn user(text: &str) -> String {
        line(json!({"type":"user","message":{"content":text},"cwd":"/x"}))
    }

    #[test]
    fn follows_appends_and_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let cache = TranscriptCache::default();
        let expect = |title: &str, count| {
            let got = cache.summary(&path).unwrap();
            assert_eq!(
                got,
                Summary {
                    title: Some(title.into()),
                    message_count: count
                }
            );
        };
        append(&path, &user("\nfirst prompt\nmore"));
        append(
            &path,
            &line(json!({"type":"assistant","message":{"content":[{"type":"text","text":"a"}]}})),
        );
        append(
            &path,
            &line(json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t"}]}})),
        );
        expect("first prompt", 2);

        let title = line(json!({"type":"ai-title","aiTitle":"Named"}));
        let (head, tail) = title.split_at(12);
        append(&path, head);
        expect("first prompt", 2);
        append(&path, tail);
        expect("Named", 2);
        append(&path, &user("second"));
        expect("Named", 3);
        append(
            &path,
            &line(json!({"type":"custom-title","customTitle":"Mine"})),
        );
        expect("Mine", 3);

        fs::write(&path, user("short")).unwrap();
        expect("short", 1);
        let longer = user("rewritten in place with something longer");
        fs::write(&path, &longer).unwrap();
        expect("rewritten in place with something longer", 1);
        let other = dir.path().join("other");
        fs::write(&other, user("x").repeat(100)).unwrap();
        fs::rename(&other, &path).unwrap();
        expect("x", 100);

        fs::remove_file(&path).unwrap();
        cache.prune();
        assert!(lock(&cache.scans).is_empty());
    }

    #[test]
    fn colliding_directories_are_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        append(&path, &line(json!({"type":"mode"})));
        let cache = TranscriptCache::default();
        assert!(cache.began_in(&path, 1, Path::new("/a")));
        append(&path, &user("x"));
        assert!(cache.began_in(&path, 1, Path::new("/x")));
        assert!(!cache.began_in(&path, 1, Path::new("/a")));
    }
}
