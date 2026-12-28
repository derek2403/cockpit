//! Editing the text files of the Mac.

use serde::{Deserialize, Serialize};

/// Longer files are only shown.
pub const MAX_TEXT_FILE: usize = 2 << 20;

/// What ends the lines of a file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineEnding {
    #[default]
    Lf,
    Crlf,
    Cr,
    Mixed,
}

impl LineEnding {
    pub fn of(text: &str) -> Self {
        let pairs = text.matches("\r\n").count();
        let returns = text.matches('\r').count() - pairs;
        let feeds = text.matches('\n').count() - pairs;
        match (feeds > 0, pairs > 0, returns > 0) {
            (_, false, false) => Self::Lf,
            (false, true, false) => Self::Crlf,
            (false, false, true) => Self::Cr,
            _ => Self::Mixed,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Lf => "lf",
            Self::Crlf => "crlf",
            Self::Cr => "cr",
            Self::Mixed => "mixed",
        }
    }
}

/// `GET /api/files/text?path=<path>&known=<version>`: a file to be edited.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextFile {
    /// Stands for exactly these bytes. `None` if there is no such file (any more).
    pub version: Option<String>,
    /// All of it as it is, only without a byte order mark. `None` if it is the `known` one.
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub ending: LineEnding,
    /// Why it cannot be saved, if so.
    #[serde(default)]
    pub locked: Option<String>,
}

/// `PUT /api/files/text`. A file that is not at `version` any more stays as it is, with a 409.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveText {
    pub path: String,
    pub text: String,
    /// `None` makes a new file.
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedText {
    pub version: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_endings() {
        for (text, ending) in [
            ("", LineEnding::Lf),
            ("a", LineEnding::Lf),
            ("a\nb\n", LineEnding::Lf),
            ("a\r\nb\r\n", LineEnding::Crlf),
            ("a\rb", LineEnding::Cr),
            ("a\r\nb\n", LineEnding::Mixed),
            ("a\r\r\n", LineEnding::Mixed),
        ] {
            assert_eq!(LineEnding::of(text), ending, "{text:?}");
            let json = serde_json::to_string(&ending).unwrap();
            assert_eq!(json, format!("\"{}\"", ending.name()));
        }
    }
}
