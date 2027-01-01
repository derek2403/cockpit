//! What differs from the last commit in a folder, and how it is committed and pushed.

use serde::{Deserialize, Serialize};

/// `GET /api/folders/{name}/changes`. All of `/changes` needs a trusted folder (403), as git
/// runs what a repository configures.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Changes {
    /// Without one, everything else here is empty.
    pub is_repository: bool,
    /// Where the folder is in a larger repository, such as `apps/web`; empty at its top.
    /// Only files below it are listed and committed.
    pub within: String,
    /// `None` when HEAD is detached.
    pub branch: Option<String>,
    /// The last commit; `None` before the first one.
    pub head: Option<String>,
    /// Why nothing can be committed here now, such as a merge in progress.
    pub blocked: Option<String>,
    pub files: Vec<ChangedFile>,
    /// How many there are; `files` has only the first 1,000.
    pub total: u32,
    pub push: PushState,
    /// Another one whenever a branch, here or of a remote, points to another commit.
    #[serde(default)]
    pub refs: String,
    /// A merge or the like that has to be finished first.
    #[serde(default)]
    pub merging: Option<crate::Merging>,
    /// The daemon can discard changes and bring them back.
    #[serde(default)]
    pub can_discard: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    /// A file became a link, or the like.
    TypeChanged,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangedFile {
    /// From the top of the repository.
    pub path: String,
    /// The path before, if it was renamed.
    pub from: Option<String>,
    pub kind: ChangeKind,
    /// Lines; `None` for binary files.
    pub added: Option<u32>,
    pub removed: Option<u32>,
    /// What the lines do not say, such as `executable now` or `submodule`.
    pub note: Option<String>,
    /// Its name suggests that it holds secrets.
    pub secret: bool,
    /// Why it cannot be committed from here.
    pub blocked: Option<String>,
    /// Changes with the file. Opaque.
    pub fingerprint: String,
}

/// What a push would do, as of the last contact with the remote.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PushState {
    #[serde(default)]
    pub needs_confirmation: bool,
    /// Such as `origin/main`; `None` if the branch has none.
    pub upstream: Option<String>,
    /// The remote of the upstream, else `origin` if there is one.
    pub remote: Option<String>,
    /// Its address, without credentials.
    pub url: Option<String>,
    /// Commits that the remote does not have, and the other way round.
    pub ahead: u32,
    pub behind: u32,
    /// The first 50 of those ahead, newest first.
    pub commits: Vec<Commit>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Commit {
    /// Short.
    pub id: String,
    pub subject: String,
}

/// `POST /api/folders/{name}/changes/diff`. Answers with [`FileDiff`], or 409 if the file is no
/// longer the one with this fingerprint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffRequest {
    pub path: String,
    pub from: Option<String>,
    pub fingerprint: String,
}

/// `GET /api/folders/{name}/changes/history?skip=`: the commits of all branches, newest first, and
/// none before one that builds on it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct History {
    pub commits: Vec<PastCommit>,
    /// There are older ones.
    pub more: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PastCommit {
    pub id: String,
    pub short: String,
    pub author: String,
    pub time_ms: u64,
    /// Branches and tags that point to it, such as `main` and `origin/main`.
    pub refs: Vec<String>,
    pub subject: String,
    /// The ids of the commits that it builds on; more than one for a merge. In a part of a
    /// repository these are the nearest ones that have changed that part.
    #[serde(default)]
    pub parents: Vec<String>,
}

/// `GET /api/folders/{name}/changes/branches`: the latest first.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Branches {
    pub list: Vec<Branch>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Branch {
    /// Without the remote, such as `main`.
    pub name: String,
    /// The remote that has it, such as `origin`, as of the last fetch; `None` for one here.
    pub remote: Option<String>,
    /// Of its last commit.
    pub time_ms: u64,
    pub subject: String,
    /// Checked out in another folder, so it cannot be here as well.
    pub elsewhere: bool,
}

/// `POST /api/folders/{name}/changes/switch`, `create`, `fetch` and `pull`. They answer with
/// the new [`Changes`], or 409 if `branch` is not the one that is checked out now. Changes
/// that are not committed stay, or else git refuses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BranchRequest {
    /// As shown.
    pub branch: Option<String>,
    /// To switch to or to create; empty for `fetch` and `pull`.
    #[serde(default)]
    pub name: String,
    /// Switches to a new branch that follows the one there.
    #[serde(default)]
    pub remote: Option<String>,
}

/// `GET /api/folders/{name}/changes/history/{id}`: what a commit has changed, for a merge
/// compared with its first parent. `POST {id}/diff` with a [`DiffRequest`], of which the
/// fingerprint is ignored, answers with the [`FileDiff`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PastFiles {
    /// Without the subject.
    pub message: String,
    pub files: Vec<ChangedFile>,
    /// How many there are; `files` has only the first 500.
    pub total: u32,
}

/// Everything that differs from the last commit, whether staged or not.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FileDiff {
    pub binary: bool,
    /// Lines, or ends of long lines, were left out.
    pub cut: bool,
    pub hunks: Vec<DiffHunk>,
    /// An id for each run of `+` and `-` lines that can be committed or discarded by itself, in
    /// their order. It stays the same for as long as the run does.
    #[serde(default)]
    pub blocks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffHunk {
    /// The numbers of the first line.
    pub old_start: u32,
    pub new_start: u32,
    /// Each begins with `+`, `-`, a space, or `\` for a remark of git.
    pub lines: Vec<String>,
}

/// `POST /api/folders/{name}/changes/commit`. Commits exactly these files. Answers with
/// [`Committed`], or 409 if the branch, the last commit or one of the files is no longer as
/// it was shown, or 422 with a [`CommitStopped`] if they seem to hold secrets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitRequest {
    pub message: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub files: Vec<PickedFile>,
    /// The user has confirmed files that may hold secrets.
    #[serde(default)]
    pub allow_secrets: bool,
    /// The user has read what the check for secrets found and commits anyway: the
    /// [`SecretsFound::seen`] of those findings. It counts for nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anyway: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PickedFile {
    pub path: String,
    pub fingerprint: String,
    /// Only these of the [`FileDiff::blocks`]; `None` for the whole file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Committed {
    pub commit: Commit,
    /// What did not go as it should, though the commit is there.
    pub warning: Option<String>,
    pub changes: Changes,
    /// Files of the commit that were not checked for secrets: binary or very large.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unchecked: Vec<String>,
}

/// What a commit would take that looks like a secret. Places and names only, never a value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretsFound {
    /// The first 50, by file and line.
    pub findings: Vec<SecretFinding>,
    /// How many more there are.
    #[serde(default)]
    pub more: u32,
    /// Files that were not looked into, as they are binary or very large. The first 1000.
    #[serde(default)]
    pub skipped: Vec<String>,
    /// The change as a whole was too large, so its end was not looked at.
    #[serde(default)]
    pub cut: bool,
    /// Stands for all of these findings. [`CommitRequest::anyway`] sends it back.
    #[serde(default)]
    pub seen: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SecretFinding {
    /// From the top of the repository.
    pub path: String,
    /// In the new version of the file; `None` for the file as a whole.
    pub line: Option<u32>,
    pub kind: SecretKind,
    /// The variable, or the kind of key.
    pub name: String,
    /// The env file that has the value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretKind {
    /// A file that should not be committed at all; `name` says which kind it is.
    File,
    /// A key or token in a known form; `name` is that form.
    Key,
    /// A value of one of the project's own env files; `name` is its variable.
    EnvValue,
    /// A value that looks random, given to something that `name` calls a secret.
    Assigned,
    /// From a newer daemon.
    #[serde(other)]
    Other,
}

impl SecretFinding {
    /// Such as `src/config.ts:12`.
    pub fn place(&self) -> String {
        match self.line {
            Some(line) => format!("{}:{line}", self.path),
            None => self.path.clone(),
        }
    }

    /// Such as `value of API_KEY from .env`.
    pub fn what(&self) -> String {
        let name = &self.name;
        match (self.kind, &self.from) {
            (SecretKind::File, _) => format!("{name}, which should not be committed"),
            (SecretKind::EnvValue, Some(from)) => format!("value of {name} from {from}"),
            (SecretKind::EnvValue, None) => format!("value of {name} from an env file"),
            (SecretKind::Assigned, _) => format!("value of {name}, which looks like a secret"),
            (SecretKind::Key | SecretKind::Other, _) => name.clone(),
        }
    }
}

/// The body of the 422 that stops a commit for what it found. Older pages read it as an
/// [`crate::ApiError`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitStopped {
    pub error: String,
    #[serde(default)]
    pub secrets: Option<SecretsFound>,
}

/// `POST /api/folders/{name}/changes/push`. Pushes the branch to its upstream, never by force.
/// Answers with the new [`Changes`], or 409 if the branch or its last commit is not the one
/// that was shown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PushRequest {
    /// The user confirmed the displayed destination and commit.
    #[serde(default)]
    pub confirmed: bool,
    pub branch: String,
    pub head: String,
    /// The user has confirmed to push a branch without an upstream to `origin`, which then
    /// becomes its upstream.
    #[serde(default)]
    pub set_upstream: bool,
}

/// The newest pull request on this branch, when GitHub CLI can reach the repository.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: String,
    #[serde(alias = "isDraft")]
    pub draft: bool,
    #[serde(alias = "statusCheckRollup")]
    pub checks: Vec<PullCheck>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PullCheck {
    #[serde(alias = "context")]
    pub name: String,
    #[serde(alias = "state")]
    pub status: String,
    pub conclusion: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreatePullRequest {
    pub branch: String,
    pub head: String,
    pub base: String,
    pub title: String,
    pub body: String,
}
