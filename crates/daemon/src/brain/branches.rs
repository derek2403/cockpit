//! A branch and a folder for each cluster, so that all can work at the same time, and the
//! way back into the branch of the project.
use protocol::WorktreeAction;

use super::*;
use crate::changes::worktrees::{self, Base};

/// Letters and digits in lower case with single dashes, short enough for a branch.
fn slug(text: &str) -> String {
    let words = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty());
    let name = words.collect::<Vec<_>>().join("-").to_ascii_lowercase();
    let name: String = name.chars().take(30).collect();
    name.trim_end_matches('-').to_owned()
}

async fn free_name(base: &Base, task: &str, cluster: &str) -> Result<String, ApiFailure> {
    let parts = [slug(task), slug(cluster)];
    let parts: Vec<_> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    let name = if parts.is_empty() {
        "brain/cluster".to_owned()
    } else {
        format!("brain/{}", parts.join("-"))
    };
    let mut free = name.clone();
    let mut n = 1;
    while base.has_branch(&free).await? {
        n += 1;
        free = format!("{name}-{n}");
    }
    Ok(free)
}

/// Each lead goes on in a new chat, as a chat belongs to its folder. The caller holds the
/// writer.
pub(super) async fn separate(
    state: &Shared,
    mut next: Vec<BrainTask>,
    index: usize,
    path: PathBuf,
) -> Reply<BrainTask> {
    let task = &next[index];
    let owner = task.folder.clone();
    let leads = board::waiting_leads(state, task)?;
    let movers: Vec<usize> = (0..task.members.len())
        .filter(|&i| {
            // Also those that only plan: the work that they wait for is merged into their
            // folder, and that must not be the project.
            let m = &task.members[i];
            m.folder.is_none() && leads.contains(&m.session_id)
        })
        .collect();
    if leads.is_empty() {
        return Err(bad_request("There are no steps to run"));
    }
    if movers.is_empty() {
        // Asked again after the answer was lost.
        return Ok(Json(task.clone()));
    }
    let shared = state.clone();
    if !blocking(move || shared.trust.is_trusted(&path)).await? {
        return Err(bad_request("Trust this project first"));
    }
    let base = Base::of(state, &owner).await?;
    if !base.is_whole {
        return Err(bad_request(
            "This project is a folder inside a repository. Open the top folder of the repository to give clusters their own branches.",
        ));
    }
    if !base.clean {
        return Err(bad_request(
            "Commit or discard the changes in the project first, so that every branch starts with them. You find them under Source control.",
        ));
    }
    let mut sessions = Vec::new();
    for &i in &movers {
        let id = session_id(&next[index].members[i].session_id)?;
        sessions.push(state.runner.session(id));
    }
    // Nothing may start in a chat while another takes its place.
    let mut held = Vec::new();
    for (session, &i) in sessions.iter().zip(&movers) {
        held.push(session.starting.lock().await);
        if session.is_active() {
            let name = &next[index].members[i].name;
            return Err(bad_request(&format!("Wait for {name} to finish first")));
        }
    }
    let mut moved = Vec::new();
    let mut failed = None;
    for i in movers {
        let title = next[index].title.clone();
        let member = &mut next[index].members[i];
        match branch_off(state, &base, &owner, &title, member).await {
            Ok(old) => moved.push((old, member.session_id.clone())),
            Err(e) => {
                let text = format!("{} has no branch of its own yet. {}", member.name, e.1);
                failed = Some(ApiFailure(e.0, text));
                break;
            }
        }
    }
    // Those that are ready stay so, and another press goes on with the rest.
    let updated = next[index].clone();
    if !moved.is_empty() {
        state.brain.save(next).await?;
        board::reassign(state, &updated, &moved, Some(&base.head)).await?;
        state.notify(DashboardEvent::BrainChanged);
        state.notify(DashboardEvent::FoldersChanged);
    }
    failed.map_or(Ok(Json(updated)), Err)
}

/// Returns the chat that the member had before.
async fn branch_off(
    state: &Shared,
    base: &Base,
    owner: &str,
    title: &str,
    member: &mut BrainMember,
) -> Result<String, ApiFailure> {
    let create = WorktreeAction::Create {
        name: free_name(base, title, &member.name).await?,
        agent: member.agent,
    };
    let chat = worktrees::run(state, owner.to_owned(), base.request(create))
        .await?
        .ok_or_else(routes::internal)?;
    // The user asked for this folder, which holds only what the trusted project has.
    let path = resolve(state, &chat.folder).await?;
    let shared = state.clone();
    blocking(move || shared.trust.confirm(&path))
        .await?
        .map_err(|e| not_saved("trusted.json", &e))?;
    member.folder = Some(chat.folder);
    Ok(std::mem::replace(&mut member.session_id, chat.session_id))
}

/// One after the other, so that a branch that cannot be merged keeps back none of the
/// others. The caller holds the writer.
pub(super) async fn combine(state: &Shared, task: &BrainTask) -> Reply<BrainTask> {
    board::waiting_leads(state, task)?;
    let mut merged = Vec::new();
    let mut refused = Vec::new();
    let mut into = String::new();
    for member in &task.members {
        let Some(folder) = &member.folder else {
            continue;
        };
        if let Some(step) = board::unfinished(state, task, &member.session_id) {
            refused.push(format!("{}: “{step}” is not finished.", member.name));
            continue;
        }
        // Read anew each time, as every merge moves the project on.
        let base = Base::of(state, &task.folder).await?;
        into.clone_from(&base.branch);
        let trees = worktrees::managed(state, &task.folder).await?;
        let Some(tree) = trees.into_iter().find(|t| t.folder == *folder) else {
            refused.push(format!("The branch of {} is gone.", member.name));
            continue;
        };
        if tree.ahead == 0 && tree.clean {
            continue;
        }
        let merge = base.request(WorktreeAction::Merge { tree });
        match worktrees::run(state, task.folder.clone(), merge).await {
            Ok(_) => merged.push(member.name.as_str()),
            Err(e) => refused.push(format!("{}: {}.", member.name, e.1.trim_end_matches('.'))),
        }
    }
    for folder in task.members.iter().filter_map(|m| m.folder.as_ref()) {
        if let Err(e) = worktrees::follow(state, &task.folder, folder).await {
            tracing::warn!("Could not move a merged branch on: {}", e.1);
        }
    }
    state.notify(DashboardEvent::FoldersChanged);
    if !refused.is_empty() {
        let done = match merged.as_slice() {
            [] => String::new(),
            names => format!("Merged into {into}: {}. ", names.join(", ")),
        };
        return Err(bad_request(&format!(
            "{done}Not merged. {}",
            refused.join(" ")
        )));
    }
    if merged.is_empty() {
        return Err(bad_request(
            "There is nothing to merge. The project has all the work of its clusters.",
        ));
    }
    Ok(Json(task.clone()))
}

#[cfg(test)]
mod tests {
    use super::slug;

    #[test]
    fn names_become_short_parts_of_a_branch() {
        assert_eq!(slug("  Checkout: one page! "), "checkout-one-page");
        assert_eq!(slug("../..//x.lock"), "x-lock");
        assert_eq!(slug("\u{7d50}\u{5e33}"), "");
        assert_eq!(slug(&"ab ".repeat(30)), "ab-ab-ab-ab-ab-ab-ab-ab-ab-ab");
    }
}
