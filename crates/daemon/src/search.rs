//! Text in the files of a project, found with the parts that ripgrep is made of. Nothing is
//! run, no symlink is followed, and files that may hold keys are only counted.

use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path as UrlPath, State, rejection::JsonRejection},
    routing::post,
};
use grep_matcher::LineTerminator;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkFinish, SinkMatch};
use ignore::{
    WalkBuilder, WalkState,
    overrides::{Override, OverrideBuilder},
};
use protocol::{FileHits, LineHit, TextHits, TextQuery};
use tokio::sync::Semaphore;

use crate::{
    changes::is_secret,
    files::{Id, closed_files, id_of},
    routes::{ApiFailure, Reply, bad_request, blocking, resolve},
    state::{Shared, lock},
};

const MAX_BODY: usize = 16 << 10;
const MAX_TEXT: usize = 500;
const MAX_WITHIN: usize = 500;
const MAX_LINES: u32 = 1_000;
/// So that one log does not take the place of all other files.
const MAX_LINES_OF_FILE: usize = 200;
const MAX_MARKS: usize = 20;
/// Larger ones are data.
const MAX_FILE: u64 = 1 << 20;
/// Longer ones are minified, or data. In bytes.
const MAX_LINE: usize = 2_000;
/// Shown of a line, and of that before the first match. In characters.
const EXCERPT: usize = 240;
const BEFORE: usize = 40;
const TIME_LIMIT: Duration = Duration::from_secs(4);
const THREADS: usize = 4;
const REGEX_SIZE: usize = 4 << 20;
/// One that was left stops at once and makes room for the next.
static SLOTS: Semaphore = Semaphore::const_new(2);

pub fn router() -> Router<Shared> {
    let limit = DefaultBodyLimit::max(MAX_BODY);
    Router::new().route("/api/folders/{name}/search", post(find).layer(limit))
}

/// Ends the search when the request is dropped, which is when the client has gone.
struct Leave(Arc<AtomicBool>);

impl Drop for Leave {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

/// `POST /api/folders/{name}/search`
async fn find(
    State(state): State<Shared>,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<TextQuery>, JsonRejection>,
) -> Reply<TextHits> {
    let Json(query) = body.map_err(|e| ApiFailure(e.status(), e.body_text()))?;
    let root = resolve(&state, &name).await?;
    let left = Leave(Arc::default());
    let stop = Arc::clone(&left.0);
    let slot = SLOTS.acquire().await;
    let found = blocking(move || {
        let _slot = slot;
        let closed = closed_files(&state);
        search(&root, &query, closed, &stop, Instant::now() + TIME_LIMIT)
    });
    let found = found.await?;
    drop(left);
    found.map(Json)
}

fn matcher(query: &TextQuery) -> Result<RegexMatcher, ApiFailure> {
    if query.text.len() > MAX_TEXT || query.within.len() > MAX_WITHIN {
        return Err(bad_request("This is too long to search for"));
    }
    if query.text.contains(['\n', '\r']) {
        return Err(bad_request("Only text within one line can be found"));
    }
    RegexMatcherBuilder::new()
        .case_insensitive(!query.match_case)
        .word(query.whole_word)
        .fixed_strings(!query.regex)
        .multi_line(true)
        // The end of a line is before a carriage return as well, as in files from Windows.
        .crlf(true)
        .size_limit(REGEX_SIZE)
        .dfa_size_limit(REGEX_SIZE)
        .build(&query.text)
        .map_err(|e| bad_request(&explain(&e)))
}

/// The library draws the place of the mistake over several lines, and ends with the reason.
fn explain(error: &grep_regex::Error) -> String {
    use grep_regex::ErrorKind::{NotAllowed, Regex};
    match error.kind() {
        NotAllowed(_) => "Only text within one line can be found".into(),
        Regex(text) if text.contains("size limit") => "This regular expression is too large".into(),
        Regex(text) => {
            let reason = text.lines().last().unwrap_or_default().trim();
            let reason = reason.strip_prefix("error: ").unwrap_or(reason);
            format!("This regular expression does not work: {reason}")
        }
        _ => "This regular expression does not work".into(),
    }
}

/// Divided by commas, except for those within `*.{rs,ts}`.
fn parts(text: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0_usize;
    text.split(move |c| {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        c == ',' && depth == 0
    })
}

/// Folders, files and patterns, divided by commas. They only narrow what is searched, so they
/// are not given to the walk, where they would bring back ignored files.
fn within(root: &Path, text: &str) -> Result<Override, ApiFailure> {
    let wrong = |_| bad_request("The pattern under \u{201c}Only in\u{201d} does not work");
    let mut places = OverrideBuilder::new(root);
    places.case_insensitive(true).map_err(wrong)?;
    for part in parts(text).map(str::trim) {
        let (not, part) = match part.strip_prefix('!') {
            Some(part) => ("!", part.trim()),
            None => ("", part),
        };
        let part = part.strip_prefix("./").unwrap_or(part);
        let part = part.trim_end_matches('/');
        if part.is_empty() {
            continue;
        }
        // With a slash it starts at the project, without one it can be anywhere.
        let anywhere = if part.contains('/') { "" } else { "**/" };
        for glob in [format!("{not}{part}"), format!("{not}{anywhere}{part}/**")] {
            places.add(&glob).map_err(wrong)?;
        }
    }
    places.build().map_err(wrong)
}

/// Shared by the threads of one search.
struct Work<'a> {
    root: &'a Path,
    matcher: &'a RegexMatcher,
    within: Override,
    closed: Vec<Id>,
    stop: &'a AtomicBool,
    until: Instant,
    found: Mutex<Vec<FileHits>>,
    lines: AtomicU32,
    cut: AtomicBool,
    timed_out: AtomicBool,
    private: AtomicU32,
    long_lines: AtomicU32,
}

/// Blocking. Ends early when `stop` is set or the time is up.
fn search(
    root: &Path,
    query: &TextQuery,
    closed: Vec<Id>,
    stop: &AtomicBool,
    until: Instant,
) -> Result<TextHits, ApiFailure> {
    let matcher = matcher(query)?;
    if query.text.is_empty() {
        return Ok(TextHits::default());
    }
    let root = root.canonicalize();
    let root = root.map_err(|_| bad_request("The folder cannot be read"))?;
    let work = Work {
        root: &root,
        matcher: &matcher,
        within: within(&root, &query.within)?,
        closed,
        stop,
        until,
        found: Mutex::default(),
        lines: AtomicU32::new(0),
        cut: AtomicBool::new(false),
        timed_out: AtomicBool::new(false),
        private: AtomicU32::new(0),
        long_lines: AtomicU32::new(0),
    };
    walk(&root).build_parallel().run(|| {
        let mut searcher = SearcherBuilder::new()
            .binary_detection(BinaryDetection::quit(0))
            .line_number(true)
            .line_terminator(LineTerminator::crlf())
            .build();
        let work = &work;
        Box::new(move |entry| {
            if work.is_over() {
                return WalkState::Quit;
            }
            match entry {
                Ok(entry) if work.is_closed_folder(&entry) => WalkState::Skip,
                Ok(entry) => {
                    work.look_into(&mut searcher, &entry);
                    WalkState::Continue
                }
                Err(_) => WalkState::Continue,
            }
        })
    });
    let mut files = work.found.into_inner().unwrap_or_default();
    files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    // Threads that finish together can go a little over the limit.
    let mut left = MAX_LINES as usize;
    for file in &mut files {
        file.lines.truncate(left);
        left -= file.lines.len();
    }
    files.retain(|file| !file.lines.is_empty());
    Ok(TextHits {
        lines: MAX_LINES - left as u32,
        files,
        cut: work.cut.into_inner(),
        timed_out: work.timed_out.into_inner(),
        private: work.private.into_inner(),
        long_lines: work.long_lines.into_inner(),
    })
}

/// The same files that git knows, with a repository or without one. Hidden files count, as
/// much of a project's setup is in them.
fn walk(root: &Path) -> WalkBuilder {
    let has_repository = root.ancestors().any(|dir| dir.join(".git").exists());
    let mut walk = WalkBuilder::new(root);
    walk.follow_links(false)
        .hidden(!has_repository)
        // With it, the rules of a repository around this one do not count, as for git.
        .require_git(has_repository)
        .threads(THREADS)
        .filter_entry(move |entry| {
            let name = entry.file_name();
            let is_built = !has_repository && name == "target";
            entry.depth() == 0 || !(name == ".git" || name == "node_modules" || is_built)
        });
    walk
}

impl Work<'_> {
    fn is_over(&self) -> bool {
        if Instant::now() >= self.until {
            self.timed_out.store(true, Relaxed);
        }
        self.stop.load(Relaxed)
            || self.timed_out.load(Relaxed)
            || self.lines.load(Relaxed) >= MAX_LINES
    }

    fn look_into(&self, searcher: &mut Searcher, entry: &ignore::DirEntry) {
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            return;
        }
        let Some(path) = entry.path().strip_prefix(self.root).ok() else {
            return;
        };
        if self.within.matched(path, false).is_ignore() {
            return;
        }
        let Some(path) = path.to_str() else { return };
        if is_secret(path) {
            self.private.fetch_add(1, Relaxed);
            return;
        }
        let Ok(Some(file)) = self.open(entry.path()) else {
            return;
        };
        let mut hits = Hits {
            work: self,
            lines: Vec::new(),
            is_binary: false,
        };
        let read = searcher.search_file(self.matcher, &file, &mut hits);
        if read.is_err() || hits.is_binary || hits.lines.is_empty() {
            return;
        }
        let count = hits.lines.len() as u32;
        if self.lines.fetch_add(count, Relaxed) + count >= MAX_LINES {
            self.cut.store(true, Relaxed);
        }
        lock(&self.found).push(FileHits {
            path: path.to_owned(),
            lines: hits.lines,
        });
    }

    /// `None` for what is too large, or closed. No part of the way may have become a symlink.
    fn open(&self, path: &Path) -> io::Result<Option<File>> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if self.closed.contains(&id_of(&meta)) {
            self.private.fetch_add(1, Relaxed);
            return Ok(None);
        }
        Ok((meta.is_file() && meta.len() <= MAX_FILE).then_some(file))
    }

    /// Whether it is a folder of the daemon itself.
    fn is_closed_folder(&self, entry: &ignore::DirEntry) -> bool {
        let is_folder = entry.file_type().is_some_and(|kind| kind.is_dir());
        let is_closed = is_folder
            && !self.closed.is_empty()
            && (entry.metadata()).is_ok_and(|meta| self.closed.contains(&id_of(&meta)));
        if is_closed {
            self.private.fetch_add(1, Relaxed);
        }
        is_closed
    }
}

/// The lines of one file.
struct Hits<'a> {
    work: &'a Work<'a>,
    lines: Vec<LineHit>,
    is_binary: bool,
}

impl Sink for Hits<'_> {
    type Error = io::Error;

    fn matched(&mut self, _: &Searcher, found: &SinkMatch<'_>) -> io::Result<bool> {
        if self.lines.len() >= MAX_LINES_OF_FILE {
            self.work.cut.store(true, Relaxed);
            return Ok(false);
        }
        let line = found.bytes().trim_ascii_end();
        if line.len() > MAX_LINE {
            self.work.long_lines.fetch_add(1, Relaxed);
        } else {
            let number = found.line_number().unwrap_or(1);
            self.lines
                .push(excerpt(self.work.matcher, line, number as u32));
        }
        Ok(!self.work.is_over())
    }

    fn binary_data(&mut self, _: &Searcher, _: u64) -> io::Result<bool> {
        self.is_binary = true;
        Ok(false)
    }

    fn finish(&mut self, _: &Searcher, end: &SinkFinish) -> io::Result<()> {
        self.is_binary |= end.binary_byte_offset().is_some();
        Ok(())
    }
}

fn excerpt(matcher: &RegexMatcher, line: &[u8], number: u32) -> LineHit {
    use grep_matcher::Matcher;
    let mut places = Vec::new();
    let _ = matcher.find_iter(line, |found| {
        if !found.is_empty() {
            places.push((found.start(), found.end()));
        }
        places.len() < MAX_MARKS
    });
    let chars = |bytes: &[u8]| String::from_utf8_lossy(bytes).chars().count();
    let indent = line.len() - line.trim_ascii_start().len();
    let first = places.first().map_or(indent, |(start, _)| *start);
    // A match can begin in the space before the text.
    let mut from = chars(&line[..indent.min(first)]);
    let first = chars(&line[..first]);
    let whole: Vec<char> = String::from_utf8_lossy(line).chars().collect();
    let is_cut = whole.len() - from > EXCERPT && first - from > BEFORE;
    if is_cut {
        from = first - BEFORE;
    }
    let mut text: String = whole[from..].iter().take(EXCERPT).collect();
    let end = from + text.chars().count();
    if end < whole.len() {
        text.push('\u{2026}');
    }
    // The first character makes room for the dots, so that the places stay right.
    if is_cut {
        let rest: String = text.chars().skip(1).collect();
        text = format!("\u{2026}{rest}");
    }
    let marks = places.iter().filter_map(|&(start, stop)| {
        let (start, stop) = (
            chars(&line[..start]).max(from),
            chars(&line[..stop]).min(end),
        );
        (start < stop).then(|| ((start - from) as u32, (stop - from) as u32))
    });
    LineHit {
        line: number,
        marks: marks.collect(),
        text,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (file, text) in files {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        dir
    }

    fn query(text: &str) -> TextQuery {
        TextQuery {
            text: text.into(),
            ..TextQuery::default()
        }
    }

    fn run(dir: &Path, query: &TextQuery) -> Result<TextHits, String> {
        let until = Instant::now() + Duration::from_secs(20);
        search(dir, query, Vec::new(), &AtomicBool::new(false), until).map_err(|e| e.1)
    }

    /// As `path:line`.
    fn places(dir: &Path, query: &TextQuery) -> Vec<String> {
        let found = run(dir, query).unwrap();
        let files = found.files.iter();
        let lines = files.flat_map(|f| f.lines.iter().map(|l| format!("{}:{}", f.path, l.line)));
        lines.collect()
    }

    #[test]
    fn options() {
        let dir = project(&[("a.rs", "total\nTotal_sum\n  let total = 1;\nt0tal\n")]);
        let find = |query| places(dir.path(), &query);
        assert_eq!(find(query("total")), ["a.rs:1", "a.rs:2", "a.rs:3"]);
        let match_case = TextQuery {
            match_case: true,
            ..query("total")
        };
        assert_eq!(find(match_case), ["a.rs:1", "a.rs:3"]);
        let whole_word = TextQuery {
            whole_word: true,
            ..query("total")
        };
        assert_eq!(find(whole_word), ["a.rs:1", "a.rs:3"]);
        assert_eq!(find(query("t.tal")), [""; 0]);
        let regex = |text| TextQuery {
            regex: true,
            ..query(text)
        };
        assert_eq!(find(regex("^t.tal$")), ["a.rs:1", "a.rs:4"]);
        assert_eq!(find(query("")), [""; 0]);
        // Matches nothing at each place, which must not go on forever.
        assert_eq!(find(regex("x*")).len(), 4);
        let wrong = |text| run(dir.path(), &regex(text)).unwrap_err();
        assert_eq!(
            wrong("a("),
            "This regular expression does not work: unclosed group"
        );
        assert!(wrong("a{999}{999}{99}").contains("too large"));
        assert!(wrong("a\\nb").contains("within one line"));
    }

    #[test]
    fn what_is_left_out() {
        let long = format!("needle {}", "x".repeat(MAX_LINE));
        let huge = format!("needle\n{}", "x\n".repeat(MAX_FILE as usize));
        let dir = project(&[
            (".gitignore", "/out\n*.log\n"),
            (".git/config", "needle"),
            (".github/ci.yml", "needle"),
            ("out/x", "needle"),
            ("a.log", "needle"),
            ("node_modules/m.js", "needle"),
            ("picture.bin", "needle\n\0\n"),
            ("app.min.js", &long),
            ("huge.txt", &huge),
            (".env", "KEY=needle"),
            ("tls/server.key", "needle"),
            ("src/a.rs", "needle"),
        ]);
        let outside = project(&[("secret", "needle")]);
        for (to, name) in [("", "folder"), ("secret", "file")] {
            let to = outside.path().join(to);
            std::os::unix::fs::symlink(to, dir.path().join(name)).unwrap();
        }
        assert_eq!(
            places(dir.path(), &query("needle")),
            [".github/ci.yml:1", "src/a.rs:1"]
        );
        let found = run(dir.path(), &query("needle")).unwrap();
        assert_eq!((found.private, found.long_lines), (2, 1));
        assert!(!found.cut && !found.timed_out);
    }

    #[test]
    fn the_files_of_the_daemon_are_closed() {
        let dir = project(&[("state/x.json", "needle"), ("settings", "needle")]);
        let id = |name: &str| id_of(&dir.path().join(name).metadata().unwrap());
        let closed = vec![id("state"), id("settings")];
        let until = Instant::now() + Duration::from_secs(20);
        let stop = AtomicBool::new(false);
        let found = search(dir.path(), &query("needle"), closed, &stop, until).unwrap();
        assert_eq!((found.lines, found.private), (0, 2));
    }

    #[test]
    fn only_in() {
        let dir = project(&[
            (".gitignore", "built\n"),
            ("built/x.rs", "needle"),
            ("src/a.rs", "needle"),
            ("src/tests/b.rs", "needle"),
            ("ui/src/c.css", "needle"),
        ]);
        let find = |within: &str| {
            let query = TextQuery {
                within: within.into(),
                ..query("needle")
            };
            places(dir.path(), &query).join(" ")
        };
        assert_eq!(find("src"), "src/a.rs:1 src/tests/b.rs:1 ui/src/c.css:1");
        assert_eq!(find("/src/"), "src/a.rs:1 src/tests/b.rs:1");
        assert_eq!(find("./ui/src"), "ui/src/c.css:1");
        assert_eq!(find("*.RS, !tests"), "src/a.rs:1");
        assert_eq!(find("src/a.rs"), "src/a.rs:1");
        assert_eq!(find("built"), "");
        assert_eq!(find("../"), "");
        let broken = TextQuery {
            within: "[a".into(),
            ..query("needle")
        };
        assert!(run(dir.path(), &broken).unwrap_err().contains("Only in"));
    }

    #[test]
    fn a_project_within_an_ignored_folder() {
        let outer = project(&[
            (".git/config", ""),
            (".gitignore", "*.rs\n/kept\n"),
            ("kept/app/.git", "gitdir: elsewhere"),
            ("kept/app/.gitignore", "out\n"),
            ("kept/app/out/x.rs", "needle"),
            ("kept/app/a.rs", "needle"),
        ]);
        let app = outer.path().join("kept/app");
        assert_eq!(places(&app, &query("needle")), ["a.rs:1"]);
        // Without a repository the ignored files are still those that are written down.
        let plain = project(&[(".gitignore", "out\n"), ("out/x", "needle")]);
        assert_eq!(places(plain.path(), &query("needle")), [""; 0]);
    }

    #[test]
    fn lines_that_end_as_on_windows() {
        let dir = project(&[("a.txt", "one;\r\ntwo\r\n"), ("b.txt", "one;\n")]);
        let ends = |text| TextQuery {
            regex: true,
            ..query(text)
        };
        assert_eq!(places(dir.path(), &ends(";$")), ["a.txt:1", "b.txt:1"]);
        assert_eq!(places(dir.path(), &ends("^two$")), ["a.txt:2"]);
        let found = run(dir.path(), &ends("e.*$")).unwrap();
        assert_eq!(found.files[0].lines[0].marks, [(2, 4)]);
    }

    #[test]
    fn only_in_one_of_several_kinds() {
        let dir = project(&[("a.rs", "needle"), ("b.ts", "needle"), ("c.md", "needle")]);
        let find = |within: &str| {
            let query = TextQuery {
                within: within.into(),
                ..query("needle")
            };
            places(dir.path(), &query).join(" ")
        };
        assert_eq!(find("*.{rs,ts}"), "a.rs:1 b.ts:1");
        assert_eq!(find("!*.{rs,ts}, *.md"), "c.md:1");
    }

    #[test]
    fn many_and_none_in_time() {
        let many = "needle\n".repeat(MAX_LINES_OF_FILE + 50);
        let names: Vec<String> = (0..9).map(|n| format!("{n}.txt")).collect();
        let files: Vec<_> = names.iter().map(|name| (&**name, &*many)).collect();
        let dir = project(&files);
        let found = run(dir.path(), &query("needle")).unwrap();
        assert!(found.cut);
        assert_eq!(found.lines, MAX_LINES);
        let lines: usize = found.files.iter().map(|file| file.lines.len()).sum();
        assert_eq!(lines, MAX_LINES as usize);

        let go = |stop, until| {
            let stop = AtomicBool::new(stop);
            search(dir.path(), &query("needle"), Vec::new(), &stop, until).unwrap()
        };
        let late = go(false, Instant::now());
        assert!(late.timed_out && late.files.is_empty());
        let left = go(true, Instant::now() + TIME_LIMIT);
        assert!(!left.timed_out && left.files.is_empty());
    }

    #[test]
    fn excerpts() {
        let matcher = matcher(&query("n\u{e4}h")).unwrap();
        let part = |line: &str| excerpt(&matcher, line.as_bytes(), 7);
        let short = part("\t  \u{e4} n\u{e4}hen, n\u{e4}h");
        assert_eq!(short.text, "\u{e4} n\u{e4}hen, n\u{e4}h");
        assert_eq!((short.line, short.marks), (7, vec![(2, 5), (9, 12)]));
        let line = format!("  {}n\u{e4}h{}", "a".repeat(300), "b".repeat(300));
        let long = part(&line);
        assert!(long.text.starts_with("\u{2026}a") && long.text.ends_with("b\u{2026}"));
        assert_eq!(long.text.chars().count(), EXCERPT + 1);
        let (start, end) = long.marks[0];
        let marked = long.text.chars().skip(start as usize);
        let marked: String = marked.take((end - start) as usize).collect();
        assert_eq!(marked, "n\u{e4}h");
    }
}
