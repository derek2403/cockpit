//! Parts of a changed file. A block is a run of added and removed lines, as short as the diff
//! has it, and a file with only some of its blocks is put together from the lines of both versions.

use std::ops::Range;

use protocol::PickedFile;

use super::{
    diff,
    git::failure,
    snapshot::{Entry, Repo, Snapshot, digest},
    stale,
};
use crate::routes::{ApiFailure, bad_request};

#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    /// Of the change and of where it is in the last commit, so that it outlives changes elsewhere
    /// in the file.
    pub id: String,
    /// Lines of both versions, from 0.
    old: Range<usize>,
    new: Range<usize>,
    /// How many lines of the diff there are up to its end.
    pub end: usize,
}

/// The position from 0 and the number of lines of a part such as `-3,2`.
fn range(text: &str, sign: char) -> Option<(usize, usize)> {
    let mut numbers = text.strip_prefix(sign)?.split(',');
    let start: usize = numbers.next()?.parse().ok()?;
    let count = numbers.next().map_or(Some(1), |n| n.parse().ok())?;
    // Of no lines, git names the one before.
    Some((
        if count == 0 {
            start
        } else {
            start.checked_sub(1)?
        },
        count,
    ))
}

/// All blocks in the patch of one file. One that the end of the patch cuts off is left out.
pub fn blocks(patch: &[u8]) -> Vec<Block> {
    let mut found = Vec::new();
    let mut lines = patch.split_inclusive(|&b| b == b'\n').peekable();
    let mut end = 0;
    while let Some(line) = lines.next() {
        let head = line.starts_with(b"@@ ").then(|| {
            let head = String::from_utf8_lossy(line);
            let mut parts = head.split(' ').skip(1);
            Some((range(parts.next()?, '-')?, range(parts.next()?, '+')?))
        });
        let Some((old, new)) = head.flatten() else {
            continue;
        };
        let (mut old_at, mut new_at) = (old.0, new.0);
        let (old_end, new_end) = (old.0 + old.1, new.0 + new.1);
        let mut run: Option<(usize, usize, Vec<&[u8]>)> = None;
        let mut close = |run: &mut Option<(usize, usize, Vec<&[u8]>)>, old, new, end| {
            let Some((old_from, new_from, lines)) = run.take() else {
                return;
            };
            let place = old_from.to_string();
            let mut parts = vec![place.as_bytes()];
            parts.extend(lines);
            found.push(Block {
                id: digest(&parts)[..16].to_owned(),
                old: old_from..old,
                new: new_from..new,
                end,
            });
        };
        loop {
            let is_remark = lines.peek().is_some_and(|line| line.starts_with(b"\\"));
            if old_at == old_end && new_at == new_end && !is_remark {
                close(&mut run, old_at, new_at, end);
                break;
            }
            let Some(line) = lines.next().filter(|line| line.ends_with(b"\n")) else {
                break;
            };
            match line[0] {
                b' ' | b'\n' => {
                    close(&mut run, old_at, new_at, end);
                    old_at += 1;
                    new_at += 1;
                }
                sign @ (b'-' | b'+') => {
                    let run = run.get_or_insert((old_at, new_at, Vec::new()));
                    run.2.push(line);
                    old_at += usize::from(sign == b'-');
                    new_at += usize::from(sign == b'+');
                }
                b'\\' => {
                    if let Some(run) = &mut run {
                        run.2.push(line);
                    }
                }
                _ => break,
            }
            end += 1;
        }
    }
    found
}

/// The old version with those blocks of the new one that are `taken`.
fn assemble(
    old: &[u8],
    new: &[u8],
    blocks: &[Block],
    taken: impl Fn(&Block) -> bool,
) -> Option<Vec<u8>> {
    let old: Vec<&[u8]> = old.split_inclusive(|&b| b == b'\n').collect();
    let new: Vec<&[u8]> = new.split_inclusive(|&b| b == b'\n').collect();
    let mut out: Vec<&[u8]> = Vec::new();
    let (mut at, mut new_at) = (0, 0);
    for block in blocks {
        let before = old.get(at..block.old.start)?;
        // What the diff does not show is the same on both sides, or it is not of these two.
        if before != new.get(new_at..block.new.start)? {
            return None;
        }
        out.extend_from_slice(before);
        out.extend_from_slice(match taken(block) {
            true => new.get(block.new.clone())?,
            false => old.get(block.old.clone())?,
        });
        (at, new_at) = (block.old.end, block.new.end);
    }
    let rest = old.get(at..)?;
    if rest != new.get(new_at..)? {
        return None;
    }
    out.extend_from_slice(rest);
    Some(out.concat())
}

/// The blocks of an entry that the user has chosen, or `None` for all of it.
pub struct Choice<'a> {
    pub entry: &'a Entry,
    chosen: Option<Vec<Block>>,
    all: Vec<Block>,
}

impl Choice<'_> {
    pub fn is_whole(&self) -> bool {
        self.chosen.is_none()
    }

    /// The last commit's version with only the chosen blocks, or with all others.
    pub fn assemble(
        &self,
        old: &[u8],
        new: &[u8],
        keeps_chosen: bool,
    ) -> Result<Vec<u8>, ApiFailure> {
        let chosen = self.chosen.as_deref().unwrap_or(&self.all);
        let taken = |block: &Block| chosen.contains(block) == keeps_chosen;
        assemble(old, new, &self.all, taken).ok_or_else(stale)
    }
}

/// Finds what was picked. The snapshot must be as it was taken.
pub async fn choose<'a>(
    repo: &Repo,
    snapshot: &'a Snapshot,
    picked: &[PickedFile],
) -> Result<Vec<Choice<'a>>, ApiFailure> {
    let mut choices: Vec<Choice> = Vec::new();
    for file in picked {
        let entry = snapshot.find(&file.path, &file.fingerprint);
        let entry = entry.ok_or_else(stale)?;
        if choices.iter().any(|choice| choice.entry.path == entry.path) {
            return Err(bad_request("A file is chosen twice"));
        }
        let mut choice = Choice {
            entry,
            chosen: None,
            all: Vec::new(),
        };
        if let Some(ids) = &file.blocks {
            if ids.is_empty() {
                return Err(bad_request("No change is chosen"));
            }
            choice.all = blocks(&diff::patch(repo, snapshot, entry).await?);
            let of = |id: &String| choice.all.iter().find(|block| block.id == *id).cloned();
            let chosen: Vec<Block> = ids
                .iter()
                .map(of)
                .collect::<Option<_>>()
                .ok_or_else(stale)?;
            // Then there is nothing to put together, and what is no line goes along.
            let is_all = choice.all.iter().all(|block| chosen.contains(block));
            choice.chosen = (!is_all).then_some(chosen);
        }
        choices.push(choice);
    }
    Ok(choices)
}

/// Mode and object of a file in an index.
pub async fn staged(
    repo: &Repo,
    index: &std::path::Path,
    path: &[u8],
) -> Result<(String, String), ApiFailure> {
    let args = ["ls-files", "--stage", "-z", "--"].map(std::ffi::OsStr::new);
    let args = args.into_iter().chain([super::os(path)]);
    let out = repo.git.read(Some(index), args, Vec::new()).await?;
    let line = String::from_utf8_lossy(&out);
    let mut fields = line.split([' ', '\t']);
    match (fields.next(), fields.next()) {
        (Some(mode), Some(object)) if !object.is_empty() => Ok((mode.into(), object.into())),
        _ => Err(failure("git answered in an unknown way")),
    }
}

pub async fn read(repo: &Repo, object: &str) -> Result<Vec<u8>, ApiFailure> {
    repo.git
        .read(None, ["cat-file", "blob", object], Vec::new())
        .await
}

pub async fn write(repo: &Repo, content: Vec<u8>) -> Result<String, ApiFailure> {
    let args = ["hash-object", "-w", "--stdin"];
    let id = repo.git.read(None, args, content).await?;
    Ok(String::from_utf8_lossy(&id).trim().to_owned())
}

/// Replaces the partly chosen files in the snapshot's index, where they are staged as a whole.
pub async fn narrow(
    repo: &Repo,
    snapshot: &Snapshot,
    choices: &[Choice<'_>],
) -> Result<(), ApiFailure> {
    let index = snapshot.index();
    for choice in choices.iter().filter(|choice| !choice.is_whole()) {
        let entry = choice.entry;
        let (mode, new) = staged(repo, &index, &entry.path).await?;
        let (_, old) = entry.base().ok_or_else(stale)?;
        let (old, new) = (read(repo, old).await?, read(repo, &new).await?);
        let object = write(repo, choice.assemble(&old, &new, true)?).await?;
        let line = [format!("{mode} {object}\t").as_bytes(), &entry.path, b"\0"].concat();
        let args = ["update-index", "-z", "--index-info"];
        repo.git.read(Some(&index), args, line).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATCH: &str = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,3 +1,4 @@\n+0\n 1\n-2\n+two\n 3\n\
                         @@ -9,2 +10 @@ x\n 9\n-10\n\\ No newline at end of file\n";
    const OLD: &[u8] = b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10";
    const NEW: &[u8] = b"0\n1\ntwo\n3\n4\n5\n6\n7\n8\n9\n";

    #[test]
    fn puts_versions_together() {
        let blocks = blocks(PATCH.as_bytes());
        assert_eq!(blocks.len(), 3);
        assert_eq!((&blocks[0].old, &blocks[0].new), (&(0..0), &(0..1)));
        assert_eq!((&blocks[2].old, &blocks[2].new), (&(9..10), &(10..10)));
        let with = |ids: &[usize]| {
            let taken = |block: &Block| ids.iter().any(|&id| blocks[id] == *block);
            String::from_utf8(assemble(OLD, NEW, &blocks, taken).unwrap()).unwrap()
        };
        assert_eq!(with(&[]).as_bytes(), OLD);
        assert_eq!(with(&[0, 1, 2]).as_bytes(), NEW);
        assert_eq!(with(&[1]), "1\ntwo\n3\n4\n5\n6\n7\n8\n9\n10");
        assert_eq!(with(&[0, 2]), "0\n1\n2\n3\n4\n5\n6\n7\n8\n9\n");
        assert_eq!(assemble(OLD, b"other", &blocks, |_| true), None);
    }

    #[test]
    fn what_is_cut_off_is_left_out() {
        let whole = blocks(PATCH.as_bytes());
        let at = PATCH.find("+two").unwrap();
        assert_eq!(blocks(&PATCH.as_bytes()[..at + 2]), whole[..1]);
        let lines = |n: usize| whole.iter().filter(|block| block.end <= n).count();
        assert_eq!((lines(0), lines(1), lines(4), lines(8)), (0, 1, 2, 3));
    }

    #[test]
    fn ids_outlive_changes_elsewhere() {
        let moved = PATCH.replace("-1,3 +1,4", "-1,3 +5,4");
        assert_eq!(
            blocks(moved.as_bytes())[1].id,
            blocks(PATCH.as_bytes())[1].id
        );
        let other = PATCH.replace("+two", "+2.0");
        assert_ne!(
            blocks(other.as_bytes())[1].id,
            blocks(PATCH.as_bytes())[1].id
        );
    }
}
