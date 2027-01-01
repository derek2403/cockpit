//! The branches that clusters work on: what merging them would bring into the project.
use super::Agent;
use crate::Commit;
use serde::{Deserialize, Serialize};

/// GET /api/brain/branches?id=. Reading it changes nothing in the repository.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BranchReview {
    /// The branch of the project that the others go into.
    pub into: String,
    /// Why nothing would be merged now, as a sentence for the user.
    #[serde(default)]
    pub blocked: Option<String>,
    /// Those with a branch of their own, in the order in which they are merged.
    pub clusters: Vec<ClusterBranch>,
    /// The first files that more than one cluster changed.
    #[serde(default)]
    pub shared: Vec<SharedFile>,
    /// How many there are of them in all.
    #[serde(default)]
    pub shared_count: u32,
    /// Why git could not try a merge, as a sentence for the user. The rest holds all the same.
    #[serde(default)]
    pub no_forecast: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClusterBranch {
    pub session_id: String,
    pub name: String,
    #[serde(default)]
    pub agent: Agent,
    /// Its copy of the project.
    pub folder: String,
    /// Empty if the copy is gone.
    pub branch: String,
    /// Commits that the branch of the project does not have.
    pub ahead: u32,
    /// The latest of them.
    pub commits: Vec<Commit>,
    /// The first files that differ from where the branch left the project.
    pub files: Vec<BranchFile>,
    /// All of them, also beyond the list.
    pub file_count: u32,
    pub added: u32,
    pub removed: u32,
    /// There were more changes than were counted.
    #[serde(default)]
    pub cut: bool,
    /// Files in its copy that are not committed. Its branch is not merged with them there.
    pub uncommitted: u32,
    /// The step that is not finished, which keeps the branch out of the project.
    #[serde(default)]
    pub held_back: Option<String>,
    pub forecast: Forecast,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchFile {
    pub path: String,
    /// Lines, unknown for a file that is not text.
    pub added: Option<u32>,
    pub removed: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedFile {
    pub path: String,
    /// The names of the clusters that changed it.
    pub clusters: Vec<String>,
}

/// What *Merge branches* would do with one branch, after those before it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Forecast {
    /// Git could not try it.
    #[default]
    Unknown,
    /// The project has all of it by then.
    Nothing,
    Clean,
    /// It changed the same lines as the project has by then. It is left as it is.
    Conflicts {
        files: Vec<String>,
    },
    /// Left out, as a step is not finished: see `held_back`.
    HeldBack,
    /// Left out, as its copy has changes that are not committed or a merge that is not finished.
    NotCommitted,
    /// Left out, as a chat, a terminal or a step is at work in its copy.
    Busy,
    /// Its copy or its branch is no longer there.
    Gone,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forecast_has_a_type_on_the_wire() {
        let conflict = Forecast::Conflicts {
            files: vec!["README.md".into()],
        };
        assert_eq!(
            serde_json::to_string(&conflict).unwrap(),
            r#"{"type":"conflicts","files":["README.md"]}"#
        );
        assert_eq!(
            serde_json::to_string(&Forecast::HeldBack).unwrap(),
            r#"{"type":"held_back"}"#
        );
    }
}
