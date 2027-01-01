//! The branches that clusters work on: what merging them would bring into the project, and
//! what becomes of their folders when the task is over.
use super::{Agent, BrainTask};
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

/// What POST /api/brain answers: the task, and what became of the copies of the project
/// whose clusters left with this change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrainSaved {
    #[serde(flatten)]
    pub task: BrainTask,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copies: Vec<LeftCopy>,
}

/// The copy of the project that a cluster worked in, after its chat was deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftCopy {
    /// The cluster.
    pub name: String,
    /// Empty if it is not known.
    pub branch: String,
    /// The folder is deleted, with the files in it that git ignores.
    pub removed: bool,
    /// Why the folder stays, or why only its branch does. Begins in lower case and has no
    /// full stop. Empty if both are gone.
    pub why: String,
}

impl LeftCopy {
    /// One sentence for the user.
    pub fn words(&self) -> String {
        let Self { name, branch, .. } = self;
        let named = match branch.is_empty() {
            true => "branch".to_owned(),
            false => format!("branch {branch}"),
        };
        match (self.removed, self.why.is_empty()) {
            (true, true) => format!(
                "The copy of {name} is deleted with its {named}: the project has all of its work."
            ),
            (true, false) => format!(
                "The copy of {name} is deleted. Its {named} stays: {}.",
                self.why
            ),
            (false, _) => format!(
                "The copy of {name} stays: {}. You find it under Source control, Worktrees.",
                self.why
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_with_copies_is_still_a_task() {
        let task = BrainTask {
            id: "t".into(),
            folder: "app".into(),
            title: "Checkout".into(),
            goal: "One page".into(),
            done: true,
            done_at_ms: None,
            members: vec![],
        };
        let copy = |removed, why: &str| LeftCopy {
            name: "Web".into(),
            branch: "brain/web".into(),
            removed,
            why: why.into(),
        };
        let mut saved = BrainSaved {
            task: task.clone(),
            copies: vec![],
        };
        // A page from before reads the task, and a daemon from before sends no copies.
        let wire = serde_json::to_string(&saved).unwrap();
        assert_eq!(wire, serde_json::to_string(&task).unwrap());
        assert_eq!(serde_json::from_str::<BrainSaved>(&wire).unwrap(), saved);
        saved.copies = vec![copy(false, "2 commits are not merged into main")];
        let wire = serde_json::to_string(&saved).unwrap();
        assert_eq!(serde_json::from_str::<BrainTask>(&wire).unwrap(), task);
        assert_eq!(serde_json::from_str::<BrainSaved>(&wire).unwrap(), saved);

        assert_eq!(
            saved.copies[0].words(),
            "The copy of Web stays: 2 commits are not merged into main. \
             You find it under Source control, Worktrees."
        );
        assert_eq!(
            copy(true, "").words(),
            "The copy of Web is deleted with its branch brain/web: \
             the project has all of its work."
        );
        assert_eq!(
            copy(true, "it was there before the copy").words(),
            "The copy of Web is deleted. Its branch brain/web stays: \
             it was there before the copy."
        );
    }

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
