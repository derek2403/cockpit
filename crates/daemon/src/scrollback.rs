//! The most recent output of a terminal, for clients that attach later or fall behind.

use std::collections::{BTreeMap, VecDeque};

use axum::body::Bytes;

/// How much output is kept per terminal.
pub const CAPACITY: usize = 256 << 10;
/// DEC private modes that a program sets once and relies on afterwards: cursor keys,
/// wrapping, cursor visibility, alternate screen, mouse, focus, bracketed paste.
const MODES: [u16; 14] = [
    1, 7, 25, 47, 1000, 1002, 1003, 1004, 1006, 1015, 1016, 1047, 1049, 2004,
];
/// Longest list of CSI parameters looked at.
const MAX_PARAMS: usize = 64;

#[derive(Default)]
pub struct Scrollback {
    kept: VecDeque<u8>,
    /// Position of the first kept byte in everything the terminal has ever printed.
    start: u64,
    /// The state of the output just before `start`.
    before: Scan,
}

impl Scrollback {
    pub fn push(&mut self, bytes: &[u8]) {
        self.kept.extend(bytes);
        let excess = self.kept.len().saturating_sub(CAPACITY);
        for byte in self.kept.drain(..excess) {
            self.before.step(byte);
        }
        self.start += excess as u64;
    }

    pub fn end(&self) -> u64 {
        self.start + self.kept.len() as u64
    }

    /// Up to `limit` bytes that follow `from`, or `None` if some of them are gone.
    pub fn after(&self, from: u64, limit: usize) -> Option<Bytes> {
        let skip = from.checked_sub(self.start)? as usize;
        let len = self.kept.len().saturating_sub(skip).min(limit);
        Some(self.kept.iter().skip(skip).take(len).copied().collect())
    }

    /// Everything kept, starting between characters and escape sequences, and preceded by
    /// the modes that dropped output had set. `None` in the middle of a huge sequence.
    pub fn replay(&self) -> Option<Bytes> {
        let mut scan = self.before.clone();
        let mut kept = self.kept.iter().copied();
        while scan.at != At::Ground {
            scan.step(kept.next()?);
        }
        let mut replay = scan.modes().into_bytes();
        replay.extend(kept);
        Some(replay.into())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum At {
    #[default]
    Ground,
    /// Inside a character, with this many bytes to come.
    Character(u8),
    Escape,
    /// After an escape and an intermediate byte, as in `ESC ( B`.
    Designator,
    Csi,
    /// OSC, which a BEL ends too.
    Command,
    /// DCS, SOS, PM or APC.
    Text,
}

/// Follows output just closely enough to tell where sequences end and which modes are set.
#[derive(Clone, Default)]
struct Scan {
    at: At,
    params: Vec<u8>,
    modes: BTreeMap<u16, bool>,
}

impl Scan {
    fn step(&mut self, byte: u8) {
        self.at = match (self.at, byte) {
            (_, 0x1b) => At::Escape,
            (_, 0x18 | 0x1a) => At::Ground,
            (At::Character(left), 0x80..=0xbf) => match left {
                0 | 1 => At::Ground,
                _ => At::Character(left - 1),
            },
            (At::Command, 0x07) => At::Ground,
            (at @ (At::Command | At::Text), _) => at,
            (At::Escape, b'[') => {
                self.params.clear();
                At::Csi
            }
            (At::Escape, b']') => At::Command,
            (At::Escape, b'P' | b'X' | b'^' | b'_') => At::Text,
            (At::Escape, b' '..=b'/') => At::Designator,
            (At::Escape, b'c') => {
                self.modes.clear();
                At::Ground
            }
            (at @ (At::Escape | At::Designator | At::Csi), 0..=0x1f | 0x7f) => at,
            (At::Designator, b' '..=b'/') => At::Designator,
            (At::Csi, b' '..=b'?') => {
                if self.params.len() < MAX_PARAMS {
                    self.params.push(byte);
                }
                At::Csi
            }
            (At::Csi, b'h' | b'l') => {
                self.set_modes(byte == b'h');
                At::Ground
            }
            (_, 0xc2..=0xdf) => At::Character(1),
            (_, 0xe0..=0xef) => At::Character(2),
            (_, 0xf0..=0xf4) => At::Character(3),
            _ => At::Ground,
        };
    }

    fn set_modes(&mut self, on: bool) {
        let Some(list) = self.params.strip_prefix(b"?") else {
            return;
        };
        for mode in list.split(|&b| b == b';') {
            let mode = std::str::from_utf8(mode).ok().and_then(|m| m.parse().ok());
            if let Some(mode) = mode.filter(|mode| MODES.contains(mode)) {
                self.modes.insert(mode, on);
            }
        }
    }

    /// Sequences that bring a freshly reset terminal into the same modes.
    fn modes(&self) -> String {
        self.modes
            .iter()
            .filter(|&(mode, &on)| on != matches!(mode, 7 | 25))
            .map(|(mode, &on)| format!("\x1b[?{mode}{}", if on { 'h' } else { 'l' }))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_output_is_kept_whole() {
        let mut output = Scrollback::default();
        output.push("h\u{e9}llo \x1b[31".as_bytes());
        assert_eq!(output.replay().unwrap(), "h\u{e9}llo \x1b[31");
        assert_eq!(output.after(3, 3).unwrap(), "llo");
        assert_eq!(output.after(output.end(), 9).unwrap(), "");
    }

    /// Cuts a stream at every position of a sample; what follows must be a whole suffix.
    #[test]
    fn cuts_are_safe() {
        let pieces = [
            "a",
            "\u{e9}",
            "\u{20ac}",
            "\u{1f600}",
            "\x1b[1;31m",
            "\x1b]0;title\x07",
            "\x1b]8;;http://x\x1b\\",
            "\x1bP$q m\x1b\\",
            "\x1b(B",
            "\x1b7",
            "\n",
            "b",
        ];
        let sample = pieces.concat();
        let mut starts = vec![sample.len()];
        let mut at = 0;
        for piece in pieces {
            starts.push(at);
            at += piece.len();
        }
        for cut in 0..=sample.len() {
            let mut output = Scrollback::default();
            output.push(sample.as_bytes());
            output.push(&vec![b'.'; CAPACITY - sample.len() + cut]);
            assert_eq!(output.start, cut as u64);
            let replay = output.replay().unwrap();
            let left = sample.len() - replay.iter().position(|&b| b == b'.').unwrap();
            assert!(starts.contains(&left), "cut {cut} starts at {left}");
            assert!(left >= cut);
        }
    }

    #[test]
    fn modes_survive_the_cut() {
        let mut output = Scrollback::default();
        output.push(b"\x1b[?1049;1h\x1b[?25l\x1b[?2004h\x1b[?2004l\x1b[?12h\x1b[4h");
        output.push(&vec![b'x'; 2 * CAPACITY]);
        let replay = output.replay().unwrap();
        assert!(replay.starts_with(b"\x1b[?1h\x1b[?25l\x1b[?1049hxxx"));
        output.push(b"\x1bc");
        output.push(&vec![b'x'; CAPACITY]);
        assert!(output.replay().unwrap().starts_with(b"xxx"));
        assert_eq!(output.kept.len(), CAPACITY);
        assert!(output.after(0, 1).is_none());
    }

    #[test]
    fn a_huge_sequence_is_not_cut_open() {
        let mut output = Scrollback::default();
        output.push(b"\x1b]1337;");
        output.push(&vec![b'x'; 2 * CAPACITY]);
        assert!(output.replay().is_none());
        output.push(b"\x07ok");
        assert_eq!(output.replay().unwrap(), "ok");
    }
}
