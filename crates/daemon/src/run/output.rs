//! What a command has printed, as plain lines: for the parsers, and for a prompt.

/// Longer ones are of no use to anybody.
const MAX_LINE: usize = 2_000;
/// How much of the part around the first error is kept when all is too long.
const FIRST_PART: usize = 2_500;
const BEFORE_FIRST: usize = 2;

/// The lines as they are left on the screen: without colours, and of a line that was drawn
/// again and again only the last state.
pub fn lines(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = Vec::new();
    let mut line = String::new();
    // The cursor is at the start of a line that has text, which the next character replaces.
    let mut returned = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => {
                lines.push(std::mem::take(&mut line));
                returned = false;
            }
            '\r' => returned = true,
            '\u{8}' => {
                line.pop();
            }
            '\u{1b}' => match escape(&mut chars) {
                Escape::ClearLine => line.clear(),
                Escape::ClearScreen => {
                    lines.clear();
                    line.clear();
                }
                Escape::Other => {}
            },
            c if c != '\t' && is_unseen(c) => {}
            c => {
                if std::mem::take(&mut returned) {
                    line.clear();
                }
                if line.len() < MAX_LINE {
                    line.push(c);
                }
            }
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    for line in &mut lines {
        line.truncate(line.trim_end().len());
    }
    lines
}

/// Control characters, and those that hide text or change its order.
pub fn is_unseen(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

enum Escape {
    ClearLine,
    ClearScreen,
    Other,
}

fn escape(chars: &mut std::iter::Peekable<std::str::Chars>) -> Escape {
    match chars.next_if(|c| *c != '\n') {
        Some('[') => {
            let mut params = String::new();
            // Something that is not a sequence must not swallow the rest.
            while let Some(c) = chars.next_if(|c| (' '..='~').contains(c)) {
                if ('@'..='~').contains(&c) {
                    return match (c, params.as_str()) {
                        ('J', "2" | "3") => Escape::ClearScreen,
                        ('K', "2") => Escape::ClearLine,
                        _ => Escape::Other,
                    };
                }
                params.push(c);
            }
            Escape::Other
        }
        Some(']' | 'P' | 'X' | '^' | '_') => {
            while let Some(c) = chars.next_if(|c| *c != '\n') {
                if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                    break;
                }
            }
            Escape::Other
        }
        Some(' '..='/') => {
            chars.next();
            Escape::Other
        }
        Some('c') => Escape::ClearScreen,
        _ => Escape::Other,
    }
}

/// Without what looks like a secret, as for the checks of a Brain board.
pub fn redacted(lines: &[String]) -> Vec<String> {
    let mut in_key = false;
    let mut kept = Vec::with_capacity(lines.len());
    for line in lines {
        let begins = line.contains("-----BEGIN") && line.contains("PRIVATE KEY");
        let ends = line.contains("-----END");
        // One for one, so that the numbers of the lines stay.
        if begins || in_key || is_secret(line) {
            kept.push("[sensitive line omitted]".into());
        } else {
            kept.push(crate::changes::git::redact(line));
        }
        in_key = (in_key || begins) && !ends;
    }
    kept
}

fn is_secret(line: &str) -> bool {
    const STARTS: [&str; 9] = [
        "AKIA", "ASIA", "gho_", "ghs_", "glpat-", "npm_", "xoxb-", "xoxp-", "sk_live_",
    ];
    let words = |c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    let is_key = |word: &str| {
        let has = |start: &str| word.starts_with(start) && word.len() >= start.len() + 12;
        STARTS.iter().any(|start| has(start))
    };
    if line.split(words).any(is_key) {
        return true;
    }
    // What compilers say about a program is no secret.
    let line = line.to_ascii_lowercase().replace("unexpected token", "");
    crate::brain::planning::sensitive(&line) || line.contains("authorization:")
}

/// At most about `limit` bytes: all of it, or else the first error and the end.
pub fn excerpt(lines: &[String], first_error: Option<usize>, limit: usize) -> String {
    let blank = |line: &&String| line.trim().is_empty();
    let skipped = lines.iter().take_while(blank).count();
    let end = lines.len() - lines[skipped..].iter().rev().take_while(blank).count();
    let size = |lines: &[String]| lines.iter().map(|line| line.len() + 1).sum::<usize>();
    let lines = &lines[skipped..end];
    if size(lines) <= limit {
        return lines.join("\n");
    }
    let first = first_error.map(|at| at.saturating_sub(skipped).min(lines.len()));
    let first = first.or_else(|| lines.iter().position(|line| tells_error(line)));
    let from = first.unwrap_or_default().saturating_sub(BEFORE_FIRST);
    let room = FIRST_PART.min(limit / 2);
    let to = from + fitting(lines[from..].iter(), room);
    let tail = fitting(lines[to..].iter().rev(), limit - room);
    let tail = lines.len() - tail;
    let left_out = |count: usize| match count {
        0 => None,
        1 => Some("[... 1 line left out ...]".to_owned()),
        count => Some(format!("[... {count} lines left out ...]")),
    };
    let mut parts = Vec::new();
    parts.extend(left_out(from));
    parts.extend_from_slice(&lines[from..to]);
    parts.extend(left_out(tail - to));
    parts.extend_from_slice(&lines[tail..]);
    parts.join("\n")
}

fn fitting<'a>(lines: impl Iterator<Item = &'a String>, limit: usize) -> usize {
    let mut size = 0;
    lines
        .take_while(|line| {
            size += line.len() + 1;
            size <= limit
        })
        .count()
}

fn tells_error(line: &str) -> bool {
    let line = line.to_ascii_lowercase();
    [
        "error",
        "fatal",
        "failed",
        "panicked",
        "traceback",
        "exception",
    ]
    .iter()
    .any(|word| line.contains(word))
}

/// A block that nothing in `text` can close.
pub fn fenced(text: &str, language: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}{language}\n{text}\n{fence}")
}

/// The port of the last local address, such as `http://localhost:5173/`.
pub fn local_port(lines: &[String]) -> Option<u16> {
    const HOSTS: [&str; 4] = ["localhost:", "127.0.0.1:", "0.0.0.0:", "[::1]:"];
    lines.iter().rev().find_map(|line| {
        let (_, rest) = line.split_once("http://").or(line.split_once("https://"))?;
        let rest = HOSTS.iter().find_map(|host| rest.strip_prefix(host))?;
        let digits = rest.find(|c: char| !c.is_ascii_digit());
        let port = rest[..digits.unwrap_or(rest.len())].parse().ok()?;
        (port != 0).then_some(port)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(raw: &str) -> String {
        lines(raw.as_bytes()).join("\n")
    }

    #[test]
    fn only_what_stays_on_the_screen() {
        assert_eq!(text("\x1b[1;31merror\x1b[0m: no\r\n"), "error: no");
        assert_eq!(text("10%\r50%\r100%\r\nok"), "100%\nok");
        assert_eq!(text("Building [=> ]\r\x1b[KDone\r\n"), "Done");
        assert_eq!(text("a\x1b]8;;http://x\x1b\\link\x1b]8;;\x07 b"), "alink b");
        assert_eq!(text("old\n\x1b[2J\x1b[3J\x1b[Hnew"), "new");
        assert_eq!(text("old\n\x1bcnew"), "new");
        assert_eq!(text("a\u{202e}b\u{200b}c\0\x07\td"), "abc\td");
        assert_eq!(text("cut \x1b[31\nnext"), "cut\nnext");
    }

    #[test]
    fn secrets_go() {
        let kept = redacted(&lines(
            b"get https://me:hunter2@host/x\nAPI_KEY=abc\n\
              error: unexpected token: `}`\naws AKIA\x41BCDEFGHIJKLMNOP\n\
              -----BEGIN RSA PRIVATE KEY-----\nMIIabc\n-----END RSA PRIVATE KEY-----\nend",
        ));
        let gone = "[sensitive line omitted]";
        assert_eq!(
            kept,
            [
                "get https://host/x",
                gone,
                "error: unexpected token: `}`",
                gone,
                gone,
                gone,
                gone,
                "end"
            ]
        );
    }

    #[test]
    fn long_output_keeps_the_first_error_and_the_end() {
        let mut all: Vec<String> = (0..2_000).map(|n| format!("line {n}")).collect();
        all[700] = "error: the first".into();
        all[1_999] = "2 errors".into();
        let short = excerpt(&all, None, 4_000);
        assert!(short.len() < 4_200, "{}", short.len());
        assert!(short.starts_with("[... 698 lines left out ...]\nline 698\nline 699\nerror: the"));
        assert!(short.ends_with("line 1998\n2 errors"));
        assert_eq!(excerpt(&all[..3], None, 4_000), "line 0\nline 1\nline 2");
        assert_eq!(excerpt(&[], None, 10), "");
        assert_eq!(excerpt(&["".into(), " ".into()], None, 10), "");
    }

    #[test]
    fn fences_are_longer_than_any_inside() {
        assert_eq!(fenced("a", "text"), "```text\na\n```");
        assert_eq!(fenced("a\n````\nb", ""), "`````\na\n````\nb\n`````");
    }

    #[test]
    fn ports() {
        let port = |text: &str| local_port(&lines(text.as_bytes()));
        assert_eq!(
            port("  Local:   http://localhost:\x1b[1m5173\x1b[22m/"),
            Some(5173)
        );
        assert_eq!(port("Serving on http://0.0.0.0:8000/ ..."), Some(8000));
        assert_eq!(port("see https://example.com:443/ or localhost"), None);
    }
}
