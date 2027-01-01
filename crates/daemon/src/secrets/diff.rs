//! Reads what git says a commit would add: the changed files, and the new lines of each.

use std::collections::HashMap;

/// For `git diff --cached` and the like, after the options that say what to compare. The
/// prefixes are given, as the user's settings may leave them out.
pub const ARGS: [&str; 15] = [
    "--raw",
    "-z",
    "--patch",
    "--unified=0",
    // The user's settings may ask for lines between two changes.
    "--inter-hunk-context=0",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--find-renames",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "--ignore-submodules=dirty",
    "--submodule=short",
    // Not what goes away.
    "--diff-filter=d",
    "--no-relative",
];
/// A file above this is binary to git, which then does not compare it line by line.
pub const BIG_FILE: &str = "core.bigFileThreshold=4m";
/// How much of git's output is read. What comes after it is not looked at.
pub const MAX_OUTPUT: usize = 16 << 20;
/// New lines of one file. One with more is left out.
const MAX_FILE: usize = 1 << 20;

/// By path, as there may be very many.
fn by_path(sections: Vec<File>) -> HashMap<String, File> {
    let mut all: HashMap<String, File> = HashMap::with_capacity(sections.len());
    for mut part in sections {
        // A file that became a link, or the other way round, has two parts.
        if let Some(file) = all.get_mut(&part.path) {
            file.skipped |= part.skipped;
            file.lines.append(&mut part.lines);
        } else {
            all.insert(part.path.clone(), part);
        }
    }
    all
}

/// What a commit would change, without what it removes.
#[derive(Debug, Default, PartialEq)]
pub struct Staged {
    pub files: Vec<File>,
    /// The output ended before the change did.
    pub cut: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct File {
    /// From the top of the repository.
    pub path: String,
    /// It gets this name with the commit, and was not there before.
    pub is_new: bool,
    /// Binary, or too large: its lines are not here.
    pub skipped: bool,
    /// The number in the new version, and the text.
    pub lines: Vec<(u32, String)>,
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A name as git writes it into a diff: as it is, or in quotes with `\t`, `\"` and `\303`.
fn unquoted(name: &[u8]) -> Vec<u8> {
    let Some(inner) = name
        .strip_prefix(b"\"")
        .and_then(|rest| rest.strip_suffix(b"\""))
    else {
        return name.to_vec();
    };
    let mut out = Vec::with_capacity(inner.len());
    let mut bytes = inner.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        match bytes.next() {
            Some(b'a') => out.push(7),
            Some(b'b') => out.push(8),
            Some(b't') => out.push(b'\t'),
            Some(b'n') => out.push(b'\n'),
            Some(b'v') => out.push(11),
            Some(b'f') => out.push(12),
            Some(b'r') => out.push(b'\r'),
            Some(first @ b'0'..=b'3') => {
                let mut value = u32::from(first - b'0');
                for _ in 0..2 {
                    if let Some(digit) = bytes.next_if(|b| (b'0'..=b'7').contains(b)) {
                        value = value * 8 + u32::from(digit - b'0');
                    }
                }
                out.push(value as u8);
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// The path in a line such as `+++ b/src/a.rs`, which ends with a tab if it has a space.
fn new_path(rest: &[u8]) -> Option<String> {
    let rest = rest.strip_suffix(b"\t").unwrap_or(rest);
    let name = unquoted(rest);
    name.strip_prefix(b"b/").map(text)
}

/// The path in `diff --git a/x b/x` of a file that kept its name: both halves are the same.
fn same_path(rest: &[u8]) -> Option<String> {
    if rest.starts_with(b"\"") {
        // Both are in quotes then, and a quote inside has a backslash before it.
        let mut end = 1;
        while end < rest.len() && rest[end] != b'"' {
            end += if rest[end] == b'\\' { 2 } else { 1 };
        }
        let name = unquoted(rest.get(..=end)?);
        return name.strip_prefix(b"a/").map(text);
    }
    let length = rest.len().checked_sub(5)? / 2;
    let (old, new) = (rest.get(2..2 + length)?, rest.get(5 + length..)?);
    (rest.starts_with(b"a/") && old == new).then(|| text(old))
}

/// `-3,2` or `+7` at the head of a hunk: where it begins, and how many lines it has.
fn range(part: &[u8], sign: u8) -> Option<(u32, u32)> {
    let part = std::str::from_utf8(part.strip_prefix(&[sign])?).ok()?;
    let mut numbers = part.split(',');
    let start = numbers.next()?.parse().ok()?;
    let count = numbers.next().map_or(Some(1), |n| n.parse().ok())?;
    Some((start, count))
}

type Lines<'a> = std::iter::Peekable<std::slice::Split<'a, u8, fn(&u8) -> bool>>;

/// One file's part of the patch, from after `diff --git ` to the next one.
fn section(lines: &mut Lines, head: &[u8]) -> File {
    let mut file = File {
        path: same_path(head).unwrap_or_default(),
        ..File::default()
    };
    let mut size = 0;
    while let Some(line) = lines.next_if(|line| !line.starts_with(b"diff --git ")) {
        if let Some(rest) = line.strip_prefix(b"+++ ") {
            if let Some(path) = new_path(rest) {
                file.path = path;
            }
        } else if let Some(rest) = line
            .strip_prefix(b"rename to ")
            .or_else(|| line.strip_prefix(b"copy to "))
        {
            file.path = text(&unquoted(rest));
        } else if line.starts_with(b"Binary files ") || line.starts_with(b"GIT binary patch") {
            file.skipped = true;
        }
        let Some(head) = line.strip_prefix(b"@@ ") else {
            continue;
        };
        let mut parts = head.split(|&b| b == b' ');
        let (Some(old), Some(new)) = (
            parts.next().and_then(|part| range(part, b'-')),
            parts.next().and_then(|part| range(part, b'+')),
        ) else {
            continue;
        };
        // Counted, so that a new line which reads like a header is taken for what it is.
        let (mut removed, mut added, mut number) = (old.1, new.1, new.0);
        while removed + added > 0 {
            let Some(line) = lines.next() else {
                break;
            };
            match line.first() {
                Some(b'-') => removed = removed.saturating_sub(1),
                Some(b'+') => {
                    added = added.saturating_sub(1);
                    size += line.len();
                    if size <= MAX_FILE {
                        file.lines.push((number, text(&line[1..])));
                    }
                    number += 1;
                }
                // "\ No newline at end of file"
                Some(b'\\') => {}
                _ => break,
            }
        }
    }
    if size > MAX_FILE {
        file.skipped = true;
        file.lines = Vec::new();
    }
    file
}

/// Reads the output of `git diff` with [`ARGS`]: the list of files, each ended by a zero byte,
/// then the patch. `cut` says that the output is not all there.
pub fn parse(output: &[u8], cut: bool) -> Staged {
    let mut rest = output;
    let mut listed = Vec::new();
    while let Some(record) = rest.strip_prefix(b":") {
        let mut fields = record.splitn(3, |&b| b == 0);
        let (Some(meta), Some(first), Some(after)) = (fields.next(), fields.next(), fields.next())
        else {
            break;
        };
        rest = after;
        let meta = text(meta);
        let mut words = meta.split(' ');
        let (new_mode, status) = (words.nth(1).unwrap_or_default(), words.nth(2));
        let mut path = first;
        // A file with a new name has the old one first.
        if status.is_some_and(|status| status.starts_with(['R', 'C'])) {
            let Some(at) = rest.iter().position(|&b| b == 0) else {
                break;
            };
            (path, rest) = (&rest[..at], &rest[at + 1..]);
        }
        // Of another repository there is only its commit, and of a file that goes nothing.
        let is_gone = status.is_some_and(|status| status.starts_with('D'));
        if new_mode != "160000" && !is_gone {
            let is_new = status.is_some_and(|status| status.starts_with(['A', 'R', 'C']));
            listed.push((text(path), is_new));
        }
    }
    let rest = rest.strip_prefix(b"\0").unwrap_or(rest);

    let is_end: fn(&u8) -> bool = |&b| b == b'\n';
    let mut lines = rest.split(is_end).peekable();
    let mut sections: Vec<File> = Vec::new();
    while let Some(line) = lines.next() {
        if let Some(head) = line.strip_prefix(b"diff --git ") {
            sections.push(section(&mut lines, head));
        }
    }
    // The last one may lack its end.
    if cut {
        sections.pop();
    }
    let mut sections = by_path(sections);
    let files = listed.into_iter().map(|(path, is_new)| {
        let part = sections.remove(&path);
        let skipped = part.as_ref().map_or(cut, |part| part.skipped);
        let lines = part.map(|part| part.lines).unwrap_or_default();
        File {
            path,
            is_new,
            skipped,
            lines: if skipped { Vec::new() } else { lines },
        }
    });
    Staged {
        files: files.collect(),
        cut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(file: &File) -> Vec<(u32, &str)> {
        let lines = file.lines.iter();
        lines
            .map(|(number, text)| (*number, text.as_str()))
            .collect()
    }

    #[test]
    fn files_and_their_new_lines() {
        let output = b":100644 100644 aaa bbb M\0src/a.rs\0:000000 100644 000 ccc A\0new file.txt\0\
            :100644 100644 ddd ddd R090\0old.md\0docs/new.md\0:100644 000000 eee 000 D\0gone\0\
            :000000 160000 000 fff A\0module\0\0\
            diff --git a/src/a.rs b/src/a.rs\nindex aaa..bbb 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n\
            @@ -3 +3,2 @@ fn main() {\n-old\n+new\n+++ b/not a header\n@@ -9,0 +11 @@\n+last\n\
            \\ No newline at end of file\n\
            diff --git a/new file.txt b/new file.txt\nnew file mode 100644\nindex 000..ccc\n\
            --- /dev/null\n+++ b/new file.txt\t\n@@ -0,0 +1 @@\n+hello\n\
            diff --git a/old.md b/docs/new.md\nsimilarity index 90%\nrename from old.md\n\
            rename to docs/new.md\n--- a/old.md\n+++ b/docs/new.md\n@@ -2 +2 @@\n-x\n+y\n\
            diff --git a/module b/module\nnew file mode 160000\n--- /dev/null\n+++ b/module\n\
            @@ -0,0 +1 @@\n+Subproject commit fff\n";
        let staged = parse(output, false);
        let paths: Vec<&str> = staged.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["src/a.rs", "new file.txt", "docs/new.md"]);
        assert_eq!(
            lines(&staged.files[0]),
            [(3, "new"), (4, "++ b/not a header"), (11, "last")]
        );
        assert_eq!(lines(&staged.files[1]), [(1, "hello")]);
        assert_eq!(lines(&staged.files[2]), [(2, "y")]);
        assert!(!staged.cut && staged.files.iter().all(|file| !file.skipped));
        let new: Vec<bool> = staged.files.iter().map(|file| file.is_new).collect();
        assert_eq!(new, [false, true, true]);
    }

    #[test]
    fn unusual_names() {
        let output = b":000000 100644 000 aaa A\0tab\there \"q\" \xc3\xbc\0\0\
            diff --git \"a/tab\\there \\\"q\\\" \\303\\274\" \"b/tab\\there \\\"q\\\" \\303\\274\"\n\
            new file mode 100644\n--- /dev/null\n+++ \"b/tab\\there \\\"q\\\" \\303\\274\"\n\
            @@ -0,0 +1 @@\n+x\n";
        let staged = parse(output, false);
        assert_eq!(staged.files[0].path, "tab\there \"q\" \u{fc}");
        assert_eq!(lines(&staged.files[0]), [(1, "x")]);
    }

    #[test]
    fn binary_and_large_files_are_left_out() {
        let long = "y".repeat(MAX_FILE / 2);
        let output = format!(
            ":000000 100644 000 aaa A\0a b.png\0:000000 100644 000 bbb A\0\"q\".bin\0\
             :000000 100644 000 ccc A\0big.txt\0:000000 100644 000 ddd A\0empty\0\0\
             diff --git a/a b.png b/a b.png\nnew file mode 100644\nindex 000..aaa\n\
             Binary files /dev/null and b/a b.png differ\n\
             diff --git \"a/\\\"q\\\".bin\" \"b/\\\"q\\\".bin\"\nnew file mode 100644\n\
             GIT binary patch\nliteral 3\n\
             diff --git a/big.txt b/big.txt\n--- /dev/null\n+++ b/big.txt\n@@ -0,0 +1,3 @@\n\
             +{long}\n+{long}\n+{long}\n\
             diff --git a/empty b/empty\nnew file mode 100644\nindex 000..ddd\n"
        );
        let staged = parse(output.as_bytes(), false);
        let skipped: Vec<(&str, bool)> = staged
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.skipped))
            .collect();
        assert_eq!(
            skipped,
            [
                ("a b.png", true),
                ("\"q\".bin", true),
                ("big.txt", true),
                ("empty", false)
            ]
        );
        assert!(staged.files.iter().all(|file| file.lines.is_empty()));
    }

    #[test]
    fn what_is_cut_off_is_said() {
        let output = b":000000 100644 000 aaa A\0a\0:000000 100644 000 bbb A\0b\0\
            :000000 100644 000 ccc A\0c\0\0\
            diff --git a/a b/a\n--- /dev/null\n+++ b/a\n@@ -0,0 +1 @@\n+one\n\
            diff --git a/b b/b\n--- /dev/null\n+++ b/b\n@@ -0,0 +1,2 @@\n+two\n";
        let staged = parse(output, true);
        assert!(staged.cut);
        assert_eq!(lines(&staged.files[0]), [(1, "one")]);
        assert!(!staged.files[0].skipped);
        // Not all of `b` came, and nothing of `c`.
        assert!(staged.files[1].skipped && staged.files[1].lines.is_empty());
        assert!(staged.files[2].skipped);
        // A list that is cut off itself names no file that is not whole.
        assert!(parse(b":000000 100644 000 aaa A\0a\0:0000", true).cut);
    }

    #[test]
    fn very_many_files() {
        let (mut list, mut patch) = (String::new(), String::new());
        for n in 0..40_000 {
            list += &format!(":000000 100644 000 aaa A\0src/{n:06}.ts\0");
            patch += &format!(
                "diff --git a/src/{n:06}.ts b/src/{n:06}.ts\n--- /dev/null\n\
                 +++ b/src/{n:06}.ts\n@@ -0,0 +1 @@\n+x\n"
            );
        }
        let begin = std::time::Instant::now();
        let staged = parse(format!("{list}\0{patch}").as_bytes(), false);
        assert!(staged.files.iter().all(|file| file.lines.len() == 1));
        // Compared with each other they would take far longer.
        assert!(begin.elapsed().as_secs() < 10);
    }
}
