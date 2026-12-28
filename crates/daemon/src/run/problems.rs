//! Reads errors and warnings from the output of compilers, linters and tests. Pure functions
//! of its lines, see [`super::output::lines`]; whether a path means a file is asked later.

use protocol::Severity::{self, Error, Warning};

/// Of errors, of warnings and of guesses each, so that many of one do not hide another.
const MAX_PROBLEMS: usize = 500;
const MAX_MESSAGE: usize = 500;
const MAX_FRAMES: usize = 50;
const MAX_WRAPPED: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub path: String,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub severity: Severity,
    /// The first of them that is in the project counts.
    pub places: Vec<Place>,
    pub message: String,
    pub code: Option<String>,
    /// The line of the output where it begins.
    pub at: usize,
    /// Only the file can tell whether it was meant as a place at all.
    pub is_guess: bool,
}

/// A message whose place is still to come.
struct Pending {
    severity: Severity,
    message: String,
    code: Option<String>,
    at: usize,
}

#[derive(Default)]
struct Parser {
    found: Vec<Found>,
    /// Of rustc, or of ruff.
    pending: Option<Pending>,
    /// The file of the lines that eslint indents below it.
    file: Option<String>,
    traceback: Option<(usize, Vec<Place>)>,
    /// What pytest says before the place.
    reason: Option<(usize, String)>,
    /// A panic, whose message is in the next line.
    panic: Option<(usize, Place)>,
    summary: Vec<(usize, String, String)>,
}

/// `has_failed` lets lines count that have a place but no word such as `error`.
pub fn parse(lines: &[String], has_failed: bool) -> Vec<Found> {
    let mut parser = Parser::default();
    let mut at = 0;
    while at < lines.len() {
        let more = wrapped(&lines[at..]);
        if more == 0 {
            parser.line(at, &lines[at], has_failed);
        } else {
            let parts: Vec<_> = lines[at..=at + more].iter().map(|l| l.trim()).collect();
            parser.line(at, &parts.join(" "), has_failed);
        }
        at += more + 1;
    }
    parser.finish()
}

/// How many lines the message of the first one goes on for. In a narrow terminal, as on a phone,
/// clang breaks its messages and indents the rest by six spaces.
fn wrapped(lines: &[String]) -> usize {
    let is_message = [": error:", ": warning:", ": fatal error:"]
        .iter()
        .any(|word| lines[0].contains(word))
        && locate(&lines[0]).is_some();
    if !is_message {
        return 0;
    }
    // Older ones show the code without a number, so only the marks below tell it apart.
    let is_marks =
        |line: &String| line.contains('^') && line.trim_matches([' ', '^', '~']).is_empty();
    let goes_on = |at: &usize| {
        let rest = lines.get(*at).and_then(|line| line.strip_prefix("      "));
        rest.is_some_and(|rest| !rest.starts_with([' ', '|']) && !rest.is_empty())
            && !lines.get(at + 1).is_some_and(is_marks)
    };
    (1..=MAX_WRAPPED).take_while(goes_on).count()
}

impl Parser {
    fn add(
        &mut self,
        at: usize,
        severity: Severity,
        places: Vec<Place>,
        message: &str,
        code: Option<String>,
    ) {
        self.push(Found {
            severity,
            places,
            message: shortened(message),
            code,
            at,
            is_guess: false,
        });
    }

    fn push(&mut self, new: Found) {
        // Cargo says the same for the library and its tests.
        let is_known = |old: &Found| {
            (&old.places, &old.message, old.severity) == (&new.places, &new.message, new.severity)
        };
        let kind = |found: &Found| (found.severity, found.is_guess);
        let like_it = self.found.iter().filter(|old| kind(old) == kind(&new));
        if like_it.count() < MAX_PROBLEMS && !self.found.iter().any(is_known) {
            self.found.push(new);
        }
    }

    fn line(&mut self, at: usize, line: &str, has_failed: bool) {
        if let Some((start, place)) = self.panic.take() {
            let message = if line.trim().is_empty() {
                "panicked"
            } else {
                line.trim()
            };
            return self.add(start, Error, vec![place], message, None);
        }
        if self.python(at, line) || self.arrow(line) || self.eslint(at, line) {
            return;
        }
        if let Some(pending) = heading(at, line) {
            self.pending = Some(pending);
            return;
        }
        if let Some((_, rest)) = line
            .split_once("' ")
            .filter(|_| line.starts_with("thread '"))
            && let Some((_, rest)) = rest.split_once("panicked at ")
        {
            return self.panicked(at, rest);
        }
        if let Some((place, severity, code, message)) = in_brackets(line) {
            return self.add(at, severity, vec![place], message, code);
        }
        self.colons(at, line, has_failed);
    }

    /// True if the line was one of a traceback or of pytest.
    fn python(&mut self, at: usize, line: &str) -> bool {
        if line.trim() == "Traceback (most recent call last):" {
            self.traceback = Some((at, Vec::new()));
            return true;
        }
        if let Some(place) = frame(line) {
            // A syntax error comes without the first line.
            let (_, frames) = self.traceback.get_or_insert((at, Vec::new()));
            if frames.len() == MAX_FRAMES {
                frames.remove(1);
            }
            frames.push(place);
            return true;
        }
        if let Some((start, frames)) = &mut self.traceback {
            if line.starts_with(' ') || line.is_empty() {
                return true;
            }
            let (start, mut frames) = (*start, std::mem::take(frames));
            self.traceback = None;
            if !frames.is_empty() {
                frames.reverse();
                self.add(start, Error, frames, line, None);
                return true;
            }
        }
        if let Some(rest) = line.strip_prefix("E  ") {
            if self.reason.is_none() && !rest.trim().is_empty() {
                self.reason = Some((at, rest.trim().to_owned()));
            }
            return true;
        }
        let summary = ["FAILED ", "ERROR "]
            .iter()
            .find_map(|w| line.strip_prefix(w));
        if let Some(rest) = summary {
            let (test, message) = rest.split_once(" - ").unwrap_or((rest, "The test failed"));
            let path = test.split("::").next().unwrap_or(test);
            if path.ends_with(".py") && !path.contains(' ') {
                self.summary.push((at, path.to_owned(), message.to_owned()));
                return true;
            }
        }
        false
    }

    /// `  --> src/main.rs:3:5`
    fn arrow(&mut self, line: &str) -> bool {
        let Some(rest) = line.trim_start().strip_prefix("--> ") else {
            return false;
        };
        if let Some((place, "")) = locate(rest)
            && let Some(pending) = self.pending.take()
        {
            let Pending {
                severity,
                message,
                code,
                at,
            } = pending;
            self.add(at, severity, vec![place], &message, code);
        }
        true
    }

    /// The file is in a line of its own, with an indented line for each problem below it.
    fn eslint(&mut self, at: usize, line: &str) -> bool {
        if line.is_empty() {
            self.file = None;
            return false;
        }
        if !line.starts_with(' ') {
            let is_path = !line.contains(':') && is_path(line);
            self.file = is_path.then(|| line.to_owned());
            return is_path;
        }
        let Some(file) = &self.file else { return false };
        let Some((place, severity, rest)) = eslint_line(file, line) else {
            return false;
        };
        let (message, code) = match rest.rsplit_once("  ") {
            Some((message, code)) if !code.contains(' ') => (message.trim_end(), Some(code)),
            _ => (rest, None),
        };
        self.add(at, severity, vec![place], message, code.map(str::to_owned));
        true
    }

    fn panicked(&mut self, at: usize, rest: &str) {
        // Before Rust 1.73 the message came first, in quotes.
        if let Some((message, place)) = rest.strip_prefix('\'').and_then(|r| r.rsplit_once("', ")) {
            if let Some((place, _)) = locate(place) {
                self.add(at, Error, vec![place], message, None);
            }
        } else if let Some((place, _)) = locate(rest) {
            self.panic = Some((at, place));
        }
    }

    /// `path:line:column: message`, which most tools print in one way or another.
    fn colons(&mut self, at: usize, line: &str, has_failed: bool) {
        let line = line.trim_start();
        let Some((place, rest)) = locate(line.strip_prefix("vet: ").unwrap_or(line)) else {
            return;
        };
        let rest = rest.trim_start_matches([':', ' ']);
        let rest = rest.strip_prefix("- ").unwrap_or(rest);
        if rest.is_empty() {
            return;
        }
        if let Some((severity, message)) = worded(rest) {
            let (message, code) = match message.split_once(": ") {
                Some((code, message)) if is_code(code) => (message, Some(code.to_owned())),
                _ => without_code(message),
            };
            return self.add(at, severity, vec![place], message, code);
        }
        let lower = rest.to_ascii_lowercase();
        if lower.starts_with("note:") || lower.starts_with("info:") {
            return;
        }
        let (first, message) = rest.split_once(' ').unwrap_or((rest, ""));
        if is_code(first) && !message.is_empty() {
            let message = message.trim_start_matches("[*]").trim_start();
            return self.add(at, Error, vec![place], message, Some(first.to_owned()));
        }
        // The last line of a failed test: `tests/test_cart.py:12: AssertionError`.
        if place.path.ends_with(".py") && message.is_empty() && is_name(rest) {
            let (at, message) = self.reason.take().unwrap_or((at, rest.to_owned()));
            return self.add(at, Error, vec![place], &message, None);
        }
        if has_failed {
            let is_guess = !place.path.ends_with(".go");
            self.push(Found {
                severity: Error,
                places: vec![place],
                message: shortened(rest),
                code: None,
                at,
                is_guess,
            });
        }
    }

    /// Tests that are only named in the summary, as with `--tb=no`.
    fn finish(mut self) -> Vec<Found> {
        for (at, path, message) in std::mem::take(&mut self.summary) {
            let is_known = |found: &Found| {
                let mut places = found.places.iter();
                places.any(|place| place.path == path || place.path.ends_with(&format!("/{path}")))
            };
            if !self.found.iter().any(is_known) {
                let place = Place {
                    path,
                    line: None,
                    column: None,
                };
                self.add(at, Error, vec![place], &message, None);
            }
        }
        self.found
    }
}

fn shortened(message: &str) -> String {
    message.trim().chars().take(MAX_MESSAGE).collect()
}

/// `error[E0308]: mismatched types` of rustc, or `` F401 [*] `os` imported but unused `` of ruff.
fn heading(at: usize, line: &str) -> Option<Pending> {
    let new = |severity, message: &str, code: Option<&str>| {
        Some(Pending {
            severity,
            message: message.to_owned(),
            code: code.map(str::to_owned),
            at,
        })
    };
    for (word, severity) in [("error", Error), ("warning", Warning)] {
        let Some(rest) = line.strip_prefix(word) else {
            continue;
        };
        if let Some(message) = rest.strip_prefix(": ") {
            return new(severity, message, None);
        }
        if let Some((code, message)) = rest.strip_prefix('[').and_then(|r| r.split_once("]: ")) {
            return new(severity, message, Some(code));
        }
    }
    if let Some(message) = line.strip_prefix("invalid-syntax: ") {
        return new(Error, message, None);
    }
    let (code, message) = line.split_once(' ')?;
    let message = message.trim_start_matches("[*]").trim_start();
    is_code(code).then(|| new(Error, message, Some(code)))?
}

/// `src/cart.ts(3,5): error TS2322: message`
fn in_brackets(line: &str) -> Option<(Place, Severity, Option<String>, &str)> {
    let (place, rest) = line.split_once("): ")?;
    let (path, position) = place.rsplit_once('(')?;
    let (number, column) = position.split_once(',').unwrap_or((position, ""));
    let place = Place {
        path: path.trim().to_owned(),
        line: Some(number.parse().ok()?),
        column: column.parse().ok(),
    };
    let (severity, rest) = rest
        .strip_prefix("error ")
        .map(|rest| (Error, rest))
        .or_else(|| Some((Warning, rest.strip_prefix("warning ")?)))?;
    let (code, message) = rest.split_once(": ")?;
    is_path(&place.path).then(|| (place, severity, Some(code.to_owned()), message))
}

/// `  3:5  error  'x' is never used  no-unused-vars`
fn eslint_line<'a>(file: &str, line: &'a str) -> Option<(Place, Severity, &'a str)> {
    let (position, rest) = line.trim_start().split_once(' ')?;
    let (number, column) = position.split_once(':')?;
    let rest = rest.trim_start();
    let (severity, rest) = rest
        .strip_prefix("error ")
        .map(|rest| (Error, rest))
        .or_else(|| Some((Warning, rest.strip_prefix("warning ")?)))?;
    let place = Place {
        path: file.to_owned(),
        line: Some(number.parse().ok()?),
        column: Some(column.parse().ok()?),
    };
    Some((place, severity, rest.trim()))
}

/// `  File "app/cart.py", line 3, in total`
fn frame(line: &str) -> Option<Place> {
    let rest = line.trim_start().strip_prefix("File \"")?;
    let (path, rest) = rest.split_once("\", line ")?;
    let digits = rest.find(|c: char| !c.is_ascii_digit());
    Some(Place {
        path: path.to_owned(),
        line: Some(rest[..digits.unwrap_or(rest.len())].parse().ok()?),
        column: None,
    })
}

/// `error: message`, in whatever case.
fn worded(text: &str) -> Option<(Severity, &str)> {
    let words = [
        ("error", Error),
        ("fatal error", Error),
        ("fatal", Error),
        ("warning", Warning),
    ];
    words.into_iter().find_map(|(word, severity)| {
        let start = text.get(..word.len())?;
        let rest = &text[word.len()..];
        let is_word = start.eq_ignore_ascii_case(word) && rest.starts_with([':', ' ']);
        // `error TS2322: message`, but not `error handling is missing`.
        let message = rest.trim_start_matches([':', ' ']);
        let has_code = || {
            message
                .split_once(": ")
                .is_some_and(|(code, _)| is_code(code))
        };
        (is_word && (rest.starts_with(':') || has_code())).then_some((severity, message))
    })
}

/// Takes the name of the rule from the end: `[-Wunused-variable]`, `[assignment]`.
fn without_code(message: &str) -> (&str, Option<String>) {
    let inside = message.strip_suffix(']').and_then(|m| m.rsplit_once(" ["));
    match inside {
        Some((message, code)) if !code.is_empty() && !code.contains(' ') => {
            (message.trim_end(), Some(code.to_owned()))
        }
        _ => (message, None),
    }
}

/// `E501`, `TS2322`, `PLR0913`
fn is_code(word: &str) -> bool {
    let letters = word.bytes().take_while(u8::is_ascii_uppercase).count();
    let digits = &word[letters..];
    (1..=5).contains(&letters)
        && (3..=5).contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Of an exception.
fn is_name(word: &str) -> bool {
    word.starts_with(|c: char| c.is_ascii_uppercase())
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
}

fn is_path(text: &str) -> bool {
    let name = text.rsplit('/').next().unwrap_or(text);
    text.len() <= 1_000
        && text.trim() == text
        && !text.contains("://")
        && !name.is_empty()
        && (text.contains('/') || name.contains('.') || name.ends_with("file"))
}

/// Splits `path:line[:column]` from what follows.
fn locate(text: &str) -> Option<(Place, &str)> {
    fn number(text: &str) -> Option<(u32, &str)> {
        let end = text.find(|c: char| !c.is_ascii_digit());
        let (digits, rest) = text.split_at(end.unwrap_or(text.len()));
        Some((digits.parse().ok()?, rest))
    }
    for (at, _) in text.match_indices(':') {
        let Some((line, rest)) = number(&text[at + 1..]) else {
            continue;
        };
        let column = rest.strip_prefix(':').and_then(number);
        let (column, rest) = match column {
            Some((column, rest)) => (Some(column), rest),
            None => (None, rest),
        };
        if !(rest.is_empty() || rest.starts_with([':', ' '])) || !is_path(&text[..at]) {
            return None;
        }
        let place = Place {
            path: text[..at].to_owned(),
            line: Some(line).filter(|line| *line > 0),
            column,
        };
        return Some((place, rest));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(raw: &str) -> Vec<String> {
        shown(raw, true)
    }

    fn shown(raw: &str, has_failed: bool) -> Vec<String> {
        let found = parse(&super::super::output::lines(raw.as_bytes()), has_failed);
        let words = |found: &Found| {
            let place = &found.places[0];
            let number = |n: Option<u32>| n.map(|n| format!(":{n}")).unwrap_or_default();
            let code = found
                .code
                .as_ref()
                .map(|c| format!(" ({c})"))
                .unwrap_or_default();
            format!(
                "{:?} {}{}{} {}{code}",
                found.severity,
                place.path,
                number(place.line),
                number(place.column),
                found.message
            )
        };
        found.iter().map(words).collect()
    }

    #[test]
    fn rustc_and_cargo() {
        let raw = "\x1b[1m\x1b[92m   Compiling\x1b[0m shop v0.1.0 (/w/shop)\r\n\
            \x1b[1m\x1b[33mwarning\x1b[0m\x1b[1m: unused variable: `a`\x1b[0m\r\n \
            \x1b[1m\x1b[94m--> \x1b[0msrc/main.rs:2:9\r\n  \x1b[1m\x1b[94m|\x1b[0m\r\n\
            \x1b[1m\x1b[94m2\x1b[0m \x1b[1m\x1b[94m|\x1b[0m     let a = 1;\r\n\r\n\
            \x1b[1m\x1b[91merror[E0308]\x1b[0m\x1b[1m: mismatched types\x1b[0m\r\n  \
            \x1b[1m\x1b[94m--> \x1b[0msrc/cart.rs:14:9\r\n\
            note: function defined here\r\n  --> src/other.rs:1:1\r\n\r\n\
            \x1b[1m\x1b[33mwarning\x1b[0m: `shop` (bin \"shop\") generated 1 warning\r\n\
            \x1b[1m\x1b[91merror\x1b[0m: could not compile `shop` due to 1 previous error\r\n";
        assert_eq!(
            read(raw),
            [
                "Warning src/main.rs:2:9 unused variable: `a`",
                "Error src/cart.rs:14:9 mismatched types (E0308)"
            ]
        );
    }

    #[test]
    fn panics() {
        let raw = "---- tests::total stdout ----\n\n\
            thread 'tests::total' (4242) panicked at src/cart.rs:31:9:\n\
            assertion `left == right` failed: with shipping\n  left: 1\n right: 2\n\
            thread 'main' panicked at 'index out of bounds', src/main.rs:5:10\n";
        assert_eq!(
            read(raw),
            [
                "Error src/cart.rs:31:9 assertion `left == right` failed: with shipping",
                "Error src/main.rs:5:10 index out of bounds"
            ]
        );
    }

    #[test]
    fn tsc() {
        let raw = "src/a.ts(3,5): error TS2322: Type 'string' is not assignable to type 'number'.\n\
            \x1b[96msrc/b.tsx\x1b[0m:\x1b[93m13\x1b[0m:\x1b[93m7\x1b[0m - \x1b[91merror\x1b[0m\x1b[90m TS2304: \x1b[0mCannot find name 'x'.\n\n\
            \x1b[7m13\x1b[0m   foo(x)\n\nFound 1 error in src/b.tsx\x1b[90m:13\x1b[0m\n";
        assert_eq!(
            shown(raw, false),
            [
                "Error src/a.ts:3:5 Type 'string' is not assignable to type 'number'. (TS2322)",
                "Error src/b.tsx:13:7 Cannot find name 'x'. (TS2304)"
            ]
        );
    }

    #[test]
    fn eslint() {
        let raw = "\n\x1b[4m/w/shop/src/a.js\x1b[24m\n  \
            \x1b[2m1:10\x1b[22m  \x1b[31merror\x1b[39m    'a' is defined but never used  \x1b[2mno-unused-vars\x1b[22m\n  \
            \x1b[2m22:3\x1b[22m  \x1b[33mwarning\x1b[39m  Unexpected console statement  \x1b[2mno-console\x1b[22m\n  \
            3:1   error    Parsing error: Unexpected token }\n\n\
            \x1b[31m\u{2716} 3 problems (2 errors, 1 warning)\x1b[39m\n";
        assert_eq!(
            read(raw),
            [
                "Error /w/shop/src/a.js:1:10 'a' is defined but never used (no-unused-vars)",
                "Warning /w/shop/src/a.js:22:3 Unexpected console statement (no-console)",
                "Error /w/shop/src/a.js:3:1 Parsing error: Unexpected token }"
            ]
        );
    }

    #[test]
    fn c_compilers() {
        let raw = "\x1b[1mmain.c:4:7: \x1b[0m\x1b[0;1;35mwarning: \x1b[0m\x1b[1munused variable 'n' [-Wunused-variable]\x1b[0m\n    \
            4 |   int n;\n\x1b[01m\x1b[Ksrc/io.c:1:10:\x1b[m\x1b[K \x1b[01;31m\x1b[Kfatal error: \x1b[m\x1b[Knope.h: No such file or directory\n\
            main.c:9:1: note: declared here\n1 warning generated.\n";
        assert_eq!(
            read(raw),
            [
                "Warning main.c:4:7 unused variable 'n' (-Wunused-variable)",
                "Error src/io.c:1:10 nope.h: No such file or directory"
            ]
        );
    }

    #[test]
    fn clang_in_a_narrow_terminal() {
        let raw = "src/cart.c:4:12: error: use of\n      undeclared identifier 'pricee'; did\n      \
            you mean 'price'?\n    4 |     return pricee + 1;\n      |            ^~~~~~\n\
            src/total.c:2:13: error: \n      expected ';' after return statement\n      return 0\n              ^\n\
            src/tax.c:2:9: warning: unused variable\n      'rate' [-Wunused-variable]\n\
            a.c:1:7: error: no\n      return 0\n      ^~~~~~\n";
        assert_eq!(
            read(raw),
            [
                "Error src/cart.c:4:12 use of undeclared identifier 'pricee'; did you mean 'price'?",
                "Error src/total.c:2:13 expected ';' after return statement",
                "Warning src/tax.c:2:9 unused variable 'rate' (-Wunused-variable)",
                "Error a.c:1:7 no"
            ]
        );
    }

    #[test]
    fn go() {
        let raw = "# shop\n./main.go:5:2: undefined: total\nvet: ./cart.go:3:1: expected ';'\n\
            --- FAIL: TestTotal (0.00s)\n    cart_test.go:12: got 1, want 2\nFAIL\n";
        assert_eq!(
            read(raw),
            [
                "Error ./main.go:5:2 undefined: total",
                "Error ./cart.go:3:1 expected ';'",
                "Error cart_test.go:12 got 1, want 2"
            ]
        );
        assert!(shown(raw, false).is_empty());
    }

    #[test]
    fn python() {
        let raw = "Traceback (most recent call last):\n  \
            File \"/w/shop/main.py\", line 8, in <module>\n    run()\n  \
            File \"/w/shop/cart.py\", line 3, in run\n    return int(\"x\")\n           ^^^^^^^^\n\
            ValueError: invalid literal for int()\n\n  \
            File \"bad.py\", line 1\n    def x(\n         ^\nSyntaxError: '(' was never closed\n";
        assert_eq!(
            read(raw),
            [
                "Error /w/shop/cart.py:3 ValueError: invalid literal for int()",
                "Error bad.py:1 SyntaxError: '(' was never closed"
            ]
        );
        let found = parse(&super::super::output::lines(raw.as_bytes()), true);
        assert_eq!((found[0].at, found[0].places.len()), (0, 2));
    }

    #[test]
    fn pytest() {
        let raw = "\x1b[1m\x1b[31m____ test_total ____\x1b[0m\n\n    def test_total():\n\
            >       assert total() == 2\n\x1b[1m\x1b[31mE       assert 1 == 2\x1b[0m\n\
            \x1b[1m\x1b[31mE        +  where 1 = total()\x1b[0m\n\n\
            \x1b[1m\x1b[31mtests/test_cart.py\x1b[0m:5: AssertionError\n\
            ===== short test summary info =====\n\
            \x1b[31mFAILED\x1b[0m tests/test_cart.py::\x1b[1mtest_total\x1b[0m - assert 1 == 2\n\
            \x1b[31mERROR\x1b[0m tests/test_api.py - ImportError: no module\n";
        assert_eq!(
            read(raw),
            [
                "Error tests/test_cart.py:5 assert 1 == 2",
                "Error tests/test_api.py ImportError: no module"
            ]
        );
    }

    #[test]
    fn ruff_and_mypy() {
        let raw = "app.py:1:8: \x1b[1;31mF401\x1b[0m [*] `os` imported but unused\n\
            F841 Local variable `x` is assigned to but never used\n \x1b[94m-->\x1b[0m app.py:9:5\n\
            app.py:12: error: Incompatible return value type  [return-value]\n\
            app.py:13: note: See the docs\nFound 3 errors.\n";
        assert_eq!(
            read(raw),
            [
                "Error app.py:1:8 `os` imported but unused (F401)",
                "Error app.py:9:5 Local variable `x` is assigned to but never used (F841)",
                "Error app.py:12 Incompatible return value type (return-value)"
            ]
        );
    }

    #[test]
    fn others_only_when_it_failed() {
        let raw = "Makefile:3: *** missing separator.  Stop.\nserver at 127.0.0.1:3000\n\
            http://localhost:3000: ready\n12:30:01: tick\nsrc/a.ts:3:5: ERROR: Expected \";\"\n";
        assert_eq!(shown(raw, false), ["Error src/a.ts:3:5 Expected \";\""]);
        let found = parse(&super::super::output::lines(raw.as_bytes()), true);
        assert_eq!(found.len(), 2);
        assert!(found[0].is_guess && !found[1].is_guess);
    }

    #[test]
    fn errors_are_not_lost_behind_many_others() {
        let many = |line: &str| -> String {
            let lines = (0..700).map(|n| format!("{line}\n").replace('N', &n.to_string()));
            lines.collect()
        };
        for others in ["a.c:N:1: warning: w", "app.server:N: a request"] {
            let found = read(&(many(others) + "b.c:1:2: error: x\n"));
            assert_eq!(found.last().unwrap(), "Error b.c:1:2 x");
            assert_eq!(found.len(), MAX_PROBLEMS + 1);
        }
    }

    #[test]
    fn odd_text_does_no_harm() {
        for raw in [
            "",
            ":",
            ":1",
            "a:",
            "(1): error : x",
            "E  ",
            "\u{e9}:1:2:",
            "error[: ",
            "--> ",
            "thread '' panicked at ",
        ] {
            read(raw);
        }
        let many: String = (0..2_000)
            .map(|n| format!("a.c:{n}:1: error: x\n"))
            .collect();
        assert_eq!(read(&many).len(), MAX_PROBLEMS);
    }
}
