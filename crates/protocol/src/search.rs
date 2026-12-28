//! Searching for text in the files of a project.
use serde::{Deserialize, Serialize};

/// Body of `POST /api/folders/{name}/search`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextQuery {
    pub text: String,
    pub match_case: bool,
    pub whole_word: bool,
    pub regex: bool,
    /// Folders, files or patterns such as `src, *.rs, !tests`. Empty for the whole project.
    pub within: String,
}

/// What was found, by file, in the order of their paths.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextHits {
    pub files: Vec<FileHits>,
    /// Lines in `files`.
    pub lines: u32,
    /// There are more than fit.
    pub cut: bool,
    /// The time was up before all files were read.
    pub timed_out: bool,
    /// Files that were not read as they may hold keys.
    pub private: u32,
    /// Lines that match, but are too long to be written by hand.
    pub long_lines: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHits {
    /// Relative to the project.
    pub path: String,
    pub lines: Vec<LineHit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineHit {
    /// Counted from 1.
    pub line: u32,
    /// The line, or the part of it around the first match.
    pub text: String,
    /// Start and end of each match, in characters of `text`.
    pub marks: Vec<(u32, u32)>,
}
