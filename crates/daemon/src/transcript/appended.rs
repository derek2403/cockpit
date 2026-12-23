//! Follows a file that only grows, reading each part of it once.

use std::{
    collections::HashMap,
    fs::File,
    io,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use super::lines::{self, LineClass};
use crate::state::lock;

/// Bytes before the scanned offset that must be unchanged for a file to count as appended.
const TAIL: u64 = 64;

/// A file, and what its lines so far add up to.
#[derive(Default)]
pub struct Appended<S> {
    inode: u64,
    modified: Option<SystemTime>,
    size: u64,
    offset: u64,
    tail: Vec<u8>,
    pub state: S,
}

impl<S: Default> Appended<S> {
    /// Passes on the lines that are new since the last call; the state starts afresh if the
    /// file was replaced.
    pub fn update(
        &mut self,
        path: &Path,
        wanted: impl Fn(LineClass) -> bool,
        on_line: impl Fn(&mut S, &[u8]),
    ) -> io::Result<()> {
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
        self.offset = lines::for_each(&file, self.offset, size, wanted, |line| {
            on_line(&mut self.state, line);
            true
        })?;
        self.tail = read_tail(&file, self.offset)?;
        self.size = size;
        self.modified = Some(modified);
        Ok(())
    }

    fn is_continued_by(&self, file: &File, inode: u64, size: u64) -> io::Result<bool> {
        if self.inode != inode || size <= self.size || self.offset < self.tail.len() as u64 {
            return Ok(false);
        }
        Ok(read_tail(file, self.offset)? == self.tail)
    }
}

fn read_tail(file: &File, offset: u64) -> io::Result<Vec<u8>> {
    let len = offset.min(TAIL);
    let mut tail = vec![0; len as usize];
    file.read_exact_at(&mut tail, offset - len)?;
    Ok(tail)
}

/// Files by path, each with a lock of its own.
#[derive(Default)]
pub struct Files<S>(Mutex<HashMap<PathBuf, Arc<Mutex<Appended<S>>>>>);

impl<S: Default> Files<S> {
    pub fn get(&self, path: &Path) -> Arc<Mutex<Appended<S>>> {
        Arc::clone(lock(&self.0).entry(path.to_path_buf()).or_default())
    }

    /// Forgets files that are gone.
    pub fn prune(&self) {
        lock(&self.0).retain(|path, _| path.exists());
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        lock(&self.0).is_empty()
    }
}
