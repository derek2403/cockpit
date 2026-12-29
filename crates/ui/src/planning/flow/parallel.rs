//! Prepare independent checkouts without moving the original chats or approving any work.
use super::*;
use protocol::{BrainAction, BrainTask, Changes, NewSession, WorktreeAction, WorktreeRequest};

/// Distribute each cluster's cards across copies at each dependency level. This only
/// suggests ownership. The daemon still decides readiness and enforces the project limit.
pub(super) fn groups(cards: &[BoardCard], limit: u8) -> Vec<(String, usize, Vec<String>)> {
    let mut groups: Vec<(String, usize, Vec<String>)> = vec![];
    // Completed dependencies no longer separate two otherwise ready cards.
    let pending: Vec<_> = cards
        .iter()
        .filter(|c| c.state != CardState::Done)
        .cloned()
        .collect();
    let levels = places(&pending);
    let eligible: Vec<_> = pending
        .iter()
        .zip(levels)
        .filter(|(card, _)| {
            matches!(card.state, CardState::Draft | CardState::Interrupted) && card.attempts == 0
        })
        .map(|(card, (level, _))| (card, level as usize))
        .collect();
    let mut widths = HashMap::new();
    let mut slots = HashMap::new();
    let mut used = HashMap::new();
    for &(card, level) in &eligible {
        *widths.entry(level).or_insert(0) += 1;
        slots.insert((&card.draft.session_id, level), 1usize);
    }
    if limit < 2 || widths.values().all(|&n| n < 2) {
        return groups;
    }
    // Count the existing leads first. Opening Parallel again must not keep cloning them.
    for &(_, level) in slots.keys() {
        *used.entry(level).or_insert(0) += 1;
    }
    let mut counts = HashMap::new();
    for (card, level) in eligible {
        let id = &card.draft.session_id;
        let count = counts.entry((id, level)).or_insert(0);
        let capacity = slots.get_mut(&(id, level)).unwrap();
        let occupied = used.get_mut(&level).unwrap();
        if *count >= *capacity && *occupied < limit {
            *capacity += 1;
            *occupied += 1;
        }
        let slot = *count % *capacity;
        *count += 1;
        if let Some(group) = groups
            .iter_mut()
            .find(|(source, n, _)| source == id && *n == slot)
        {
            group.2.push(card.id.clone());
        } else {
            groups.push((id.clone(), slot, vec![card.id.clone()]));
        }
    }
    groups
}

#[derive(Clone)]
struct Worker {
    source: BrainMember,
    cards: Vec<String>,
    name: String,
    branch: String,
    chat: RwSignal<Option<NewSession>>,
    attached: RwSignal<bool>,
}

async fn prepare(
    br: BoardRoom,
    task: BrainTask,
    workers: Vec<Worker>,
    trust: bool,
) -> Result<(), api::Failure> {
    let cockpit = br.room.cockpit;
    let settings = cockpit.settings.get_value();
    if !trust {
        let path = format!("/api/folders/{}/changes", encode(&task.folder));
        let changes: Changes = api::exchange(&settings, "GET", &path, None, 60000).await?;
        let (Some(branch), Some(head)) = (changes.branch, changes.head) else {
            return Err(api::Failure::Refused(
                "Choose a branch with a commit first.".into(),
            ));
        };
        for w in workers {
            if w.chat.try_get_untracked().is_none() {
                return Ok(());
            }
            if w.chat.get_untracked().is_some() {
                continue;
            }
            let request = WorktreeRequest {
                branch: branch.clone(),
                head: head.clone(),
                action: WorktreeAction::Create {
                    name: w.branch,
                    agent: w.source.agent,
                },
            };
            let chat: NewSession = api::exchange(
                &settings,
                "POST",
                &format!("{path}/worktrees"),
                serde_json::to_string(&request).ok(),
                330000,
            )
            .await?;
            w.chat.try_set(Some(chat));
            cockpit.refresh_folders();
        }
    } else {
        for w in workers {
            let Some(Some(chat)) = w.chat.try_get_untracked() else {
                return Ok(());
            };
            if w.attached.get_untracked() {
                continue;
            }
            api::trust(&settings, &chat.folder).await?;
            let action = BrainAction::Attach {
                id: task.id.clone(),
                name: w.name,
                session_id: chat.session_id,
                folder: Some(chat.folder),
                copy_from: Some(w.source.session_id),
            };
            let saved: BrainTask = api::exchange(
                &settings,
                "POST",
                "/api/brain",
                serde_json::to_string(&action).ok(),
                60000,
            )
            .await?;
            w.attached.try_set(true);
            cockpit.brain.saved(saved);
        }
    }
    Ok(())
}

#[component]
pub(super) fn Parallel(br: BoardRoom, open: RwSignal<bool>) -> impl IntoView {
    br.room
        .task
        .get_untracked()
        .map(|task| panel(br, open, task))
}

fn panel(br: BoardRoom, open: RwSignal<bool>, task: BrainTask) -> impl IntoView {
    let board = br.board.get_untracked().unwrap_or_default();
    let mut workers = vec![];
    let stamp = dom::now_ms();
    for (id, slot, cards) in groups(&board.cards, board.max_parallel) {
        let Some(source) = task.members.iter().find(|m| m.session_id == id) else {
            continue;
        };
        if (source.folder.is_some() && slot == 0) || source.helper.is_some() {
            continue;
        }
        let n = workers.len() + 1;
        workers.push(Worker {
            source: source.clone(),
            cards,
            name: format!(
                "{} · {n}",
                source.name.chars().take(110).collect::<String>()
            ),
            branch: format!("brain/run-{stamp}-{n}"),
            chat: RwSignal::new(None),
            attached: RwSignal::new(false),
        });
    }
    let task = StoredValue::new(task);
    let dialog = modal();
    let busy = RwSignal::new(false);
    let error = RwSignal::new(String::new());
    let workers = StoredValue::new(workers);
    let ready = move || workers.with_value(|ws| ws.iter().all(|w| w.chat.with(Option::is_some)));
    let close = move || open.set(false);
    let proceed = move |_| {
        if busy.get_untracked() {
            return;
        }
        let trust = untrack(ready);
        busy.set(true);
        error.set(String::new());
        spawn_local(async move {
            let result = prepare(br, task.get_value(), workers.get_value(), trust).await;
            if busy.try_set(false).is_some() {
                return;
            }
            if let Err(e) = result {
                error.set(e.message());
                return;
            }
            if trust {
                if br.board.with_untracked(|b| b.as_ref().map(|b| b.revision))
                    != Some(board.revision)
                {
                    error.set("The board changed. Assign the new clusters on the cards.".into());
                    return;
                }
                let mut assignments = vec![];
                for w in workers.get_value() {
                    let Some(chat) = w.chat.get_untracked() else {
                        return;
                    };
                    assignments.extend(w.cards.into_iter().map(|id| (id, chat.session_id.clone())));
                }
                br.act(BoardAction::Distribute { assignments });
                close();
            }
        });
    };
    view! {
        <dialog class="dialog brain-dialog" node_ref=dialog aria-label="Parallel steps" on:close=move |_| close()
            on:cancel=move |e: web_sys::Event| if busy.get_untracked() { e.prevent_default() }>
            <div class="dialog-head"><h2>"Parallel steps"</h2></div>
            <div class="brain-fields">
                <p>{format!("Up to {} steps can work at once. Change this in Checks. Dependencies still wait.", board.max_parallel)}</p>
                {if board.max_parallel < 2 {
                    "Increase the limit to at least two to enable parallel runs."
                } else if workers.with_value(Vec::is_empty) {
                    "Independent steps in separate checkouts can already run together. Shared checkouts and retries run in sequence."
                } else {
                    "Create separate branches from the current commit for unstarted steps. Each copy uses a fresh chat with the same agent settings. Uncommitted edits stay here. Review the assignments before running."
                }}
                {workers.get_value().into_iter().map(|w| view!{
                    <div><b>{w.name}</b>" · "{crate::format::plural(w.cards.len() as u32, "step")}
                        <p class="muted">{w.branch}</p>
                        {move || w.chat.get().map(|c| view!{<p>{c.folder}</p>})}
                    </div>
                }).collect_view()}
                {move || (!error.get().is_empty()).then(||view!{<p role="alert">{error}</p>})}
            </div>
            <div class="brain-buttons">
                <button type="button" class="button" disabled=busy on:click=move |_| close()>"Close"</button>
                {(!workers.with_value(Vec::is_empty)).then(||view!{
                    <button type="button" class="button is-primary" disabled=busy on:click=proceed>
                        {move || if busy.get() {"Preparing…"} else if ready() {"Trust folders and assign"} else {"Create copies"}}
                    </button>
                })}
            </div>
        </dialog>
    }
}
