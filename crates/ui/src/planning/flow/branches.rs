//! Clusters that share the folder of the project work one after the other. With a branch and
//! a folder for each they work at the same time, and are merged when they are done.
use super::*;
use protocol::{BrainAction, BrainTask};

/// Making folders and merging can take git a while in a large project.
const TIMEOUT_MS: u32 = 330_000;

impl BoardRoom {
    /// The leads with steps to run, if one of them still works in the folder of the project.
    pub(super) fn sharing(self) -> Vec<BrainMember> {
        let ready = self.cards();
        let ready = ready.iter().filter(|c| can_change(c.state));
        let mut leads: Vec<BrainMember> = vec![];
        for card in ready {
            if leads.iter().all(|m| m.session_id != card.draft.session_id) {
                leads.extend(self.member(&card.draft.session_id));
            }
        }
        if leads.iter().all(|m| m.folder.is_some()) {
            leads.clear();
        }
        leads
    }

    pub(super) fn has_own_branches(self) -> bool {
        self.room.task.with(|t| {
            let mut members = t.iter().filter(|t| !t.done).flat_map(|t| &t.members);
            members.any(|m| m.folder.is_some())
        })
    }

    async fn ask(self, action: BrainAction) -> Result<(), api::Failure> {
        let cockpit = self.room.cockpit;
        let settings = cockpit.settings.get_value();
        let body = serde_json::to_string(&action).ok();
        let saved =
            api::exchange::<BrainTask>(&settings, "POST", "/api/brain", body, TIMEOUT_MS).await;
        cockpit.refresh_folders();
        saved.map(|saved| cockpit.brain.saved(saved))
    }
}

/// Shown over the steps when Run would have clusters wait for each other.
#[component]
pub(super) fn Ask(br: BoardRoom) -> impl IntoView {
    let dialog = modal();
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let names: Vec<_> = untrack(|| br.sharing());
    let names: Vec<_> = names
        .into_iter()
        .map(|m| (m.agent, m.name, m.folder.is_some()))
        .collect();
    let count = names.len();
    let separate = move |_| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        let id = br.room.id.get_value();
        spawn_local(async move {
            let settings = br.room.cockpit.settings.get_value();
            let path = format!("/api/brain/board?id={}", encode(&id));
            // The steps have other chats now, so they are read again before they start.
            let result = match br.ask(BrainAction::Separate { id }).await {
                Ok(()) => {
                    api::exchange::<Board>(&settings, "GET", &path, None, api::REQUEST_TIMEOUT_MS)
                        .await
                }
                Err(e) => Err(e),
            };
            if busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(board) => {
                    br.revision.update_value(|n| *n += 1);
                    br.board.set(Some(board));
                    br.run();
                }
                Err(e) => error.set(Some(e.message())),
            }
        });
    };
    view! {
        <dialog class="dialog brain-dialog" node_ref=dialog aria-label="Work at the same time"
            on:close=move |_| br.asking.set(false)
            on:cancel=move |e: web_sys::Event| if busy.get_untracked() { e.prevent_default() }>
            <div class="dialog-head"><h2>"Work at the same time?"</h2></div>
            <div class="brain-fields">
                <p>{format!("These {count} clusters share one folder, so only one can work at a time. With a branch each, they work side by side.")}</p>
                <ul class="flow-branches">
                    {names.into_iter().map(|(agent, name, is_own)| view! {
                        <li><AgentMark agent=agent /><b>{name}</b>
                            <span><Icon glyph=Glyph::Branch />{if is_own { "Has its own branch" } else { "Gets its own branch" }}</span></li>
                    }).collect_view()}
                </ul>
                <p class="muted">"Each gets a trusted copy of the project from the last commit, and goes on in a new chat. A step that waits for another gets its work merged in. Files that git ignores, such as .env and node_modules, are not in the copies. Nothing is pushed."</p>
                {move || error.get().map(|e| view! { <p class="error-box" role="alert">{e}</p> })}
            </div>
            <div class="brain-buttons">
                <button type="button" class="button" disabled=busy on:click=move |_| br.asking.set(false)>"Cancel"</button>
                <button type="button" class="button" disabled=busy on:click=move |_| br.run()>"One at a time"</button>
                <button type="button" class="button is-primary" disabled=busy on:click=separate>
                    {move || if busy.get() { "Making the branches\u{2026}" } else { "Own branches and run" }}
                </button>
            </div>
        </dialog>
    }
}

/// Brings the branches of all clusters into the one of the project.
#[component]
pub(super) fn Merge(br: BoardRoom) -> impl IntoView {
    let merge = move |_| {
        let folder = br
            .room
            .task
            .with_untracked(|t| t.as_ref().map(|t| t.folder.clone()));
        let Some(folder) = folder else { return };
        let question = format!(
            "Merge the branches of all clusters into {folder}? A branch that does not fit is left as it is. Nothing is pushed."
        );
        if br.busy.get_untracked() || !window().confirm_with_message(&question).unwrap_or(false) {
            return;
        }
        br.busy.set(true);
        br.error.set(None);
        br.merged.set(None);
        let id = br.room.id.get_value();
        spawn_local(async move {
            let result = br.ask(BrainAction::Combine { id }).await;
            if br.busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(()) => br.merged.set(Some(
                    "Everything is merged. Look at it under Source control. Nothing is pushed."
                        .into(),
                )),
                Err(e) => br.error.set(Some(e.message())),
            }
        });
    };
    view! {
        <button type="button" class="button" disabled=move || br.is_locked() on:click=merge>
            <Icon glyph=Glyph::Branch />"Merge branches"
        </button>
    }
}
