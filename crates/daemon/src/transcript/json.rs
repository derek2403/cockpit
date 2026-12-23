//! JSON parsing that forgives what JavaScript writes and strict parsers refuse.

use std::{borrow::Cow, fs::File, io, path::Path};

use serde::de::DeserializeOwned;

use super::lines::{self, LineClass};

/// Parses one line written by Claude Code. JavaScript may cut a string inside a surrogate
/// pair and then writes a lone `\ud83d`, which would otherwise cost the whole line.
pub fn parse<T: DeserializeOwned>(line: &[u8]) -> serde_json::Result<T> {
    serde_json::from_slice(line).or_else(|error| match repair_surrogates(line) {
        Cow::Owned(line) => serde_json::from_slice(&line),
        Cow::Borrowed(_) => Err(error),
    })
}

/// Replaces unpaired `\uD800`..`\uDFFF` escapes by `\ufffd`.
fn repair_surrogates(line: &[u8]) -> Cow<'_, [u8]> {
    let unit = |at: usize| -> Option<u16> {
        let hex = line.get(at..at + 6)?.strip_prefix(b"\\u")?;
        u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    };
    let mut fixed: Option<Vec<u8>> = None;
    let mut i = 0;
    while let Some(found) = memchr::memchr(b'\\', &line[i..]) {
        let at = i + found;
        i = match unit(at) {
            Some(0xD800..=0xDBFF) if matches!(unit(at + 6), Some(0xDC00..=0xDFFF)) => at + 12,
            Some(0xD800..=0xDFFF) => {
                fixed.get_or_insert_with(|| line.to_vec())[at..at + 6].copy_from_slice(b"\\ufffd");
                at + 6
            }
            // Also steps over the second half of an escaped backslash.
            _ => (at + 2).min(line.len()),
        };
    }
    fixed.map_or(Cow::Borrowed(line), Cow::Owned)
}

/// Whether the CLI could resume this transcript: a run stopped at once can leave only
/// bookkeeping lines, and the CLI then refuses both `--resume` and `--session-id`.
pub fn has_messages(path: &Path) -> io::Result<bool> {
    #[derive(serde::Deserialize)]
    struct Kind {
        #[serde(rename = "type")]
        kind: String,
    }
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut found = false;
    lines::for_each(
        &file,
        0,
        size,
        |class| class != LineClass::Bookkeeping,
        |line| {
            found = parse::<Kind>(line)
                .is_ok_and(|k| matches!(k.kind.as_str(), "user" | "assistant" | "system"));
            !found
        },
    )?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lone_surrogates_are_replaced() {
        let parsed = |s: &str| parse::<String>(s.as_bytes()).unwrap();
        assert_eq!(parsed(r#""cut \ud83d""#), "cut \u{fffd}");
        assert_eq!(
            parsed(r#""\ude00 \ud83d\ude00 \ud83dx""#),
            "\u{fffd} 😀 \u{fffd}x"
        );
        assert_eq!(parsed(r#""\\ud83d \ud83d\n""#), "\\ud83d \u{fffd}\n");
        assert!(parse::<String>(b"\"\\ud83d").is_err());
        assert!(parse::<String>(b"\\").is_err());
    }

    #[test]
    fn bookkeeping_alone_is_not_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mode =
            "{\"type\":\"mode\",\"mode\":\"normal\"}\n{\"type\":\"ai-title\",\"aiTitle\":\"x\"}\n";
        std::fs::write(&path, mode).unwrap();
        assert!(!has_messages(&path).unwrap());
        let user = "{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}\n";
        std::fs::write(&path, format!("{mode}{user}")).unwrap();
        assert!(has_messages(&path).unwrap());
    }
}
