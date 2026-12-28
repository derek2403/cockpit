//! The diff of one file, cut to what a tablet can show.

use std::{ffi::OsStr, path::Path};

use protocol::{DiffHunk, FileDiff};

use super::{
    git::failure,
    os, parts,
    snapshot::{DIFF, Entry, Repo, Snapshot},
};
use crate::routes::ApiFailure;

const MAX_BYTES: usize = 1 << 20;
const MAX_LINES: usize = 3000;
/// Longer lines are in minified files, which nobody reads.
const MAX_LINE: usize = 1000;

/// Of a changed file.
pub async fn of_entry(
    repo: &Repo,
    snapshot: &Snapshot,
    entry: &Entry,
) -> Result<FileDiff, ApiFailure> {
    let mut diff = read(repo, Some(&snapshot.index()), &[], &paths_of(entry)).await?;
    // A link or a submodule has lines only in the diff.
    if !entry.is_plain || entry.file.blocked.is_some() {
        diff.blocks.clear();
    }
    Ok(diff)
}

fn paths_of(entry: &Entry) -> Vec<&OsStr> {
    let paths = entry.from.iter().chain([&entry.path]);
    paths.map(|path| os(path)).collect()
}

/// The same as git prints it, all of it.
pub async fn patch(repo: &Repo, snapshot: &Snapshot, entry: &Entry) -> Result<Vec<u8>, ApiFailure> {
    if !entry.is_plain {
        return Err(failure(format!(
            "{} can only be taken as a whole",
            entry.file.path
        )));
    }
    let args = args(&[], &paths_of(entry)).into_iter().map(OsStr::to_owned);
    let index = snapshot.index();
    repo.git.read(Some(&index), args, Vec::new()).await
}

fn args<'a>(commits: &'a [&'a str], paths: &[&'a OsStr]) -> Vec<&'a OsStr> {
    let mut args: Vec<&OsStr> = DIFF.iter().map(OsStr::new).collect();
    args.extend(["--patch", "--unified=3"].map(OsStr::new));
    args.extend(commits.iter().map(OsStr::new));
    args.push(OsStr::new("--"));
    args.extend(paths);
    args
}

/// Between two commits, or from an index to the files on the disk.
pub async fn read(
    repo: &Repo,
    index: Option<&Path>,
    commits: &[&str],
    paths: &[&OsStr],
) -> Result<FileDiff, ApiFailure> {
    let args = args(commits, paths);
    let ran = repo.git.read_some(index, args, MAX_BYTES).await?;
    if !ran.cut && !ran.is_ok() {
        return Err(failure(ran.words()));
    }
    let mut diff = parse(&ran.out);
    diff.cut |= ran.cut;
    if index.is_some() {
        let blocks = parts::blocks(&ran.out).into_iter();
        // Only what is seen to its end can be chosen.
        let seen = blocks.take_while(|block| block.end <= MAX_LINES);
        diff.blocks = seen.map(|block| block.id).collect();
    }
    Ok(diff)
}

fn parse(patch: &[u8]) -> FileDiff {
    let mut diff = FileDiff::default();
    let mut in_hunk = false;
    let mut count = 0;
    let patch = patch.strip_suffix(b"\n").unwrap_or(patch);
    for line in patch.split(|&b| b == b'\n') {
        match line.first() {
            Some(b'@') => {
                in_hunk = true;
                let line = String::from_utf8_lossy(line);
                let start = |sign: char| {
                    let range = line.split(' ').find_map(|part| part.strip_prefix(sign))?;
                    range.split(',').next()?.parse().ok()
                };
                diff.hunks.push(DiffHunk {
                    old_start: start('-').unwrap_or(0),
                    new_start: start('+').unwrap_or(0),
                    lines: Vec::new(),
                });
            }
            Some(b'+' | b'-' | b' ' | b'\\') if in_hunk => {
                if count == MAX_LINES {
                    diff.cut = true;
                    break;
                }
                count += 1;
                let line = String::from_utf8_lossy(line);
                let text = match line.char_indices().nth(MAX_LINE) {
                    Some((end, _)) => {
                        diff.cut = true;
                        format!("{}\u{2026}", &line[..end])
                    }
                    None => line.into_owned(),
                };
                if let Some(hunk) = diff.hunks.last_mut() {
                    hunk.lines.push(text);
                }
            }
            // The head of a file. A file that became a link has two of them.
            _ => {
                in_hunk = false;
                diff.binary |= line.starts_with(b"Binary files ");
            }
        }
    }
    diff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches() {
        let patch = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -3,2 +4,3 @@ fn x\n a\n--- b\n+++ c\n\
                     +d\n\\ No newline at end of file\ndiff --git a/x b/x\n--- a/x\n@@ -1 +0,0 @@\n-y\n";
        let diff = parse(patch.as_bytes());
        assert_eq!(diff.hunks.len(), 2);
        let first = &diff.hunks[0];
        assert_eq!((first.old_start, first.new_start), (3, 4));
        assert_eq!(first.lines[1..3], ["--- b", "+++ c"]);
        assert_eq!(diff.hunks[1].lines, ["-y"]);
        assert!(!diff.cut && !diff.binary);

        assert!(parse(b"diff --git a/x b/x\nBinary files a/x and b/x differ\n").binary);
        let long = format!("@@ -0,0 +1 @@\n+{}\n", "\u{e9}".repeat(2 * MAX_LINE));
        assert!(parse(long.as_bytes()).cut);
        let many = format!("@@ -0,0 +1 @@\n{}", "+x\n".repeat(MAX_LINES + 1));
        let many = parse(many.as_bytes());
        assert!(many.cut && many.hunks[0].lines.len() == MAX_LINES);
    }
}
