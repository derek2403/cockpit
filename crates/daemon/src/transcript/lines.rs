//! Line access that never holds more than one line, and skips irrelevant ones unread.

use std::{borrow::Cow, fs::File, io, os::unix::fs::FileExt};

/// How much of a line [`classify`] gets to see.
pub const PREFIX: usize = 1024;
/// Longer lines are never buffered. The API caps a request at 32 MB, so a real message
/// does not reach this.
pub const MAX_LINE: usize = 32 << 20;
const CHUNK: usize = 256 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineClass {
    /// Certainly of no interest.
    Bookkeeping,
    /// A user record that only carries tool output.
    ToolResult,
    /// A message that waits, or that reached Claude in the middle of a turn.
    Queued,
    /// Needs parsing to tell.
    Candidate,
}

/// Judges a line by its first bytes. A raw `"` cannot occur inside a JSON string, so the
/// patterns below only match real structure.
pub fn classify(prefix: &[u8]) -> LineClass {
    if let Some(rest) = prefix.strip_prefix(b"{\"type\":\"") {
        let end = memchr::memchr(b'"', rest).unwrap_or(rest.len());
        return match &rest[..end] {
            b"user" | b"assistant" | b"system" | b"ai-title" | b"custom-title" => {
                classify_message(prefix)
            }
            b"queue-operation" => LineClass::Queued,
            _ => LineClass::Bookkeeping,
        };
    }
    classify_message(prefix)
}

fn classify_message(prefix: &[u8]) -> LineClass {
    let find = |needle: &[u8]| memchr::memmem::find(prefix, needle);
    match find(b"\"message\":{") {
        Some(at) => {
            let message = &prefix[at..];
            let blocks = b"\"content\":[{\"";
            let first_block =
                memchr::memmem::find(message, blocks).map(|i| &message[i + blocks.len() - 1..]);
            match first_block {
                Some(b)
                    if b.starts_with(b"\"tool_use_id\":")
                        || b.starts_with(b"\"type\":\"tool_result\"") =>
                {
                    LineClass::ToolResult
                }
                _ => LineClass::Candidate,
            }
        }
        None if find(b"\"attachment\":{").is_some() => match find(b"\"queued_command\"") {
            Some(_) => LineClass::Queued,
            None => LineClass::Bookkeeping,
        },
        None => LineClass::Candidate,
    }
}

/// Calls `on_line` for each complete line in `start..end` that `wanted` accepts, and
/// returns the offset after the last complete line. Return `false` to stop early.
pub fn for_each(
    file: &File,
    start: u64,
    end: u64,
    wanted: impl Fn(LineClass) -> bool,
    mut on_line: impl FnMut(&[u8]) -> bool,
) -> io::Result<u64> {
    let mut chunk = vec![0; CHUNK.min(end.saturating_sub(start) as usize)];
    let mut carry: Vec<u8> = Vec::new();
    let mut skipping = false;
    let mut pos = start;
    let mut line_start = start;
    while pos < end {
        let want = chunk.len().min((end - pos) as usize);
        let n = file.read_at(&mut chunk[..want], pos)?;
        if n == 0 {
            break;
        }
        let mut rest = &chunk[..n];
        while let Some(i) = memchr::memchr(b'\n', rest) {
            let (head, tail) = (&rest[..i], &rest[i + 1..]);
            rest = tail;
            line_start = pos + (n - tail.len()) as u64;
            if std::mem::take(&mut skipping) {
                continue;
            }
            let line = if carry.is_empty() {
                head
            } else {
                carry.extend_from_slice(head);
                &carry[..]
            };
            let go_on = !wanted(classify(&line[..line.len().min(PREFIX)])) || on_line(line);
            carry.clear();
            if !go_on {
                return Ok(line_start);
            }
        }
        if !skipping && !rest.is_empty() {
            let undecided = carry.len() < PREFIX;
            carry.extend_from_slice(rest);
            let unwanted =
                undecided && carry.len() >= PREFIX && !wanted(classify(&carry[..PREFIX]));
            if unwanted || carry.len() > MAX_LINE {
                skipping = true;
                carry = Vec::new();
            }
        }
        pos += n as u64;
    }
    Ok(line_start)
}

/// Walks lines from the end of `0..end` towards the start.
pub struct Backward<'a> {
    file: &'a File,
    /// End of the next line to return, just after its newline.
    pos: u64,
    window: Vec<u8>,
    window_start: u64,
}

impl<'a> Backward<'a> {
    /// An unfinished last line before `end` is left out.
    pub fn new(file: &'a File, end: u64) -> io::Result<Self> {
        let mut lines = Self {
            file,
            pos: end,
            window: Vec::new(),
            window_start: end,
        };
        lines.pos = lines.line_start(end)?;
        Ok(lines)
    }

    pub fn position(&self) -> u64 {
        self.pos
    }

    /// Byte range of the preceding line, without its newline.
    pub fn next_range(&mut self) -> io::Result<Option<(u64, u64)>> {
        if self.pos == 0 {
            return Ok(None);
        }
        let end = self.pos - 1;
        self.pos = self.line_start(end)?;
        Ok(Some((self.pos, end)))
    }

    pub fn read(&self, start: u64, end: u64) -> io::Result<Cow<'_, [u8]>> {
        if start >= self.window_start && end <= self.window_end() {
            let from = (start - self.window_start) as usize;
            return Ok(Cow::Borrowed(
                &self.window[from..from + (end - start) as usize],
            ));
        }
        let mut buf = vec![0; (end - start) as usize];
        self.file.read_exact_at(&mut buf, start)?;
        Ok(Cow::Owned(buf))
    }

    fn window_end(&self) -> u64 {
        self.window_start + self.window.len() as u64
    }

    /// The offset just after the last newline in `0..end`.
    fn line_start(&mut self, mut end: u64) -> io::Result<u64> {
        while end > 0 {
            if !(self.window_start < end && end <= self.window_end()) {
                let start = end.saturating_sub(CHUNK as u64);
                self.window.resize((end - start) as usize, 0);
                self.window_start = start;
                self.file.read_exact_at(&mut self.window, start)?;
            }
            let searched = &self.window[..(end - self.window_start) as usize];
            if let Some(i) = memchr::memrchr(b'\n', searched) {
                return Ok(self.window_start + i as u64 + 1);
            }
            end = self.window_start;
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn classification() {
        use LineClass::*;
        for (line, class) in [
            (r#"{"type":"api-request-blob","x":1}"#, Bookkeeping),
            (r#"{"type":"ai-title","aiTitle":"x"}"#, Candidate),
            (
                r#"{"parentUuid":null,"isSidechain":false,"attachment":{"type":"user"}}"#,
                Bookkeeping,
            ),
            (
                r#"{"parentUuid":null,"attachment":{"type":"queued_command","prompt":"x"}}"#,
                Queued,
            ),
            (
                r#"{"parentUuid":"a","type":"user","message":{"role":"user","content":[{"tool_use_id":"t"}]}}"#,
                ToolResult,
            ),
            (
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result"}]}}"#,
                ToolResult,
            ),
            (
                r#"{"type":"user","message":{"content":"say \"content\":[{\"tool_use_id\":"}}"#,
                Candidate,
            ),
            (
                r#"{"parentUuid":"a","message":{"model":"m","content":[{"type":"text"}]}}"#,
                Candidate,
            ),
        ] {
            assert_eq!(classify(line.as_bytes()), class, "{line}");
        }
    }

    #[test]
    fn both_directions_agree_across_chunk_borders() {
        let mut file = tempfile::tempfile().unwrap();
        let mut expected = Vec::new();
        for i in 0..40usize {
            let line = format!("{i}:{}", "x".repeat((i * 7919) % (CHUNK * 2)));
            writeln!(file, "{line}").unwrap();
            expected.push(line);
        }
        let complete = file.metadata().unwrap().len();
        write!(file, "unfinished").unwrap();
        let end = file.metadata().unwrap().len();

        let mut forward = Vec::new();
        let stop = for_each(
            &file,
            0,
            end,
            |_| true,
            |l| {
                forward.push(String::from_utf8(l.to_vec()).unwrap());
                true
            },
        );
        assert_eq!(stop.unwrap(), complete);
        assert!(forward == expected);

        let mut lines = Backward::new(&file, end).unwrap();
        let mut backward = Vec::new();
        while let Some((start, end)) = lines.next_range().unwrap() {
            backward.push(String::from_utf8(lines.read(start, end).unwrap().into_owned()).unwrap());
        }
        backward.reverse();
        assert!(backward == expected);
    }

    #[test]
    fn unwanted_long_lines_are_skipped() {
        let mut file = tempfile::tempfile().unwrap();
        writeln!(file, r#"{{"type":"blob","x":"{}"}}"#, "y".repeat(CHUNK * 3)).unwrap();
        writeln!(file, "keep").unwrap();
        writeln!(file, r#"{{"type":"blob","x":"{}"}}"#, "y".repeat(CHUNK * 3)).unwrap();
        let end = file.metadata().unwrap().len();
        let mut seen = Vec::new();
        let stop = for_each(
            &file,
            0,
            end,
            |c| c == LineClass::Candidate,
            |l| {
                seen.push(l.to_vec());
                true
            },
        );
        assert_eq!(stop.unwrap(), end);
        assert_eq!(seen, [b"keep"]);
    }
}
