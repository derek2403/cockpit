//! Source control beyond looking and committing: undoing changes, with a way back, and solving
//! conflicts.

use serde::{Deserialize, Serialize};

use crate::{Changes, PickedFile};

/// `POST /api/folders/{name}/changes/discard`: makes these files, or some blocks of them, as they
/// are in the last commit. Answers with [`Discarding`], or 409 if something is no longer as shown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscardRequest {
    pub branch: Option<String>,
    pub head: Option<String>,
    pub files: Vec<PickedFile>,
}

/// Something that can be brought back has been done.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Discarding {
    /// For [`BringBack`]; `None` if there was nothing to keep.
    pub id: Option<String>,
    /// What did not go as it should, though it is done.
    #[serde(default)]
    pub warning: Option<String>,
    pub changes: Changes,
}

/// What files looked like before cockpit has replaced them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeptWhen {
    Discarded,
    /// A conflict was marked as solved.
    Solved,
    /// A merge or the like was stopped.
    Stopped,
    /// Something earlier was brought back in its place.
    Replaced,
}

/// `GET /api/folders/{name}/changes/discarded`, the latest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Kept {
    pub id: String,
    pub time_ms: u64,
    pub when: KeptWhen,
    /// The first few.
    pub files: Vec<String>,
    pub total: u32,
}

/// `POST /api/folders/{name}/changes/bring-back`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BringBack {
    pub id: String,
    /// The user has confirmed to replace what has changed since. That is kept in its turn.
    #[serde(default)]
    pub replace: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BroughtBack {
    /// These have changed since, so nothing was done.
    pub newer: Vec<String>,
    pub changes: Changes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeKind {
    Merge,
    Rebase,
    CherryPick,
    Revert,
    /// `git am`
    Patches,
    /// Files are in conflict, but git waits for nothing, as after `git stash pop`.
    Loose,
}

/// What git waits for in the repository.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Merging {
    pub kind: MergeKind,
    /// The names of both sides. "This" is always the user's own branch, also in a rebase, where
    /// git has the sides the other way round.
    pub this: String,
    pub incoming: String,
    /// Those of the folder that are still in conflict.
    pub files: Vec<Conflicted>,
    pub solved: u32,
    /// In conflict in other parts of the repository.
    pub elsewhere: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conflicted {
    pub path: String,
    /// Whether the file is there on this side.
    pub this: bool,
    pub incoming: bool,
    /// Changes with the file. Opaque.
    pub fingerprint: String,
}

/// `POST /api/folders/{name}/changes/conflict`: shows one file in conflict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConflictRequest {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conflict {
    pub file: Conflicted,
    /// Empty if there are no marks in the file.
    pub pieces: Vec<Piece>,
    /// Without marks: it is binary, a link or too large, so that only one side can be taken.
    pub whole_only: bool,
    /// Has marks that make no sense, or not only one.
    pub broken: bool,
    /// Where a side has to be taken: the file on the disk is like neither of them, so somebody has
    /// worked on it, and it can be taken as it is.
    #[serde(default)]
    pub edited: bool,
    /// The ends of long lines, or lines, were left out.
    pub cut: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Piece {
    /// The number of the first line in the file, with the marks.
    pub line: u32,
    pub before: Vec<String>,
    pub this: Vec<String>,
    pub incoming: Vec<String>,
    pub after: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    This,
    Incoming,
    /// This, then incoming.
    Both,
}

/// `POST /api/folders/{name}/changes/solve`. Answers with [`Discarding`], or 409 if the file has
/// changed since.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SolveRequest {
    pub path: String,
    pub fingerprint: String,
    pub how: Solution,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Solution {
    /// One for each piece.
    Pieces(Vec<Side>),
    /// The whole file as one side has it, which may be not at all.
    File(Side),
    /// Edited by hand, or by an agent.
    AsItIs,
}

/// `POST /api/folders/{name}/changes/finish`. Answers with [`Discarding`], or 422 with a
/// [`crate::CommitStopped`] if what would be committed seems to hold secrets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FinishRequest {
    pub kind: MergeKind,
    pub head: Option<String>,
    /// Goes back to how it was before the merge.
    pub stop: bool,
    /// As in [`crate::CommitRequest::anyway`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anyway: Option<String>,
}
