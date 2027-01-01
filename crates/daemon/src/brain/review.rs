//! What *Merge branches* would do, for the user to look at before it is done.
use axum::extract::Query;
use protocol::{BranchReview, ClusterBranch};

use super::*;
use crate::changes::worktrees;

/// Only reads: neither the task nor the repository is changed by asking.
pub(crate) async fn get(
    State(state): State<Shared>,
    Query(query): Query<planning::TaskQuery>,
) -> Reply<BranchReview> {
    let task = planning::task(&state, &query.id).await?;
    // As `combine` begins.
    let blocked = board::waiting_leads(&state, &task).err();
    let blocked = blocked.map(|e| format!("{}.", e.1.trim_end_matches('.')));
    let own = task.members.iter().filter_map(|member| {
        Some(ClusterBranch {
            session_id: member.session_id.clone(),
            name: member.name.clone(),
            agent: member.agent,
            folder: member.folder.clone()?,
            held_back: board::unfinished(&state, &task, &member.session_id),
            ..Default::default()
        })
    });
    let review = worktrees::review(&state, &task.folder, own.collect(), blocked).await?;
    Ok(Json(review))
}
