//! Syntax highlighting with small hand-written tokenizers.
//!
//! They colour what helps reading and do not check anything: unknown or broken code comes
//! out plain. Every tokenizer moves forward only, so the time is linear, and keeps nesting
//! on a stack of its own, so no input can exhaust the real one.

use crate::markdown::escape;

/// Longer code in a chat stays plain: it would take thousands of elements.
const MAX_BYTES: usize = 50_000;
/// A file is alone on screen, so it may take more: all that the daemon sends of one.
const MAX_FILE_BYTES: usize = 512 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Token {
    Plain,
    /// A command word in a shell, a function that is called elsewhere.
    Command,
    Flag,
    String,
    /// Also keys in data formats.
    Variable,
    Operator,
    Keyword,
    Type,
    Number,
    Comment,
}

impl Token {
    pub fn class(self) -> &'static str {
        match self {
            Token::Plain => "",
            Token::Command => "tk-command",
            Token::Flag => "tk-flag",
            Token::String => "tk-string",
            Token::Variable => "tk-variable",
            Token::Operator => "tk-operator",
            Token::Keyword => "tk-keyword",
            Token::Type => "tk-type",
            Token::Number => "tk-number",
            Token::Comment => "tk-comment",
        }
    }
}

/// Splits code into tokens whose texts add up to exactly the input. `lang` is the name in
/// a Markdown fence or a file extension.
pub fn highlight(lang: &str, code: &str) -> Vec<(Token, String)> {
    spans(lang, code, MAX_BYTES)
        .into_iter()
        .map(|(token, text)| (token, text.to_owned()))
        .collect()
}

/// [`highlight`] as HTML, with all text escaped.
pub fn to_html(lang: &str, code: &str) -> String {
    html_of(lang, code, MAX_BYTES)
}

/// [`to_html`] for a whole file, which may be longer.
pub fn file_to_html(lang: &str, code: &str) -> String {
    html_of(lang, code, MAX_FILE_BYTES)
}

/// Tokenize across lines first, then close styles at the gutter of each source line.
pub fn numbered(lang: &str, code: &str) -> String {
    let mut html = String::new();
    let mut start = true;
    for (token, text) in spans(lang, code, MAX_FILE_BYTES) {
        for chunk in text.split_inclusive('\n') {
            if start {
                html.push_str("<span class=source-line>");
            }
            let part = escape(chunk);
            if token == Token::Plain {
                html += &part;
            } else {
                html += &format!("<span class=\"{}\">{part}</span>", token.class());
            }
            start = chunk.ends_with('\n');
            if start {
                html += "</span>";
            }
        }
    }
    if !start {
        html += "</span>";
    }
    html
}

#[test]
fn wrapped_lines_keep_multiline_tokens_and_escape_source() {
    let html = numbered("rs", "/* <x>\n\nend */\nlast");
    assert_eq!(html.matches("class=source-line").count(), 4);
    assert_eq!(
        html.matches("<span").count(),
        html.matches("</span>").count()
    );
    assert!(!html.contains("<x>"));
}

/// What the tokenizers call the language of a file: mostly its extension.
pub fn file_language(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    // `.env.example` is written like `.env`.
    let name = [".example", ".sample", ".template"]
        .iter()
        .find_map(|end| name.strip_suffix(end))
        .unwrap_or(&name);
    match name {
        "cargo.lock" | "poetry.lock" | "uv.lock" => return "toml".into(),
        "yarn.lock" => return "yaml".into(),
        "makefile" | "gnumakefile" | "justfile" => return "makefile".into(),
        "codeowners" => return "gitignore".into(),
        _ if name == ".env" || name.starts_with(".env.") => return "env".into(),
        _ if name == "dockerfile" || name.starts_with("dockerfile.") => return "dockerfile".into(),
        _ => {}
    }
    let extension = name.rsplit_once('.').map(|(_, extension)| extension);
    extension.unwrap_or_default().to_owned()
}

fn html_of(lang: &str, code: &str, max: usize) -> String {
    let mut html = String::with_capacity(code.len() * 2);
    for (token, text) in spans(lang, code, max) {
        let text = escape(text);
        if token == Token::Plain {
            html += &text;
        } else {
            for part in ["<span class=\"", token.class(), "\">", &text, "</span>"] {
                html += part;
            }
        }
    }
    html
}

fn spans<'a>(lang: &str, code: &'a str, max: usize) -> Vec<(Token, &'a str)> {
    let mut out = Out {
        code,
        at: 0,
        spans: Vec::new(),
    };
    if code.len() <= max {
        tokenize(lang, &mut out);
    }
    out.to(code.len(), Token::Plain);
    out.spans
}

fn tokenize(lang: &str, out: &mut Out) {
    let end = out.code.len();
    match lang.to_ascii_lowercase().as_str() {
        "bash" | "sh" | "zsh" | "shell" | "ksh" | "fish" | "command" | "makefile" | "make"
        | "mk" => Shell::new(out, false).run(),
        "console" | "terminal" | "shell-session" | "shellsession" | "sh-session" => {
            Shell::new(out, true).run()
        }
        "rust" | "rs" => plain_code(out, end, &RUST),
        "js" | "javascript" | "jsx" | "mjs" | "cjs" | "ts" | "typescript" | "tsx" | "mts"
        | "cts" => plain_code(out, end, &SCRIPT),
        "python" | "py" | "python3" => plain_code(out, end, &PYTHON),
        "go" | "golang" => plain_code(out, end, &GO),
        "c" | "h" | "cpp" | "c++" | "cc" | "hpp" | "java" | "kotlin" | "kt" | "swift" | "cs"
        | "csharp" => plain_code(out, end, &C_LIKE),
        "sol" | "solidity" => plain_code(out, end, &SOLIDITY),
        "glsl" | "frag" | "vert" | "wgsl" => plain_code(out, end, &SHADER),
        "proto" | "protobuf" => plain_code(out, end, &PROTO),
        "dockerfile" | "docker" => plain_code(out, end, &DOCKER),
        "gitignore" | "dockerignore" | "gitattributes" => plain_code(out, end, &PATTERNS),
        "sql" | "sqlite" | "postgres" | "postgresql" | "mysql" => plain_code(out, end, &SQL),
        "json" | "jsonc" | "json5" | "jsonl" | "webmanifest" => plain_code(out, end, &JSON),
        "toml" | "ini" | "env" | "dotenv" | "editorconfig" | "gitmodules" => {
            plain_code(out, end, &TOML)
        }
        "yaml" | "yml" => yaml(out, end),
        "css" | "scss" | "less" => css(out, end),
        "html" | "xml" | "svg" | "plist" | "vue" | "svelte" => html(out, end),
        "diff" | "patch" => diff(out, end),
        _ => {}
    }
}

/// Takes tokens by where they end, so that nothing can get lost or appear twice.
struct Out<'a> {
    code: &'a str,
    at: usize,
    spans: Vec<(Token, &'a str)>,
}

impl<'a> Out<'a> {
    /// Everything up to `end` is one token.
    fn to(&mut self, end: usize, token: Token) {
        let end = boundary(self.code, end);
        if end <= self.at {
            return;
        }
        match self.spans.last_mut() {
            Some((last, text)) if *last == token => {
                *text = &self.code[self.at - text.len()..end];
            }
            _ => self.spans.push((token, &self.code[self.at..end])),
        }
        self.at = end;
    }

    fn bytes(&self) -> &'a [u8] {
        self.code.as_bytes()
    }

    /// The byte that is `ahead` of the current one, or 0 after the end.
    fn peek(&self, ahead: usize) -> u8 {
        *self.bytes().get(self.at + ahead).unwrap_or(&0)
    }

    fn starts_with(&self, text: &str) -> bool {
        self.bytes()[self.at..].starts_with(text.as_bytes())
    }

    /// Where bytes stop to satisfy `f`, from `from` on.
    fn scan(&self, from: usize, end: usize, f: impl Fn(u8) -> bool) -> usize {
        let from = from.min(end);
        let rest = &self.bytes()[from..end];
        rest.iter().position(|&b| !f(b)).map_or(end, |n| from + n)
    }

    fn line_end(&self, from: usize, end: usize) -> usize {
        self.scan(from, end, |b| b != b'\n')
    }

    /// Where `text` ends when it is found at `from` or later, otherwise `end`.
    fn after(&self, text: &str, from: usize, end: usize) -> usize {
        let from = boundary(self.code, from.min(end));
        self.code[from..end]
            .find(text)
            .map_or(end, |at| from + at + text.len())
    }
}

/// The first place at or after `at` where a character starts.
fn boundary(code: &str, at: usize) -> usize {
    let mut at = at.min(code.len());
    while !code.is_char_boundary(at) {
        at += 1;
    }
    at
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r')
}

fn is_number(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_digit())
        && text.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

// ---------------------------------------------------------------- shell

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    Command,
    /// After `sudo` and the like: options of that, then a command.
    Wrapped,
    /// The value of an option of `sudo` and the like.
    WrappedValue,
    Arguments,
    /// A pattern of `case`, up to its `)`.
    Pattern,
}

/// What the current word is, decided where it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Word {
    None,
    Command,
    Assignment,
    Other,
    /// Where a redirection goes. It does not count as a word of the command.
    Target,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Nest {
    Paren,
    Backtick,
    Quote,
    /// `${...}`
    Brace,
    /// `$((...))`, with the number of parentheses open inside.
    Arithmetic(u32),
}

struct Heredoc {
    end: String,
    indented: bool,
    expands: bool,
}

struct Shell<'o, 'a> {
    out: &'o mut Out<'a>,
    /// Commands follow a prompt; other lines are output.
    console: bool,
    /// What encloses the current position, and the state to go back to after it.
    nest: Vec<(Nest, Expect, Word)>,
    expect: Expect,
    word: Word,
    target: bool,
    /// After `for`, `select` or `case`, whose `in` is a keyword.
    head: Option<Expect>,
    heredocs: Vec<Heredoc>,
}

const WRAPPERS: &[&str] = &[
    "sudo",
    "doas",
    "env",
    "exec",
    "nohup",
    "nice",
    "xargs",
    "command",
    "builtin",
    "timeout",
    "caffeinate",
    "stdbuf",
    "setsid",
    "watch",
];

impl<'o, 'a> Shell<'o, 'a> {
    fn new(out: &'o mut Out<'a>, session: bool) -> Self {
        let is_prompt = |line: &str| line.starts_with("$ ") || line.starts_with("% ");
        let mut lines = out.code.lines().filter(|line| !line.trim().is_empty());
        // Sessions are often pasted as plain `bash`; they start with a prompt.
        let console = lines.next().is_some_and(is_prompt) || session && lines.any(is_prompt);
        Self {
            out,
            console,
            nest: Vec::new(),
            expect: Expect::Command,
            word: Word::None,
            target: false,
            head: None,
            heredocs: Vec::new(),
        }
    }

    fn run(mut self) {
        self.line_start();
        while self.out.at < self.out.code.len() {
            let before = (self.out.at, self.nest.len());
            match self.nest.last() {
                Some((Nest::Quote, ..)) => self.quoted(),
                Some((Nest::Brace, ..)) => self.parameter(),
                Some((Nest::Arithmetic(depth), ..)) => {
                    let depth = *depth;
                    self.arithmetic(depth)
                }
                _ => self.code(),
            }
            debug_assert_ne!(before, (self.out.at, self.nest.len()), "no progress");
        }
    }

    fn enter(&mut self, nest: Nest, expect: Expect) {
        self.nest.push((nest, self.expect, self.word));
        self.expect = expect;
        self.word = Word::None;
    }

    fn leave(&mut self) {
        if let Some((_, expect, word)) = self.nest.pop() {
            (self.expect, self.word) = (expect, word);
        }
    }

    /// A word that starts with something else than text still takes its place.
    fn begin_word(&mut self) {
        if self.word != Word::None {
            return;
        }
        self.word = match self.expect {
            _ if self.target => Word::Target,
            Expect::Command | Expect::Wrapped => Word::Command,
            _ => Word::Other,
        };
    }

    fn end_word(&mut self) {
        match self.word {
            Word::None | Word::Assignment => {}
            Word::Target => self.target = false,
            Word::Command => self.expect = Expect::Arguments,
            Word::Other if self.expect == Expect::WrappedValue => self.expect = Expect::Wrapped,
            Word::Other => {}
        }
        self.word = Word::None;
    }

    fn separator(&mut self, length: usize) {
        self.end_word();
        self.target = false;
        self.out.to(self.out.at + length, Token::Operator);
        if self.expect != Expect::Pattern {
            self.expect = Expect::Command;
            self.head = None;
        }
    }

    fn code(&mut self) {
        let out = &mut *self.out;
        let (c, next) = (out.peek(0), out.peek(1));
        match c {
            b'\n' => {
                self.end_word();
                self.target = false;
                self.out.to(self.out.at + 1, Token::Plain);
                if self.expect != Expect::Pattern {
                    self.expect = Expect::Command;
                }
                for heredoc in std::mem::take(&mut self.heredocs) {
                    self.heredoc(&heredoc);
                }
                self.line_start();
            }
            c if is_blank(c) => {
                self.end_word();
                let end = self.out.scan(self.out.at, self.out.code.len(), is_blank);
                self.out.to(end, Token::Plain);
            }
            b'\\' if next == b'\n' => out.to(out.at + 2, Token::Plain),
            b'#' if self.word == Word::None => {
                let end = out.line_end(out.at, out.code.len());
                out.to(end, Token::Comment);
            }
            b'\'' => {
                self.begin_word();
                self.single_quoted(1, false);
            }
            b'"' => {
                self.begin_word();
                self.out.to(self.out.at + 1, Token::String);
                self.enter(Nest::Quote, Expect::Arguments);
            }
            b'$' if next == b' ' && self.expect == Expect::Command && self.word == Word::None => {
                // A prompt that was copied along.
                out.to(out.at + 1, Token::Comment);
            }
            b'$' | b'`' => {
                self.begin_word();
                self.expansion(Token::Plain);
            }
            b'|' | b'&' | b';' => match (c, next) {
                (b'&', b'>') => {
                    let length = 2 + usize::from(out.peek(2) == b'>');
                    self.redirect(length);
                }
                (b';', b';') => {
                    self.separator(if self.out.peek(2) == b'&' { 3 } else { 2 });
                    self.expect = Expect::Pattern;
                }
                (b'|', b'|' | b'&') | (b'&', b'&') | (b';', b'&') => self.separator(2),
                _ => self.separator(1),
            },
            b'<' | b'>' => self.angle(c, next),
            b'(' => self.open_paren(next),
            b')' => {
                self.end_word();
                self.target = false;
                self.out.to(self.out.at + 1, Token::Operator);
                if matches!(self.nest.last(), Some((Nest::Paren, ..))) {
                    self.leave();
                } else {
                    self.expect = Expect::Command;
                }
            }
            _ => self.text(),
        }
    }

    fn open_paren(&mut self, next: u8) {
        if self.word == Word::Assignment {
            // An array.
            self.out.to(self.out.at + 1, Token::Operator);
            self.enter(Nest::Paren, Expect::Arguments);
        } else if next == b')' {
            // The definition of a function.
            self.word = Word::None;
            self.out.to(self.out.at + 2, Token::Operator);
            self.expect = Expect::Command;
        } else if self.expect == Expect::Pattern {
            self.out.to(self.out.at + 1, Token::Operator);
        } else {
            self.end_word();
            // What follows a subshell is no command until there is a separator.
            let inside = if self.expect == Expect::Command {
                self.expect = Expect::Arguments;
                Expect::Command
            } else {
                Expect::Arguments
            };
            if next == b'(' && inside == Expect::Command {
                self.out.to(self.out.at + 2, Token::Operator);
                self.enter(Nest::Arithmetic(0), Expect::Arguments);
            } else {
                self.out.to(self.out.at + 1, Token::Operator);
                self.enter(Nest::Paren, inside);
            }
        }
    }

    fn redirect(&mut self, length: usize) {
        self.end_word();
        self.out.to(self.out.at + length, Token::Operator);
        self.target = true;
    }

    fn angle(&mut self, c: u8, next: u8) {
        if next == b'(' {
            self.begin_word();
            self.out.to(self.out.at + 2, Token::Operator);
            self.enter(Nest::Paren, Expect::Command);
        } else if self.out.starts_with("<<<") {
            self.redirect(3);
        } else if (c, next) == (b'<', b'<') {
            self.end_word();
            self.heredoc_start();
        } else if next == b'&' {
            self.end_word();
            // `>&2` and `>&-` are complete, `>& file` is not.
            let from = self.out.at + 2;
            let end = self.out.scan(from, self.out.code.len(), |b| {
                b.is_ascii_digit() || b == b'-'
            });
            self.out.to(end, Token::Operator);
            self.target = end == from;
        } else {
            let double = matches!((c, next), (b'>', b'>' | b'|') | (b'<', b'>'));
            self.redirect(1 + usize::from(double));
        }
    }

    fn heredoc_start(&mut self) {
        let all = self.out.code.len();
        let indented = self.out.peek(2) == b'-';
        self.out
            .to(self.out.at + 2 + usize::from(indented), Token::Operator);
        let from = self.out.scan(self.out.at, all, |b| b == b' ' || b == b'\t');
        self.out.to(from, Token::Plain);
        let quote = self.out.peek(0);
        let (name, end) = if matches!(quote, b'\'' | b'"') {
            let close = self.out.scan(from + 1, all, |b| b != quote && b != b'\n');
            let closed = self.out.bytes().get(close) == Some(&quote);
            (from + 1..close, close + usize::from(closed))
        } else {
            let end = self.out.scan(from, all, |b| {
                !b.is_ascii_whitespace() && !b"|&;()<>".contains(&b)
            });
            (from..end, end)
        };
        let name = &self.out.code[name];
        if !name.is_empty() {
            self.heredocs.push(Heredoc {
                end: name.replace('\\', ""),
                indented,
                expands: end - from == name.len() && !name.contains('\\'),
            });
        }
        self.out.to(end, Token::Keyword);
    }

    fn heredoc(&mut self, heredoc: &Heredoc) {
        let all = self.out.code.len();
        while self.out.at < all {
            let end = self.out.line_end(self.out.at, all);
            let line = &self.out.code[self.out.at..end];
            let line = line.strip_suffix('\r').unwrap_or(line);
            let line = if heredoc.indented {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if line == heredoc.end {
                self.out.to(end, Token::Keyword);
                // The newline starts the next command.
                self.out.to(end + 1, Token::Plain);
                return;
            }
            while heredoc.expands && self.out.at < end {
                let stop = self.out.scan(self.out.at, end, |b| b != b'$' && b != b'\\');
                self.out.to(stop, Token::String);
                if self.out.at >= end {
                    break;
                }
                let at = self.out.at;
                if self.out.peek(0) == b'\\' {
                    self.out.to((at + 2).min(end), Token::String);
                    continue;
                }
                let variable = match self.out.peek(1) {
                    b'{' => (self.out.scan(at, end, |b| b != b'}') + 1).min(end),
                    _ => self.name_end(at + 1).min(end),
                };
                if variable > at + 1 {
                    self.out.to(variable, Token::Variable);
                } else {
                    self.out.to(at + 1, Token::String);
                }
            }
            self.out.to(end + 1, Token::String);
        }
    }

    /// The end of a variable's name that starts at `from`; `from` if there is none.
    fn name_end(&self, from: usize) -> usize {
        match self.out.bytes().get(from) {
            Some(b) if b.is_ascii_alphabetic() || *b == b'_' => {
                self.out.scan(from, self.out.code.len(), |b| {
                    b.is_ascii_alphanumeric() || b == b'_'
                })
            }
            Some(b) if b.is_ascii_digit() || b"?@#*$!-".contains(b) => from + 1,
            _ => from,
        }
    }

    /// At `$` or a backtick. `otherwise` is for a `$` that means nothing.
    fn expansion(&mut self, otherwise: Token) {
        let at = self.out.at;
        if self.out.peek(0) == b'`' {
            self.out.to(at + 1, Token::Operator);
            if matches!(self.nest.last(), Some((Nest::Backtick, ..))) {
                self.leave();
            } else {
                self.enter(Nest::Backtick, Expect::Command);
            }
            return;
        }
        match self.out.peek(1) {
            b'(' if self.out.peek(2) == b'(' => {
                self.out.to(at + 3, Token::Operator);
                self.enter(Nest::Arithmetic(0), Expect::Arguments);
            }
            b'(' => {
                self.out.to(at + 2, Token::Operator);
                self.enter(Nest::Paren, Expect::Command);
            }
            b'{' => {
                self.out.to(at + 2, Token::Variable);
                self.enter(Nest::Brace, Expect::Arguments);
            }
            b'\'' if otherwise == Token::Plain => self.single_quoted(2, true),
            _ => {
                let end = self.name_end(at + 1);
                if end > at + 1 {
                    self.out.to(end, Token::Variable);
                } else {
                    self.out.to(at + 1, otherwise);
                }
            }
        }
    }

    fn single_quoted(&mut self, opening: usize, escapes: bool) {
        let all = self.out.code.len();
        let mut end = self.out.at + opening;
        loop {
            end = self.out.scan(end, all, |b| b != b'\'' && b != b'\\');
            if end < all && self.out.bytes()[end] == b'\\' {
                end += 1 + usize::from(escapes);
            } else {
                break;
            }
        }
        self.out.to(end + 1, Token::String);
    }

    fn quoted(&mut self) {
        let at = self.out.at;
        match self.out.peek(0) {
            b'"' => {
                self.out.to(at + 1, Token::String);
                self.leave();
            }
            b'\\' => self.out.to(at + 2, Token::String),
            b'$' | b'`' => self.expansion(Token::String),
            _ => {
                let special = |b| matches!(b, b'"' | b'\\' | b'$' | b'`');
                let end = self.out.scan(at, self.out.code.len(), |b| !special(b));
                self.out.to(end, Token::String);
            }
        }
    }

    /// Inside `${...}`.
    fn parameter(&mut self) {
        let at = self.out.at;
        match self.out.peek(0) {
            b'}' => {
                self.out.to(at + 1, Token::Variable);
                self.leave();
            }
            b'"' => {
                self.out.to(at + 1, Token::String);
                self.enter(Nest::Quote, Expect::Arguments);
            }
            b'\\' => self.out.to(at + 2, Token::Variable),
            b'$' | b'`' => self.expansion(Token::Variable),
            _ => {
                let special = |b| matches!(b, b'}' | b'"' | b'\\' | b'$' | b'`');
                let end = self.out.scan(at, self.out.code.len(), |b| !special(b));
                self.out.to(end, Token::Variable);
            }
        }
    }

    fn arithmetic(&mut self, depth: u32) {
        let at = self.out.at;
        let all = self.out.code.len();
        let c = self.out.peek(0);
        match c {
            b'(' | b')' => {
                if c == b')' && depth == 0 {
                    let double = self.out.peek(1) == b')';
                    self.out.to(at + 1 + usize::from(double), Token::Operator);
                    self.leave();
                    return;
                }
                self.out.to(at + 1, Token::Operator);
                if let Some((nest, ..)) = self.nest.last_mut() {
                    *nest = Nest::Arithmetic(if c == b'(' { depth + 1 } else { depth - 1 });
                }
            }
            b'$' | b'`' => self.expansion(Token::Plain),
            c if c.is_ascii_digit() => {
                let end = self.out.scan(at, all, is_word);
                self.out.to(end, Token::Number);
            }
            c if is_word(c) => {
                let end = self.out.scan(at, all, is_word);
                self.out.to(end, Token::Variable);
            }
            c if c.is_ascii_whitespace() => self.out.to(at + 1, Token::Plain),
            _ => self.out.to(at + 1, Token::Operator),
        }
    }

    /// A stretch of ordinary characters: a word or a part of one.
    fn text(&mut self) {
        let all = self.out.code.len();
        let from = self.out.at;
        let mut end = from;
        loop {
            end = self.out.scan(end, all, |b| {
                !b.is_ascii_whitespace() && !b"|&;()<>\"'`$\\".contains(&b)
            });
            // An escaped character belongs to the word, a continued line ends it.
            if end + 1 < all && self.out.bytes()[end] == b'\\' && self.out.bytes()[end + 1] != b'\n'
            {
                end = boundary(self.out.code, end + 2);
            } else {
                break;
            }
        }
        if end == from {
            end = boundary(self.out.code, from + 1);
        }
        let text = &self.out.code[from..end];
        let next = *self.out.bytes().get(end).unwrap_or(&b' ');
        let whole = next.is_ascii_whitespace() || b"|&;()<>".contains(&next);

        if matches!(next, b'<' | b'>') && text.bytes().all(|b| b.is_ascii_digit()) {
            // The descriptor that is redirected.
            self.out.to(end, Token::Operator);
            return;
        }
        if self.word != Word::None {
            let token = match self.word {
                Word::Command => Token::Command,
                _ => Token::Plain,
            };
            self.out.to(end, token);
            return;
        }
        if self.target {
            self.word = Word::Target;
            self.out.to(end, Token::Plain);
            return;
        }
        match self.expect {
            Expect::Pattern if whole && text == "esac" => {
                self.out.to(end, Token::Keyword);
                self.expect = Expect::Arguments;
            }
            Expect::Pattern | Expect::WrappedValue => {
                self.word = Word::Other;
                self.out.to(end, Token::Plain);
            }
            Expect::Command | Expect::Wrapped => self.command_word(text, end, whole),
            Expect::Arguments => self.argument(text, end, whole),
        }
    }

    fn argument(&mut self, text: &str, end: usize, whole: bool) {
        if whole
            && text == "in"
            && let Some(expect) = self.head.take()
        {
            self.out.to(end, Token::Keyword);
            self.expect = expect;
            return;
        }
        self.word = Word::Other;
        if text.len() > 1 && text.starts_with('-') {
            self.flag(text, end);
        } else if whole && is_number(text) {
            self.out.to(end, Token::Number);
        } else if whole && text == "]]" {
            self.out.to(end, Token::Keyword);
        } else {
            self.out.to(end, Token::Plain);
        }
    }

    fn flag(&mut self, text: &str, end: usize) {
        if let Some(equals) = text.find('=') {
            self.out.to(self.out.at + equals, Token::Flag);
            self.out.to(self.out.at + 1, Token::Operator);
        } else {
            self.out.to(end, Token::Flag);
        }
        self.out.to(end, Token::Plain);
    }

    fn command_word(&mut self, text: &str, end: usize, whole: bool) {
        let from = self.out.at;
        if let Some(name) = assigned_name(text) {
            self.word = Word::Assignment;
            self.out.to(from + name, Token::Variable);
            let sign = text[name..].find('=').unwrap_or(0) + 1;
            self.out.to(from + name + sign, Token::Operator);
            let value = &text[name + sign..];
            let token = if whole && is_number(value) {
                Token::Number
            } else {
                Token::Plain
            };
            self.out.to(end, token);
            return;
        }
        if self.expect == Expect::Wrapped {
            if text.len() > 1 && text.starts_with('-') {
                self.flag(text, end);
                // The usual options with a value, such as `sudo -u me` or `xargs -n 1`.
                let letter = text.as_bytes()[1];
                if text.len() == 2 && b"ugpnPILdsk".contains(&letter) {
                    self.expect = Expect::WrappedValue;
                }
                return;
            }
            if text.starts_with(|c: char| c.is_ascii_digit()) {
                // As in `timeout 5m make`.
                self.out.to(end, Token::Number);
                return;
            }
        }
        if whole {
            let (token, expect) = match text {
                "if" | "then" | "else" | "elif" | "while" | "until" | "do" | "time" => {
                    (Token::Keyword, Expect::Command)
                }
                "fi" | "done" | "esac" | "function" | "[[" => (Token::Keyword, Expect::Arguments),
                "for" | "select" => {
                    self.head = Some(Expect::Arguments);
                    (Token::Keyword, Expect::Arguments)
                }
                "case" => {
                    self.head = Some(Expect::Pattern);
                    (Token::Keyword, Expect::Arguments)
                }
                "{" | "}" | "!" => (Token::Operator, Expect::Command),
                _ if WRAPPERS.contains(&text) => (Token::Command, Expect::Wrapped),
                _ => (Token::Command, Expect::Arguments),
            };
            self.out.to(end, token);
            self.expect = expect;
            return;
        }
        if text.starts_with('-') {
            // As after `&&` in `[[ ... ]]`.
            self.word = Word::Other;
            self.expect = Expect::Arguments;
            self.flag(text, end);
            return;
        }
        self.word = Word::Command;
        self.out.to(end, Token::Command);
    }

    /// Skips the output in a pasted session, up to the next prompt.
    fn line_start(&mut self) {
        if !self.console || !self.nest.is_empty() || self.expect == Expect::Pattern {
            return;
        }
        let all = self.out.code.len();
        while self.out.at < all {
            let first = self.out.peek(0);
            if first == b'#' {
                return;
            }
            if matches!(first, b'$' | b'%' | b'>') && self.out.peek(1) == b' ' {
                self.out.to(self.out.at + 2, Token::Comment);
                return;
            }
            let end = self.out.line_end(self.out.at, all);
            self.out.to(end + 1, Token::Plain);
        }
    }
}

/// The length of the name in `NAME=value`, `NAME+=value` or `NAME[1]=value`.
fn assigned_name(text: &str) -> Option<usize> {
    let equals = text.find('=')?;
    let name = text[..equals].strip_suffix('+').unwrap_or(&text[..equals]);
    let plain = name.split('[').next().unwrap_or("");
    let valid = plain.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && plain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && (plain.len() == name.len() || name.ends_with(']'));
    valid.then_some(name.len())
}

// ---------------------------------------------------------------- programming languages

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Other,
    Rust,
    Python,
    Script,
    Json,
    Toml,
    /// Words are only words: nothing but keywords, strings and comments has a colour.
    Words,
}

struct Lang {
    style: Style,
    /// Separated by spaces, with one at either end. Lower case if `any_case`.
    keywords: &'static str,
    /// Those that do not begin with a capital letter, in the same form.
    types: &'static str,
    any_case: bool,
    line_comment: &'static [&'static str],
    block_comment: bool,
    /// Characters that enclose strings.
    quotes: &'static [u8],
}

const RUST: Lang = Lang {
    style: Style::Rust,
    keywords: " as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type union unsafe use where while ",
    types: " bool char f32 f64 i128 i16 i32 i64 i8 isize str u128 u16 u32 u64 u8 usize ",
    any_case: false,
    line_comment: &["//"],
    block_comment: true,
    quotes: b"\"",
};

const SCRIPT: Lang = Lang {
    style: Style::Script,
    keywords: " abstract as async await break case catch class const continue debugger declare default delete do else enum export extends false finally for from function get if implements import in instanceof interface keyof let namespace new null of private protected public readonly return satisfies set static super switch this throw true try type typeof undefined var void while with yield ",
    types: " any boolean never number object string symbol unknown ",
    any_case: false,
    line_comment: &["//"],
    block_comment: true,
    quotes: b"\"'`",
};

const PYTHON: Lang = Lang {
    style: Style::Python,
    keywords: " False None True and as assert async await break case class continue def del elif else except finally for from global if import in is lambda match nonlocal not or pass raise return self try while with yield ",
    types: " bool bytes dict float frozenset int list object set str tuple ",
    any_case: false,
    line_comment: &["#"],
    block_comment: false,
    quotes: b"\"'",
};

const GO: Lang = Lang {
    style: Style::Other,
    keywords: " break case chan const continue default defer else fallthrough false for func go goto if import interface iota map nil package range return select struct switch true type var ",
    types: " any bool byte complex128 complex64 error float32 float64 int int16 int32 int64 int8 rune string uint uint16 uint32 uint64 uint8 uintptr ",
    any_case: false,
    line_comment: &["//"],
    block_comment: true,
    quotes: b"\"'`",
};

const C_LIKE: Lang = Lang {
    style: Style::Other,
    keywords: " abstract auto break case catch class const constexpr continue data default defer delete do else enum explicit extends extern false final finally for fun func guard if implements import in inline interface internal let namespace new nil null nullptr object override package private protected public return self signed sizeof static string struct super switch template this throw throws true try typedef typename union unsigned using val var virtual volatile when where while ",
    types: " bool boolean byte char double float int int16_t int32_t int64_t int8_t long short size_t uint16_t uint32_t uint64_t uint8_t void ",
    any_case: false,
    line_comment: &["//"],
    block_comment: true,
    quotes: b"\"'",
};

const SOLIDITY: Lang = Lang {
    style: Style::Other,
    keywords: " abstract anonymous as assembly break calldata case catch constant constructor continue contract default delete do else emit enum error event external fallback false final for from function global if immutable import indexed interface internal is layout leave let library mapping memory modifier new override payable pragma private public pure receive return returns revert solidity storage struct super switch this throw transient true try type unchecked using view virtual while ",
    types: " address bool byte bytes fixed int string ufixed uint ",
    any_case: false,
    line_comment: &["//"],
    block_comment: true,
    quotes: b"\"'",
};

const SHADER: Lang = Lang {
    style: Style::Other,
    keywords: " attribute break case const continue default discard do else false flat fn for highp if in inout invariant layout let loop lowp mediump out precision return smooth struct switch true uniform var varying while ",
    types: " array atomic bool f32 float i32 int ivec2 ivec3 ivec4 mat2 mat2x2 mat3 mat3x3 mat4 mat4x4 sampler sampler2D sampler3D samplerCube u32 uint uvec2 uvec3 uvec4 vec2 vec3 vec4 void ",
    any_case: false,
    line_comment: &["//"],
    block_comment: true,
    quotes: b"\"",
};

const PROTO: Lang = Lang {
    style: Style::Other,
    keywords: " enum extend extensions false import map max message oneof option optional package public repeated required reserved returns rpc service stream syntax to true weak ",
    types: " bool bytes double fixed32 fixed64 float int32 int64 sfixed32 sfixed64 sint32 sint64 string uint32 uint64 ",
    any_case: false,
    line_comment: &["//"],
    block_comment: true,
    quotes: b"\"'",
};

const DOCKER: Lang = Lang {
    style: Style::Words,
    keywords: " ADD ARG AS CMD COPY ENTRYPOINT ENV EXPOSE FROM HEALTHCHECK LABEL MAINTAINER ONBUILD RUN SHELL STOPSIGNAL USER VOLUME WORKDIR ",
    types: "",
    any_case: false,
    line_comment: &["#"],
    block_comment: false,
    quotes: b"\"'",
};

/// Such as `.gitignore`.
const PATTERNS: Lang = Lang {
    style: Style::Words,
    keywords: "",
    types: "",
    any_case: false,
    line_comment: &["#"],
    block_comment: false,
    quotes: b"",
};

const SQL: Lang = Lang {
    style: Style::Other,
    keywords: " add all alter and any as asc begin between bigint boolean by cascade case check column commit constraint create cross database date default delete desc distinct drop else end except exists explain false foreign from full function grant group having if in index inner insert int integer intersect into is join key left like limit not null numeric offset on or order outer over partition primary references replace returning revoke right rollback select serial set table temporary text then timestamp to transaction trigger true truncate union unique update using values varchar view when where with ",
    types: "",
    any_case: true,
    line_comment: &["--"],
    block_comment: true,
    quotes: b"'\"",
};

const JSON: Lang = Lang {
    style: Style::Json,
    keywords: " true false null ",
    types: "",
    any_case: false,
    line_comment: &["//"],
    block_comment: true,
    quotes: b"\"'",
};

const TOML: Lang = Lang {
    style: Style::Toml,
    keywords: " true false inf nan ",
    types: "",
    any_case: false,
    line_comment: &["#", ";"],
    block_comment: false,
    quotes: b"\"'",
};

impl Lang {
    fn is_keyword(&self, word: &str) -> bool {
        // The longest keyword has eleven letters.
        if word.len() > 16 {
            return false;
        }
        let word = if self.any_case {
            word.to_ascii_lowercase()
        } else {
            word.to_owned()
        };
        self.keywords.contains(&format!(" {word} "))
    }

    /// Whether names say what they are by how they are written.
    fn has_names(&self) -> bool {
        !self.any_case && !matches!(self.style, Style::Json | Style::Toml | Style::Words)
    }

    fn is_type(&self, word: &str) -> bool {
        // `uint256` and `bytes32` of Solidity.
        let base = word.trim_end_matches(|c: char| c.is_ascii_digit());
        let is_sized = matches!(base, "uint" | "int" | "bytes");
        word.len() <= 16
            && (self.types.contains(&format!(" {word} "))
                || is_sized && self.types.contains(&format!(" {base} ")))
    }
}

fn plain_code(out: &mut Out, end: usize, lang: &Lang) {
    // For TOML: how deep inside arrays and tables, where lines do not start with a key.
    let mut depth = 0usize;
    let mut line_start = true;
    while out.at < end {
        let at = out.at;
        let c = out.peek(0);
        if c.is_ascii_whitespace() {
            line_start |= c == b'\n';
            out.to(at + 1, Token::Plain);
            continue;
        }
        let first = std::mem::take(&mut line_start);
        if lang.line_comment.iter().any(|start| out.starts_with(start)) {
            out.to(out.line_end(at, end), Token::Comment);
        } else if lang.block_comment && out.starts_with("/*") {
            out.to(block_comment(out, end, lang.style), Token::Comment);
        } else if first && depth == 0 && lang.style == Style::Toml && toml_line(out, end) {
        } else if let Some(string) = string_end(out, end, lang) {
            let is_key = lang.style == Style::Json && {
                let next = out.scan(string, end, |b| b.is_ascii_whitespace());
                next < end && out.bytes()[next] == b':'
            };
            if is_key {
                out.to(string, Token::Variable);
            } else if lang.style == Style::Script && c == b'`' {
                template(out, string);
            } else {
                out.to(string, Token::String);
            }
        } else if lang.style == Style::Rust && c == b'\'' {
            // A lifetime, as it is no character.
            out.to(out.scan(at + 1, end, is_word), Token::Variable);
        } else if c.is_ascii_digit() {
            out.to(number_end(out, end), Token::Number);
        } else if is_word(c) || c == b'$' && lang.style == Style::Script {
            word(out, end, lang);
        } else if c == b'@' && matches!(lang.style, Style::Python | Style::Script) {
            let name = out.scan(at + 1, end, |b| is_word(b) || b == b'.');
            out.to(name, Token::Command);
        } else {
            match c {
                b'[' | b'{' => depth += 1,
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            let is_operator = b"+-*/%=<>!&|^~?:".contains(&c);
            let token = if is_operator && !matches!(lang.style, Style::Json | Style::Words) {
                Token::Operator
            } else {
                Token::Plain
            };
            out.to(at + 1, token);
        }
    }
}

fn word(out: &mut Out, end: usize, lang: &Lang) {
    let at = out.at;
    let stop = out.scan(at, end, |b| {
        is_word(b) || b == b'$' && lang.style == Style::Script
    });
    let stop = boundary(out.code, stop);
    let byte = |at: usize| *out.bytes().get(at).unwrap_or(&0);
    let next = byte(stop);
    let text = &out.code[at..stop];
    if next == b'!' && lang.style == Style::Rust && byte(stop + 1) != b'=' {
        out.to(stop + 1, Token::Command);
        return;
    }
    let token = if lang.style == Style::Script && is_tag(out, text) {
        Token::Keyword
    } else if lang.has_names() && names_a_value(out, stop, lang) {
        Token::Variable
    } else if lang.is_keyword(text) {
        Token::Keyword
    } else if lang.is_type(text) {
        Token::Type
    } else if next == b'(' && lang.style != Style::Words {
        Token::Command
    } else if lang.has_names() && text.starts_with(|c: char| c.is_ascii_uppercase()) {
        // `MAX_FEE`, but not `T` or `IERC20`.
        let is_constant = text.len() > 1
            && !text.bytes().any(|b| b.is_ascii_lowercase())
            && (text.contains('_') || !text.bytes().any(|b| b.is_ascii_digit()));
        if is_constant {
            Token::Number
        } else {
            Token::Type
        }
    } else {
        Token::Plain
    };
    out.to(stop, token);
}

/// The name in `<div` and `</div`, but not in `a < b` or `Array<string>`.
fn is_tag(out: &Out, name: &str) -> bool {
    if !name.starts_with(|c: char| c.is_ascii_lowercase()) {
        return false;
    }
    let before = &out.bytes()[..out.at];
    before.ends_with(b"</")
        || before
            .strip_suffix(b"<")
            .is_some_and(|before| !before.last().is_some_and(|&b| is_word(b)))
}

/// A field, a parameter or an attribute: `name: x`, `name?: x` or, for a tag, `name="x"`.
fn names_a_value(out: &Out, stop: usize, lang: &Lang) -> bool {
    let rest = &out.bytes()[stop..];
    if lang.style == Style::Script && (rest.starts_with(b"=\"") || rest.starts_with(b"={")) {
        return true;
    }
    let rest = rest.strip_prefix(b"?").unwrap_or(rest);
    let word = &out.code[out.at..stop];
    rest.starts_with(b": ") && !matches!(word, "default" | "else" | "try" | "finally" | "lambda")
}

fn number_end(out: &Out, end: usize) -> usize {
    let mut at = out.at;
    let hex = out.starts_with("0x");
    loop {
        at = out.scan(at, end, |b| b.is_ascii_alphanumeric() || b == b'_');
        let next = |ahead: usize| *out.bytes().get(at + ahead).unwrap_or(&0);
        let exponent = matches!(out.bytes()[at - 1], b'e' | b'E') && !hex;
        let goes_on = match next(0) {
            b'.' => next(1).is_ascii_digit(),
            b'+' | b'-' => exponent && next(1).is_ascii_digit(),
            _ => false,
        };
        if !goes_on || at >= end {
            return at;
        }
        at += 1;
    }
}

fn block_comment(out: &Out, end: usize, style: Style) -> usize {
    if style != Style::Rust {
        return out.after("*/", out.at + 2, end);
    }
    // They nest.
    let bytes = &out.bytes()[..end];
    let mut depth = 1;
    let mut at = out.at + 2;
    while at + 1 < end && depth > 0 {
        match &bytes[at..at + 2] {
            b"/*" => (depth, at) = (depth + 1, at + 2),
            b"*/" => (depth, at) = (depth - 1, at + 2),
            _ => at += 1,
        }
    }
    if depth > 0 { end } else { at }
}

/// The end of the string that starts here, with its prefix if it has one.
fn string_end(out: &Out, end: usize, lang: &Lang) -> Option<usize> {
    let bytes = &out.bytes()[..end];
    let mut at = out.at;
    let mut raw = false;
    match lang.style {
        Style::Rust => {
            let prefix = out.scan(at, end.min(at + 2), |b| matches!(b, b'b' | b'c' | b'r'));
            let hashes = out.scan(prefix, end, |b| b == b'#');
            let is_raw = prefix > at && bytes[prefix - 1] == b'r';
            if is_raw && bytes.get(hashes) == Some(&b'"') {
                let close = format!("\"{}", "#".repeat(hashes - prefix));
                return Some(out.after(&close, hashes + 1, end));
            }
            if prefix == at + 1
                && bytes[at] != b'r'
                && matches!(bytes.get(prefix), Some(b'"' | b'\''))
            {
                at = prefix;
            }
            if bytes.get(at) == Some(&b'\'') {
                return rust_char(out.code, at, end);
            }
        }
        Style::Python => {
            let prefix = out.scan(at, end.min(at + 2), |b| b"rRbBfFuU".contains(&b));
            if matches!(bytes.get(prefix), Some(b'"' | b'\'')) {
                raw = bytes[at..prefix].iter().any(|b| b"rR".contains(b));
                at = prefix;
            }
        }
        _ => {}
    }
    let quote = *bytes.get(at)?;
    // Between tags there may be text, such as `don't`.
    let is_apostrophe = quote == b'\'' && at > 0 && bytes[at - 1].is_ascii_alphanumeric();
    if is_apostrophe && lang.style == Style::Script {
        return None;
    }
    if !lang.quotes.contains(&quote) {
        return None;
    }
    let triple =
        matches!(lang.style, Style::Python | Style::Toml) && bytes[at..].starts_with(&[quote; 3]);
    let many_lines = triple || quote == b'`' || lang.style == Style::Rust;
    raw |=
        quote == b'`' && lang.style != Style::Script || quote == b'\'' && lang.style == Style::Toml;
    at += if triple { 3 } else { 1 };
    while at < end {
        match bytes[at] {
            b'\\' if !raw => at += 2,
            b'\\' if lang.style == Style::Python => at += 2,
            b'\n' if !many_lines => return Some(at),
            b if b == quote && (!triple || bytes[at..].starts_with(&[quote; 3])) => {
                return Some(at + if triple { 3 } else { 1 });
            }
            _ => at += 1,
        }
    }
    Some(end)
}

/// `'x'` and `'\n'`, but not the lifetime `'x`.
fn rust_char(code: &str, at: usize, end: usize) -> Option<usize> {
    let mut chars = code[at + 1..end].char_indices();
    match chars.next()? {
        (_, '\\') => {
            chars.next()?;
            // At most as long as `\u{10ffff}`.
            let (close, _) = chars.take(12).find(|(_, c)| *c == '\'')?;
            Some(at + 1 + close + 1)
        }
        _ => match chars.next()? {
            (close, '\'') => Some(at + 1 + close + 1),
            _ => None,
        },
    }
}

/// A JavaScript template, with what is inserted into it in another colour.
fn template(out: &mut Out, end: usize) {
    while out.at < end {
        let at = out.at;
        let stop = out.scan(at, end, |b| b != b'$' && b != b'\\');
        out.to(stop, Token::String);
        if stop >= end {
            return;
        }
        if out.starts_with("${") {
            out.to(out.after("}", stop, end), Token::Variable);
        } else {
            out.to(
                (stop + 2 - usize::from(out.peek(0) == b'$')).min(end),
                Token::String,
            );
        }
    }
}

/// A `[header]` or the key of `key = value`. False if the line has neither.
fn toml_line(out: &mut Out, end: usize) -> bool {
    let at = out.at;
    if out.peek(0) == b'[' {
        let line = out.line_end(at, end);
        let close = out.scan(at, line, |b| b != b']');
        out.to(out.scan(close, line, |b| b == b']'), Token::Keyword);
        return true;
    }
    let key = out.scan(at, end, |b| {
        is_word(b) || matches!(b, b'-' | b'.' | b'"' | b'\'' | b' ')
    });
    if key == at || out.bytes().get(key) != Some(&b'=') || key >= end {
        return false;
    }
    let blanks = out.bytes()[at..key]
        .iter()
        .rev()
        .take_while(|b| **b == b' ');
    out.to(key - blanks.count(), Token::Variable);
    out.to(key, Token::Plain);
    true
}

// ---------------------------------------------------------------- other formats

fn diff(out: &mut Out, end: usize) {
    while out.at < end {
        let token = match out.peek(0) {
            _ if out.starts_with("+++") || out.starts_with("---") => Token::Comment,
            b'+' => Token::String,
            b'-' => Token::Keyword,
            b'@' => Token::Number,
            b' ' | b'\n' => Token::Plain,
            _ if [
                "diff ",
                "index ",
                "new file",
                "deleted file",
                "rename ",
                "similarity ",
            ]
            .iter()
            .any(|start| out.starts_with(start)) =>
            {
                Token::Comment
            }
            _ => Token::Plain,
        };
        out.to(out.line_end(out.at, end), token);
        out.to(out.at + 1, Token::Plain);
    }
}

fn yaml(out: &mut Out, end: usize) {
    // Deeper lines belong to a text block.
    let mut block: Option<usize> = None;
    while out.at < end {
        let start = out.at;
        let line = out.line_end(start, end);
        let text = out.scan(start, line, is_blank);
        let indent = text - start;
        if text == line {
            out.to(line + 1, Token::Plain);
            continue;
        }
        if block.is_some_and(|outer| indent > outer) {
            out.to(line, Token::String);
            out.to(line + 1, Token::Plain);
            continue;
        }
        out.to(text, Token::Plain);
        if line - text == 3 && (out.starts_with("---") || out.starts_with("...")) {
            out.to(line, Token::Operator);
        }
        while out.peek(0) == b'-' && out.at < line && matches!(out.peek(1), b' ' | b'\n' | 0) {
            out.to(out.at + 1, Token::Operator);
            out.to(out.scan(out.at, line, is_blank), Token::Plain);
        }
        yaml_key(out, line);
        yaml_value(out, line);
        let last = out.code[start..line]
            .trim_end()
            .trim_end_matches(['-', '+']);
        block = (last.ends_with([' ', '|', '>']) && last.ends_with(['|', '>'])).then_some(indent);
        out.to(line + 1, Token::Plain);
    }
}

fn yaml_key(out: &mut Out, line: usize) {
    let at = out.at;
    let bytes = out.bytes();
    let quote = out.peek(0);
    let mut stop = at;
    if matches!(quote, b'"' | b'\'') {
        stop = (out.scan(at + 1, line, |b| b != quote) + 1).min(line);
    }
    while stop < line {
        match bytes[stop] {
            b':' if stop + 1 == line || is_blank(bytes[stop + 1]) => {
                out.to(stop, Token::Variable);
                out.to(stop + 1, Token::Operator);
                return;
            }
            b'#' | b'{' | b'[' => return,
            _ => stop += 1,
        }
    }
}

fn yaml_value(out: &mut Out, line: usize) {
    while out.at < line {
        let at = out.at;
        let c = out.peek(0);
        if is_blank(c) {
            out.to(out.scan(at, line, is_blank), Token::Plain);
            if out.at < line && out.peek(0) == b'#' {
                out.to(line, Token::Comment);
            }
        } else if c == b'#' && at == out.code[..at].rfind('\n').map_or(0, |n| n + 1) {
            out.to(line, Token::Comment);
        } else if matches!(c, b'"' | b'\'') {
            out.to(
                (out.scan(at + 1, line, |b| b != c) + 1).min(line),
                Token::String,
            );
        } else if b"[]{},".contains(&c) {
            out.to(at + 1, Token::Plain);
        } else {
            let stop = out.scan(at, line, |b| !is_blank(b) && !b"[]{},".contains(&b));
            let word = &out.code[at..stop];
            let token = match word {
                "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "~" => Token::Keyword,
                "|" | ">" | "|-" | ">-" | "|+" | ">+" => Token::Operator,
                _ if word.starts_with(['&', '*', '!']) => Token::Variable,
                _ if is_number(word) => Token::Number,
                _ => Token::Plain,
            };
            out.to(stop, token);
        }
    }
}

fn css(out: &mut Out, end: usize) {
    let mut depth = 0u32;
    // At the start of a declaration or rule.
    let mut start = true;
    while out.at < end {
        let at = out.at;
        let c = out.peek(0);
        if c.is_ascii_whitespace() {
            out.to(out.scan(at, end, |b| b.is_ascii_whitespace()), Token::Plain);
            continue;
        }
        if out.starts_with("/*") {
            out.to(out.after("*/", at + 2, end), Token::Comment);
            continue;
        }
        if std::mem::take(&mut start) {
            let stop = out.scan(at, end, |b| !b"{};".contains(&b));
            let is_rule = out.bytes().get(stop) == Some(&b'{') && stop < end;
            let name = out.scan(at, stop, |b| is_word(b) || matches!(b, b'-' | b'@' | b'$'));
            if c == b'@' {
                out.to(name, Token::Keyword);
                continue;
            }
            if is_rule {
                out.to(stop, Token::Command);
                continue;
            }
            if depth > 0 && name > at {
                out.to(name, Token::Variable);
                continue;
            }
        }
        match c {
            b'{' | b'}' | b';' => {
                match c {
                    b'{' => depth += 1,
                    b'}' => depth = depth.saturating_sub(1),
                    _ => {}
                }
                out.to(at + 1, Token::Plain);
                start = true;
            }
            b'"' | b'\'' => {
                let stop = out.scan(at + 1, end, |b| b != c && b != b'\n');
                out.to((stop + 1).min(end), Token::String);
            }
            b'#' => out.to(out.scan(at + 1, end, is_word), Token::Number),
            c if c.is_ascii_digit() => out.to(
                out.scan(at, end, |b| is_word(b) || b == b'.' || b == b'%'),
                Token::Number,
            ),
            c if is_word(c) || matches!(c, b'-' | b'$') => {
                let stop = out.scan(at + 1, end, |b| is_word(b) || b == b'-');
                let token = match out.bytes().get(stop) {
                    _ if out.starts_with("--") || c == b'$' => Token::Variable,
                    Some(b'(') => Token::Command,
                    _ => Token::Plain,
                };
                out.to(stop, token);
            }
            b'!' => out.to(out.scan(at + 1, end, is_word), Token::Keyword),
            _ => out.to(at + 1, Token::Plain),
        }
    }
}

fn html(out: &mut Out, end: usize) {
    while out.at < end {
        let at = out.at;
        let next = out.peek(1);
        if out.peek(0) != b'<' {
            out.to(out.scan(at, end, |b| b != b'<'), Token::Plain);
        } else if out.starts_with("<!--") {
            out.to(out.after("-->", at + 4, end), Token::Comment);
        } else if matches!(next, b'!' | b'?') {
            out.to(out.after(">", at, end), Token::Comment);
        } else if next == b'/' || next.is_ascii_alphabetic() {
            tag(out, end);
        } else {
            out.to(at + 1, Token::Plain);
        }
    }
}

fn tag(out: &mut Out, end: usize) {
    let closing = out.peek(1) == b'/';
    out.to(out.at + 1 + usize::from(closing), Token::Operator);
    let from = out.at;
    let is_name = |b| is_word(b) || matches!(b, b'-' | b':' | b'.');
    out.to(out.scan(from, end, is_name), Token::Keyword);
    let name = out.code[from..out.at].to_ascii_lowercase();
    let mut value = false;
    while out.at < end {
        let at = out.at;
        let c = out.peek(0);
        match c {
            b'>' => {
                out.to(at + 1, Token::Operator);
                break;
            }
            b'<' => return,
            b'"' | b'\'' => {
                out.to(
                    (out.scan(at + 1, end, |b| b != c) + 1).min(end),
                    Token::String,
                );
                value = false;
            }
            b'=' | b'/' => {
                out.to(at + 1, Token::Operator);
                value = c == b'=';
            }
            c if c.is_ascii_whitespace() => out.to(at + 1, Token::Plain),
            _ => {
                let stop = out.scan(at + 1, end, |b| {
                    !b.is_ascii_whitespace() && !b"<>=\"'/".contains(&b)
                });
                let token = if value {
                    Token::String
                } else {
                    Token::Variable
                };
                out.to(stop, token);
                value = false;
            }
        }
    }
    let close = match name.as_str() {
        "script" if !closing => "</script",
        "style" if !closing => "</style",
        _ => return,
    };
    let rest = out.after(close, out.at, end);
    // At the end of the code if it is not closed.
    let inside = if out.code[..rest].ends_with(close) {
        rest - close.len()
    } else {
        end
    };
    if name == "script" {
        plain_code(out, inside, &SCRIPT);
    } else {
        css(out, inside);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LANGS: &[&str] = &[
        "bash",
        "console",
        "rust",
        "ts",
        "python",
        "go",
        "c",
        "sql",
        "json",
        "toml",
        "yaml",
        "css",
        "html",
        "diff",
        "sol",
        "glsl",
        "proto",
        "dockerfile",
        "makefile",
        "env",
        "gitignore",
        "unknown",
        "",
    ];

    /// Marks every token that is not plain with its first letter: `C(ls) F(-l)`.
    fn show(lang: &str, code: &str) -> String {
        highlight(lang, code)
            .into_iter()
            .map(|(token, text)| {
                let mark = match token {
                    Token::Plain => return text,
                    Token::Command => 'C',
                    Token::Flag => 'F',
                    Token::String => 'S',
                    Token::Variable => 'V',
                    Token::Operator => 'O',
                    Token::Keyword => 'K',
                    Token::Type => 'T',
                    Token::Number => 'N',
                    Token::Comment => 'H',
                };
                format!("{mark}\u{ab}{text}\u{bb}")
            })
            .collect()
    }

    fn check(lang: &str, cases: &[(&str, &str)]) {
        for (code, expected) in cases {
            assert_eq!(show(lang, code), *expected, "{lang}: {code}");
        }
    }

    #[test]
    fn shell_commands_and_flags() {
        check(
            "bash",
            &[
                ("ls -la src", "C«ls» F«-la» src"),
                (
                    "a | b && c || d; e & f",
                    "C«a» O«|» C«b» O«&&» C«c» O«||» C«d»O«;» C«e» O«&» C«f»",
                ),
                ("x\ny", "C«x»\nC«y»"),
                ("a \\\n  --b c", "C«a» \\\n  F«--b» c"),
                (
                    "cargo test --jobs=4 -- x",
                    "C«cargo» test F«--jobs»O«=»4 F«--» x",
                ),
                ("head -n 20 f1", "C«head» F«-n» N«20» f1"),
                ("./run.sh; /bin/ls", "C«./run.sh»O«;» C«/bin/ls»"),
                ("a\\ b c", "C«a\\ b» c"),
            ],
        );
    }

    #[test]
    fn shell_assignments_and_wrappers() {
        check(
            "sh",
            &[
                ("A=1 B=x make all", "V«A»O«=»N«1» V«B»O«=»x C«make» all"),
                ("P=\"$HOME/x\" run", "V«P»O«=»S«\"»V«$HOME»S«/x\"» C«run»"),
                ("X=$(date +%s)", "V«X»O«=$(»C«date» +%sO«)»"),
                ("a=(1 b)\nls", "V«a»O«=(»N«1» bO«)»\nC«ls»"),
                ("sudo -u bob ls -l", "C«sudo» F«-u» bob C«ls» F«-l»"),
                (
                    "env A=b nohup make -k",
                    "C«env» V«A»O«=»b C«nohup» C«make» F«-k»",
                ),
                ("timeout 5m cargo b", "C«timeout» N«5m» C«cargo» b"),
                (
                    "f | xargs -n 1 rm -f",
                    "C«f» O«|» C«xargs» F«-n» 1 C«rm» F«-f»",
                ),
                ("echo A=1", "C«echo» A=1"),
            ],
        );
    }

    #[test]
    fn shell_quotes_and_expansions() {
        check(
            "bash",
            &[
                (
                    "echo 'a $b' \"c $d\"",
                    "C«echo» S«'a $b'» S«\"c »V«$d»S«\"»",
                ),
                (r#"echo "a\"b" c"#, r#"C«echo» S«"a\"b"» c"#),
                (r"echo 'a\' b", r"C«echo» S«'a\'» b"),
                (r"echo $'a\'b' c", r"C«echo» S«$'a\'b'» c"),
                (
                    "echo \"$(git log -1)\" x",
                    "C«echo» S«\"»O«$(»C«git» log F«-1»O«)»S«\"» x",
                ),
                ("echo `pwd` x", "C«echo» O«`»C«pwd»O«`» x"),
                (
                    "echo ${A:-\"$B\"} $? $1x",
                    "C«echo» V«${A:-»S«\"»V«$B»S«\"»V«}» V«$?» V«$1»x",
                ),
                ("echo $((n + 2)) y", "C«echo» O«$((»V«n» O«+» N«2»O«))» y"),
                ("$HOME/bin/x -a", "V«$HOME»C«/bin/x» F«-a»"),
                ("\"$X\" -a", "S«\"»V«$X»S«\"» F«-a»"),
                ("echo \"5$\" $", "C«echo» S«\"5$\"» $"),
            ],
        );
    }

    #[test]
    fn shell_comments_and_redirections() {
        check(
            "zsh",
            &[
                ("# a b\nls # c", "H«# a b»\nC«ls» H«# c»"),
                ("echo a#b", "C«echo» a#b"),
                ("a > out 2>&1", "C«a» O«>» out O«2>&1»"),
                ("a 2>/dev/null | b", "C«a» O«2>»/dev/null O«|» C«b»"),
                ("> f ls -l", "O«>» f C«ls» F«-l»"),
                ("a &>> log < in", "C«a» O«&>>» log O«<» in"),
                ("cat <<< \"$x\"", "C«cat» O«<<<» S«\"»V«$x»S«\"»"),
                ("diff <(ls a) b", "C«diff» O«<(»C«ls» aO«)» b"),
            ],
        );
    }

    #[test]
    fn shell_heredocs() {
        check(
            "bash",
            &[
                (
                    "cat <<EOF > f\nhi $A \\$B ${C}\nEOF\nls -l",
                    "C«cat» O«<<»K«EOF» O«>» f\nS«hi »V«$A»S« \\$B »V«${C}»S«\n»K«EOF»\nC«ls» F«-l»",
                ),
                (
                    "cat <<'E' | wc\n$A\nE\nls",
                    "C«cat» O«<<»K«'E'» O«|» C«wc»\nS«$A\n»K«E»\nC«ls»",
                ),
                (
                    "a <<-X\n\tb\n\tX\nc",
                    "C«a» O«<<-»K«X»\nS«\tb\n»K«\tX»\nC«c»",
                ),
                (
                    "g -m \"$(cat <<'E'\nit's\nE\n)\" && p",
                    "C«g» F«-m» S«\"»O«$(»C«cat» O«<<»K«'E'»\nS«it's\n»K«E»\nO«)»S«\"» O«&&» C«p»",
                ),
                ("cat <<E\nnever closed", "C«cat» O«<<»K«E»\nS«never closed»"),
            ],
        );
    }

    #[test]
    fn shell_control_flow() {
        check(
            "bash",
            &[
                (
                    "for f in a b; do rm $f; done",
                    "K«for» f K«in» a bO«;» K«do» C«rm» V«$f»O«;» K«done»",
                ),
                (
                    "if [[ -f x ]]; then y; else z; fi",
                    "K«if» K«[[» F«-f» x K«]]»O«;» K«then» C«y»O«;» K«else» C«z»O«;» K«fi»",
                ),
                (
                    "case $x in\n a|b) go;;\n *) no ;;\nesac\nls",
                    "K«case» V«$x» K«in»\n aO«|»bO«)» C«go»O«;;»\n *O«)» C«no» O«;;»\nK«esac»\nC«ls»",
                ),
                ("f() { ls; }", "C«f»O«()» O«{» C«ls»O«;» O«}»"),
                ("(cd a && ls) | b", "O«(»C«cd» a O«&&» C«ls»O«)» O«|» C«b»"),
                ("! a", "O«!» C«a»"),
                ("echo if in", "C«echo» if in"),
            ],
        );
    }

    #[test]
    fn shell_sessions() {
        check(
            "console",
            &[
                (
                    "$ ls -l\ntotal 0\n$ pwd",
                    "H«$ »C«ls» F«-l»\ntotal 0\nH«$ »C«pwd»",
                ),
                ("ls -l", "C«ls» F«-l»"),
                ("out\n$ a \\\n> -b\nout", "out\nH«$ »C«a» \\\nO«>» -b\nout"),
            ],
        );
        check("bash", &[("$ ls\nfile one", "H«$ »C«ls»\nfile one")]);
    }

    #[test]
    fn programming_languages() {
        check(
            "rust",
            &[
                (
                    "let a: &'a str = \"x\\\"\"; // c",
                    "K«let» V«a»O«:» O«&»V«'a» T«str» O«=» S«\"x\\\"\"»; H«// c»",
                ),
                (
                    "println!(\"{}\", f(1.5e-3))",
                    "C«println!»(S«\"{}\"», C«f»(N«1.5e-3»))",
                ),
                (
                    "r#\"a\"b\"# 'x' '\\'' 0..9",
                    "S«r#\"a\"b\"#» S«'x'» S«'\\''» N«0»..N«9»",
                ),
                ("/* a /* b */ c */ x", "H«/* a /* b */ c */» x"),
                ("a != b'c'", "a O«!=» S«b'c'»"),
                ("'\u{e9}' \u{e9}t\u{e9}()", "S«'\u{e9}'» C«\u{e9}t\u{e9}»()"),
            ],
        );
        check(
            "js",
            &[
                (
                    "const x = `a ${b} c`",
                    "K«const» x O«=» S«`a »V«${b}»S« c`»",
                ),
                ("it('x', () => 1)", "C«it»(S«'x'», () O«=>» N«1»)"),
                ("'open\nnext", "S«'open»\nnext"),
            ],
        );
        check(
            "python",
            &[
                ("@a.b\ndef f(x):", "C«@a.b»\nK«def» C«f»(x)O«:»"),
                (
                    "s = f\"\"\"a\n\"b\"\"\" # c",
                    "s O«=» S«f\"\"\"a\n\"b\"\"\"» H«# c»",
                ),
            ],
        );
        check(
            "go",
            &[(
                "func main() { x := `a\n` }",
                "K«func» C«main»() { x O«:=» S«`a\n`» }",
            )],
        );
        check(
            "sql",
            &[(
                "SELECT 'it''s' from t -- c",
                "K«SELECT» S«'it''s'» K«from» t H«-- c»",
            )],
        );
    }

    #[test]
    fn names_say_what_they_are() {
        check(
            "sol",
            &[
                (
                    "function f(address to, uint256 n) external returns (bytes32);",
                    "K«function» C«f»(T«address» to, T«uint256» n) K«external» K«returns» (T«bytes32»);",
                ),
                (
                    "mapping(address => Pool) pools; // x",
                    "K«mapping»(T«address» O«=>» T«Pool») pools; H«// x»",
                ),
                ("MAX_FEE = 1e18", "N«MAX_FEE» O«=» N«1e18»"),
                ("IERC20 t;", "T«IERC20» t;"),
            ],
        );
        check(
            "tsx",
            &[
                (
                    "<div className=\"a\">don't</div>",
                    "O«<»K«div» V«className»O«=»S«\"a\"»O«>»don'tO«</»K«div»O«>»",
                ),
                (
                    "a?: Map<string, X>",
                    "V«a»O«?:» T«Map»O«<»T«string», T«X»O«>»",
                ),
                ("i<n ? a : b", "iO«<»n O«?» a O«:» b"),
            ],
        );
        check("rust", &[("x: Vec<u8>", "V«x»O«:» T«Vec»O«<»T«u8»O«>»")]);
        check(
            "python",
            &[("if x:\n  y: int", "K«if» xO«:»\n  V«y»O«:» T«int»")],
        );
        check(
            "dockerfile",
            &[(
                "FROM a:1 AS b\nRUN npm run x",
                "K«FROM» a:N«1» K«AS» b\nK«RUN» npm run x",
            )],
        );
        check("gitignore", &[("# a\n/b/*.c", "H«# a»\n/b/*.c")]);
        check("env", &[("A=\"b\" # c", "V«A»O«=»S«\"b\"» H«# c»")]);
    }

    #[test]
    fn languages_of_files() {
        for (path, lang) in [
            ("src/a.rs", "rs"),
            ("/x.d/run.test.TSX", "tsx"),
            ("/x.d/LICENSE", ""),
            ("/x.d/Makefile", "makefile"),
            ("Dockerfile.dev", "dockerfile"),
            (".env.example", "env"),
            ("config.toml.example", "toml"),
            ("Cargo.lock", "toml"),
            (".gitignore", "gitignore"),
        ] {
            assert_eq!(file_language(path), lang, "{path}");
        }
    }

    #[test]
    fn data_formats() {
        check(
            "json",
            &[(
                "{\"a\" : [1, \"b\", null]}",
                "{V«\"a\"» : [N«1», S«\"b\"», K«null»]}",
            )],
        );
        check(
            "toml",
            &[(
                "[a.b] # c\nk = 1\nx = [\n  \"a=b\",\n]\ny.z=true",
                "K«[a.b]» H«# c»\nV«k» O«=» N«1»\nV«x» O«=» [\n  S«\"a=b\"»,\n]\nV«y.z»O«=»K«true»",
            )],
        );
        check(
            "yaml",
            &[
                (
                    "# c\na: 1 # d\nb:\n  - c: \"x: y\"\n  - http://x",
                    "H«# c»\nV«a»O«:» N«1» H«# d»\nV«b»O«:»\n  O«-» V«c»O«:» S«\"x: y\"»\n  O«-» http://x",
                ),
                (
                    "run: |\n  a: b\n\n  c\nd: yes",
                    "V«run»O«:» O«|»\nS«  a: b»\n\nS«  c»\nV«d»O«:» K«yes»",
                ),
            ],
        );
        check(
            "css",
            &[(
                "@media (x) { a:hover { color: var(--b, #fff); } }",
                "K«@media» (x) { C«a:hover »{ V«color»: C«var»(V«--b», N«#fff»); } }",
            )],
        );
        check(
            "html",
            &[(
                "<!-- c --><a href=\"x\" b>t</a><script>let a</script>",
                "H«<!-- c -->»O«<»K«a» V«href»O«=»S«\"x\"» V«b»O«>»tO«</»K«a»O«><»K«script»O«>»K«let» aO«</»K«script»O«>»",
            )],
        );
        check(
            "diff",
            &[(
                "--- a\n+++ b\n@@ -1 +1 @@\n-x\n+y\n z",
                "H«--- a»\nH«+++ b»\nN«@@ -1 +1 @@»\nK«-x»\nS«+y»\n z",
            )],
        );
    }

    #[test]
    fn html_is_escaped_inside_every_token() {
        assert_eq!(
            to_html("bash", "echo \"<b>&'\" <x"),
            "<span class=\"tk-command\">echo</span> \
             <span class=\"tk-string\">&quot;&lt;b&gt;&amp;&#39;&quot;</span> \
             <span class=\"tk-operator\">&lt;</span>x"
        );
        let evil = "<img src=x onerror=\"alert(1)\"></span><script>'\"";
        for lang in LANGS {
            for code in [evil.to_owned(), format!("# {evil}"), format!("\"{evil}")] {
                let html = to_html(lang, &code);
                let bare = strip_spans(&html);
                assert_eq!(bare, escape(&code), "{lang}");
            }
        }
    }

    /// Removes exactly the tags that [`to_html`] writes.
    fn strip_spans(html: &str) -> String {
        let mut bare = html.replace("</span>", "");
        for class in [
            "command", "flag", "string", "variable", "operator", "keyword", "type", "number",
            "comment",
        ] {
            bare = bare.replace(&format!("<span class=\"tk-{class}\">"), "");
        }
        bare
    }

    #[test]
    fn long_code_stays_plain() {
        let code = "ls -l\n".repeat(MAX_BYTES / 6 + 1);
        assert_eq!(highlight("bash", &code), [(Token::Plain, code.clone())]);
        assert!(highlight("bash", &code[..MAX_BYTES]).len() > 1);
        assert!(highlight("bash", "").is_empty());
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    /// Pieces that open, close and escape things, in random order.
    #[test]
    fn any_input_comes_out_unchanged() {
        const PIECES: &[&str] = &[
            "\"",
            "'",
            "`",
            "\\",
            "$",
            "${",
            "}",
            "$(",
            "$((",
            ")",
            "))",
            "(",
            "((",
            "{",
            "[",
            "]",
            "<<",
            "<<-",
            "<<<",
            "EOF",
            "<<'EOF'",
            "\n",
            "\nEOF\n",
            "\r\n",
            " ",
            "\t",
            "#",
            "//",
            "/*",
            "*/",
            "--",
            "-",
            "-x",
            "--y=",
            "=",
            "+=",
            "A=",
            "a",
            "sudo",
            "case",
            "in",
            "esac",
            "for",
            ";;",
            ";",
            "|",
            "&",
            "&>",
            ">&",
            "2>",
            "<(",
            "<",
            ">",
            "</",
            "<!--",
            "-->",
            "<script>",
            "</script>",
            "<style>",
            "r#\"",
            "\"#",
            "b'",
            "\"\"\"",
            "'''",
            "`${",
            "@",
            "@@",
            "+",
            "+++",
            ":",
            ": ",
            "- ",
            "|\n  ",
            "0x",
            "1e",
            "1.",
            ".5",
            "1e+",
            "!",
            "%",
            "\u{e9}",
            "\u{1f600}",
            "\u{0}",
            "\u{2028}",
            "a\u{301}",
            "~",
            ",",
            ".",
            "$ ",
            "% ",
            "> ",
        ];
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        for round in 0..40_000 {
            let count = 1 + random.below(24);
            let code: String = (0..count)
                .map(|_| PIECES[random.below(PIECES.len())])
                .collect();
            let lang = LANGS[round % LANGS.len()];
            let tokens = highlight(lang, &code);
            let joined: String = tokens.iter().map(|(_, text)| text.as_str()).collect();
            assert_eq!(joined, code, "{lang}");
            assert!(tokens.iter().all(|(_, text)| !text.is_empty()));
            assert!(tokens.windows(2).all(|pair| pair[0].0 != pair[1].0));
        }
    }

    /// Repeating an opening piece must neither recurse nor look ahead again and again.
    #[test]
    fn hostile_input_takes_linear_time() {
        let started = std::time::Instant::now();
        for piece in [
            "$(",
            "\"$(",
            "${",
            "`",
            "((",
            "$((",
            "(",
            "<<A\n",
            "<<A ",
            "\\",
            "'",
            "\"",
            "a=",
            "a[",
            "{",
            "[",
            "/*",
            "r#",
            "r#\"",
            "'a",
            "\"a\" ",
            "k ",
            "k: ",
            "a:",
            "<a ",
            "<script>",
            "<style>",
            "<!--",
            "<",
            "-",
            "- ",
            "1e",
            "1.",
            "@",
            "#",
            "$",
            "`${",
            "\n",
            " ",
            "a",
            "case x in ",
            "|\n ",
            "\u{1f600}",
        ] {
            let code = piece.repeat(MAX_BYTES / piece.len());
            for lang in LANGS {
                let length: usize = spans(lang, &code, MAX_BYTES)
                    .iter()
                    .map(|(_, text)| text.len())
                    .sum();
                assert_eq!(length, code.len());
            }
        }
        // About a second without optimisation; quadratic code takes minutes.
        assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
    }
}
