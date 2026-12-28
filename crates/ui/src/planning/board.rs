use super::Room;
use crate::{
    agent::AgentMark,
    api,
    icons::{Glyph, Icon},
    route::encode,
};
use leptos::{html, prelude::*};
use protocol::{Board, BoardAction, BoardCard, BoardRequest, CardDraft, CardState};
use wasm_bindgen_futures::spawn_local;

#[derive(Clone, Copy)]
pub(super) struct BoardRoom {
    room: Room,
    board: RwSignal<Option<Board>>,
    busy: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    editing: RwSignal<Option<CardDraft>>,
    editing_id: RwSignal<Option<String>>,
    detail: RwSignal<Option<String>>,
    revision: StoredValue<u64>,
    revise: RwSignal<bool>,
    settings: RwSignal<bool>,
}
impl BoardRoom {
    fn load(self) {
        self.revision.update_value(|n| *n += 1);
        let stamp = self.revision.get_value();
        let settings = self.room.cockpit.settings.get_value();
        let path = format!("/api/brain/board?id={}", encode(&self.room.id.get_value()));
        spawn_local(async move {
            let result =
                api::exchange(&settings, "GET", &path, None, api::REQUEST_TIMEOUT_MS).await;
            if self.revision.try_get_value() != Some(stamp) {
                return;
            }
            match result {
                Ok(board) => {
                    self.board.set(Some(board));
                }
                Err(e) => {
                    self.error.set(Some(e.message()));
                    self.room.cockpit.check(&e);
                }
            }
        });
    }
    fn act(self, action: BoardAction) {
        if self.busy.get_untracked() {
            return;
        }
        let Some(board) = self.board.get_untracked() else {
            return;
        };
        self.busy.set(true);
        self.error.set(None);
        let req = BoardRequest {
            id: self.room.id.get_value(),
            revision: board.revision,
            action,
        };
        let body = serde_json::to_string(&req).expect("serializable board request");
        let settings = self.room.cockpit.settings.get_value();
        spawn_local(async move {
            let result = api::exchange::<Board>(
                &settings,
                "POST",
                "/api/brain/board",
                Some(body),
                api::REQUEST_TIMEOUT_MS,
            )
            .await;
            if self.busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(board) => {
                    self.revision.update_value(|n| *n += 1);
                    self.board.set(Some(board));
                    self.editing.set(None);
                    self.revise.set(false);
                    self.settings.set(false);
                    self.room.cockpit.brain.plan_changes.set(());
                }
                Err(e) => {
                    self.error.set(Some(e.message()));
                    self.room.cockpit.check(&e);
                    self.load();
                }
            }
        });
    }
}

pub(super) fn import_message(room: Room, message_id: String) {
    let settings = room.cockpit.settings.get_value();
    if room.busy.get_untracked() {
        return;
    }
    room.busy.set(true);
    let id = room.id.get_value();
    let path = format!("/api/brain/board?id={}", encode(&id));
    spawn_local(async move {
        match api::exchange::<Board>(&settings, "GET", &path, None, api::REQUEST_TIMEOUT_MS).await {
            Ok(board) => {
                let req = BoardRequest {
                    id,
                    revision: board.revision,
                    action: BoardAction::Import {
                        message: message_id,
                    },
                };
                let body = serde_json::to_string(&req).expect("serializable board import");
                match api::exchange::<Board>(
                    &settings,
                    "POST",
                    "/api/brain/board",
                    Some(body),
                    api::REQUEST_TIMEOUT_MS,
                )
                .await
                {
                    Ok(_) => {
                        if room.tab.is_disposed() {
                            return;
                        }
                        room.cockpit.brain.plan_changes.set(());
                        room.tab.set(true);
                    }
                    Err(e) => {
                        room.error.try_set(Some(e.message()));
                    }
                }
            }
            Err(e) => {
                room.error.try_set(Some(e.message()));
            }
        }
        room.busy.try_set(false);
    });
}

#[component]
pub(super) fn BoardView(room: Room) -> impl IntoView {
    let card_key = StoredValue::new(format!("cockpit.card.{}", room.id.get_value()));
    let detail = RwSignal::new(crate::dom::storage::get(&card_key.get_value()));
    Effect::new(move || {
        crate::dom::storage::set(
            &card_key.get_value(),
            detail.get().as_deref().unwrap_or_default(),
        )
    });
    let br = BoardRoom {
        room,
        board: RwSignal::default(),
        busy: RwSignal::default(),
        error: RwSignal::default(),
        editing: RwSignal::default(),
        editing_id: RwSignal::default(),
        detail,
        revision: StoredValue::default(),
        revise: RwSignal::default(),
        settings: RwSignal::default(),
    };
    Effect::new(move || {
        room.cockpit.brain.plan_changes.track();
        br.load();
    });
    let active = room.cockpit.brain.active_cards;
    Effect::new(move || {
        active.set(br.board.with(|board| {
            board
                .iter()
                .flat_map(|b| &b.cards)
                .filter(|c| lane(CardState::Running, c.state))
                .map(|c| {
                    (
                        c.draft.session_id.clone(),
                        format!("{} · {}", state_name(c.state), c.draft.title),
                    )
                })
                .collect()
        }));
    });
    on_cleanup(move || {
        active.try_set(Vec::new());
    });
    let new = move |_| {
        br.settings.set(false);
        br.error.set(None);
        br.editing_id.set(None);
        br.revise.set(false);
        br.editing.set(Some(CardDraft::default()));
    };
    let filter = RwSignal::new("All");
    let scroller = NodeRef::<html::Section>::new();
    let position = StoredValue::new(format!("cockpit.scroll.{}", room.id.get_value()));
    let restored = StoredValue::new(false);
    Effect::new(move || {
        if br.board.with(Option::is_some)
            && !restored.get_value()
            && let Some(el) = scroller.get()
        {
            restored.set_value(true);
            if let Some(y) =
                crate::dom::storage::get(&position.get_value()).and_then(|s| s.parse::<i32>().ok())
            {
                el.set_scroll_top(y);
            }
        }
    });
    let lanes: [(CardState, &str); 4] = [
        (CardState::Draft, "Backlog"),
        (CardState::Running, "Working"),
        (CardState::Review, "Review"),
        (CardState::Done, "Done"),
    ];
    let disabled = move || {
        br.busy.get()
            || room.task.with(|t| t.as_ref().is_none_or(|t| t.done))
            || br.board.with(Option::is_none)
    };
    let no_plan = move || {
        disabled()
            || br.board.with(|b| {
                b.as_ref().is_none_or(|b| {
                    b.commands.is_empty() || !b.cards.iter().any(|c| c.state == CardState::Draft)
                })
            })
    };
    let preview = RwSignal::new(false);
    let reviewed_revision = StoredValue::new(None::<u64>);
    let changed =
        move || br.board.with(|b| b.as_ref().map(|b| b.revision)) != reviewed_revision.get_value();
    let review = move |_| {
        reviewed_revision.set_value(br.board.with_untracked(|b| b.as_ref().map(|b| b.revision)));
        preview.set(true);
    };
    let review_label = move || {
        let n = br.board.with(|b| {
            b.iter()
                .flat_map(|b| &b.cards)
                .filter(|c| c.state == CardState::Draft)
                .count()
        });
        if n == 0 {
            "Review plan".into()
        } else {
            format!("Review {}", crate::format::plural(n as u32, "draft"))
        }
    };
    let approve = move |_| {
        if changed() {
            return;
        }
        let Some(board) = br.board.get_untracked() else {
            return;
        };
        let Some(task) = room.task.get_untracked() else {
            return;
        };
        let mut ids = Vec::new();

        for c in board.cards.iter().filter(|c| c.state == CardState::Draft) {
            if !task
                .members
                .iter()
                .any(|m| m.session_id == c.draft.session_id)
            {
                preview.set(false);
                br.error.set(Some(format!(
                    "Assign a lead to “{}” before approving the plan.",
                    c.draft.title
                )));
                return;
            };
            ids.push(c.id.clone());
        }
        if !ids.is_empty() {
            preview.set(false);
            br.act(BoardAction::Start { cards: ids });
        }
    };
    let settings = move |_| {
        br.error.set(None);
        br.editing_id.set(None);
        br.revise.set(false);
        br.settings.set(true);
        br.editing.set(Some(CardDraft::default()));
    };
    let progress = move || {
        br.board.with(|b| {
            b.as_ref()
                .map(|b| {
                    let accepted = b
                        .cards
                        .iter()
                        .filter(|c| c.state == CardState::Done)
                        .count();
                    if b.commands.is_empty() {
                        "Set project checks before approving cards.".into()
                    } else {
                        format!(
                            "{accepted} of {} done · Up to {} at once",
                            b.cards.len(),
                            b.max_parallel
                        )
                    }
                })
                .unwrap_or_else(|| "Loading cards…".into())
        })
    };
    view! {
        <section class="brain-board" aria-label="Task board" node_ref=scroller on:scroll=move |_|{
            if let Some(el)=scroller.get(){crate::dom::storage::set(&position.get_value(),&el.scroll_top().to_string());}
        }>
            <nav class="board-filters" aria-label="Filter cards">
                {["All", "Failed", "Interrupted", "Review", "Working", "Waiting", "Done"].into_iter().map(|name|{
                    let count=move ||br.board.with(|b|b.iter().flat_map(|b|&b.cards).filter(|c|matches_filter(name,c.state)).count());
                    view!{<button type="button" data-filter=name aria-pressed=move ||(filter.get()==name).to_string()
                        hidden=move || name!="All" && count()==0 && filter.get()!=name
                        on:click=move |_|{filter.set(name);if let Some(el)=scroller.get(){el.set_scroll_top(0);}}>
                        {name}" "<b>{count}</b>
                    </button>}
                }).collect_view()}
            </nav>
            <header class="board-head">
                <p>{progress}</p>
                <div class="board-actions">
                    <button class="button" disabled=disabled on:click=settings><Icon glyph=Glyph::Settings/>"Project checks"</button>
                    <button class="button" disabled=disabled on:click=new><Icon glyph=Glyph::Plus/>"Add card"</button>
                    <button class="button is-primary" disabled=no_plan on:click=review>{review_label}</button>
                    {move ||preview.get().then(||view!{
                        <dialog class="dialog board-modal" aria-label="Review plan" node_ref=modal() on:close=move |_|preview.set(false)>
                            <div class="board-detail">
                                <h3>"Review plan"</h3>
                                {move || br.board.get().zip(room.task.get()).map(|(board,task)|view!{<Preview board=board task=task room=room/>})}
                                <Show when=changed><p role="alert" class="board-error">"The board changed. Reopen the preview to confirm the updated plan."</p></Show>
                                <footer class="board-actions">
                                    <button class="button" on:click=move |_|preview.set(false)>"Cancel"</button>
                                    <button class="button is-primary" disabled=move ||no_plan()||changed() on:click=approve>"Approve plan"</button>
                                </footer>
                            </div>
                        </dialog>
                    })}
                </div>
            </header>
            {move || br.error.get().map(|e|view!{
                <p class="board-error" role="alert">{e}
                    <button class="button" on:click=move |_|{br.error.set(None);br.load()}>"Reload"</button>
                </p>
            })}
            <div class="board-lanes" class:filtered=move||filter.get()!="All">
                {lanes.into_iter().map(|(state,label)| {
                    let cards=move ||br.board.with(|b|b.as_ref().map(|b|b.cards.iter().filter(|c| lane(state,c.state) && matches_filter(filter.get(),c.state)).cloned().collect::<Vec<_>>()).unwrap_or_default());
                    let sorted=move ||{let mut rows=cards();rows.sort_by_key(|c|priority(c.state));rows};
                    view! {
                        <section class="board-lane" aria-label=label hidden=move || filter.get()!="All" && cards().is_empty()>
                            <header><h4>{label}</h4><span>{move ||cards().len()}</span></header>
                            {move ||sorted().into_iter().map(|card|view!{<Card room=br card=card />}).collect_view()}
                            {(state==CardState::Draft).then(||view!{
                                <button hidden=move||filter.get()!="All" class="board-add" disabled=disabled on:click=new><Icon glyph=Glyph::Plus/>"Add card"</button>
                            })}
                        </section>
                    }
                }).collect_view()}
            </div>
            <Show when=move ||filter.get()!="All" && br.board.with(|b|b.as_ref().is_some_and(|b|!b.cards.iter().any(|c|matches_filter(filter.get(),c.state))))>
                <button class="button" on:click=move |_|filter.set("All")>"No cards left here · Show all"</button>
            </Show>
            {move || br.editing.get().map(|draft|view!{<Editor room=br draft=draft />})}
            {move || br.detail.get().and_then(|id|br.board.with(|b|b.as_ref()?.cards.iter().find(|c|c.id==id).cloned())).map(|card|view!{<Detail room=br card=card />})}
        </section>
    }
}
fn checkout_busy(occupied: &std::collections::HashSet<&str>, project: &str, folder: &str) -> bool {
    !occupied.is_empty()
        && (folder == project || occupied.contains(project) || occupied.contains(folder))
}

fn checkout(room: Room, folder: &str) -> String {
    room.cockpit.folders.with(|f| {
        f.value
            .iter()
            .flatten()
            .find(|f| f.name == folder)
            .and_then(|f| f.git_branch.as_ref())
            .map(|branch| format!("{folder} · {branch}"))
            .unwrap_or_else(|| folder.to_owned())
    })
}

#[component]
fn Preview(board: Board, task: protocol::BrainTask, room: Room) -> impl IntoView {
    let mut occupied = std::collections::HashSet::new();
    let mut slots = usize::from(board.max_parallel);
    let owner = |c: &BoardCard| {
        task.members
            .iter()
            .find(|m| m.session_id == c.draft.session_id)
    };
    let mut rows = vec![];
    for card in board
        .cards
        .iter()
        .filter(|c| lane(CardState::Running, c.state))
    {
        slots = slots.saturating_sub(1);
        if let Some(m) = owner(card) {
            occupied.insert(m.folder.as_deref().unwrap_or(&task.folder));
        }
    }
    let mut ready = 0;
    for card in board.cards.iter().filter(|c| c.state == CardState::Draft) {
        let mut status = "Assign a lead".to_string();
        let mut who = String::new();
        if let Some(m) = owner(card) {
            let folder = m.folder.as_deref().unwrap_or(&task.folder);
            who = format!("{} · {}", m.name, checkout(room, folder));
            let needs = board
                .cards
                .iter()
                .filter(|c| card.draft.depends_on.contains(&c.id))
                .map(|c| c.draft.title.as_str())
                .collect::<Vec<_>>();
            status = if !needs.is_empty() {
                format!(
                    "Requires acceptance and merge verification · {}",
                    needs.join(", ")
                )
            } else if checkout_busy(&occupied, &task.folder, folder) {
                "Waiting for checkout".into()
            } else if slots == 0 {
                "Waiting for capacity".into()
            } else {
                slots -= 1;
                occupied.insert(folder);
                ready += 1;
                "Ready for scheduling".into()
            };
        }
        rows.push(view!{<div class="preview-row"><b>{card.draft.title.clone()}</b><p>{who}</p><small>{status}</small></div>});
    }
    let n = rows.len();
    view! {
        <p>{format!("{ready} ready before live checks · Up to {} at once across this project",board.max_parallel)}</p>
        {rows}
        <h4>"Project checks"</h4><pre>{board.commands.join("\n")}</pre>
        <p>{format!("One lead turn per card plus one possible repair each. Up to {} lead turns.",2*n)}</p>
        <p class="board-note">"The scheduler verifies merges, checkout availability, provider limits and budgets. You decide what to merge or push."</p>
    }
}

fn priority(state: CardState) -> u8 {
    match state {
        CardState::Failed | CardState::Interrupted => 0,
        CardState::Review => 1,
        CardState::Running | CardState::Checking => 2,
        CardState::Queued => 3,
        CardState::Draft => 4,
        CardState::Done => 5,
    }
}
fn matches_filter(name: &str, state: CardState) -> bool {
    match name {
        "All" => true,
        "Working" => lane(CardState::Running, state),
        "Waiting" => matches!(state, CardState::Queued | CardState::Draft),
        _ => name == state_name(state),
    }
}
fn lane(group: CardState, state: CardState) -> bool {
    match group {
        CardState::Draft => matches!(
            state,
            CardState::Draft | CardState::Queued | CardState::Failed | CardState::Interrupted
        ),
        CardState::Running => matches!(state, CardState::Running | CardState::Checking),
        other => state == other,
    }
}
fn state_name(state: CardState) -> &'static str {
    match state {
        CardState::Draft => "Draft",
        CardState::Queued => "Queued",
        CardState::Running => "Running",
        CardState::Checking => "Checking",
        CardState::Review => "Review",
        CardState::Failed => "Failed",
        CardState::Interrupted => "Interrupted",
        CardState::Done => "Done",
    }
}

#[component]
fn Card(room: BoardRoom, card: BoardCard) -> impl IntoView {
    let lead = room.room.task.with(|task| {
        task.as_ref()?
            .members
            .iter()
            .find(|member| member.session_id == card.draft.session_id)
            .cloned()
    });
    let card_id = card.id.clone();
    let title = card.draft.title.clone();
    let card_state = card.state;
    let assigned = lead.is_some();
    let needs = room.board.with_untracked(|b| {
        b.as_ref()
            .map(|b| {
                b.cards
                    .iter()
                    .filter(|c| card.draft.depends_on.contains(&c.id) && c.state != CardState::Done)
                    .map(|c| c.draft.title.clone())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    });
    let edit = move |revise: bool| {
        room.error.set(None);
        room.settings.set(false);
        room.editing_id.set(Some(card_id.clone()));
        room.revise.set(revise);
        room.editing.set(Some(card.draft.clone()));
    };
    let edit = Callback::new(edit);
    let id = StoredValue::new(card.id);
    view! {
        <article class="board-card" data-state=state_name(card_state) style:order=priority(card_state).to_string()>
            <button class="board-card-title" on:click=move |_| room.detail.set(Some(id.get_value()))>
                <b>{title}</b><span>{state_name(card_state)}</span>
            </button>
            {lead.map(|member| {
                let name = member.name.clone(); let agent = member.agent; let session_id = member.session_id.clone();
                let folder = member.folder.clone().unwrap_or_else(|| room.room.task.with(|task|task.as_ref().map(|task|task.folder.clone()).unwrap_or_default()));
                view! { <button class="board-lead" on:click=move |_| room.room.cockpit.navigate(folder.clone(), Some(session_id.clone()), false)><AgentMark agent=agent/>{name}</button> }
            })}
            {(!assigned).then(||view!{<small class="board-blocker">"Choose a lead"</small>})}
            {(!needs.is_empty()).then(||view!{<small>{format!("Needs {needs}")}</small>})}
            {(!card.error.is_empty()).then(||view!{<small class="board-blocker">{card.error.clone()}</small>})}
            {(card_state!=CardState::Done).then(||view!{
                <div class="board-card-actions">
                    {matches!(card_state,CardState::Running|CardState::Checking|CardState::Queued).then(||view!{
                        <button class="button" disabled=room.busy on:click=move |_|room.act(BoardAction::Stop{card:id.get_value()})>"Stop"</button>
                    })}
                    {(card_state==CardState::Review).then(||view!{
                        <button class="button is-primary" disabled=room.busy on:click=move |_|room.act(BoardAction::Accept{card:id.get_value()})>"Accept"</button>
                    })}
                    {matches!(card_state,CardState::Review|CardState::Failed).then(||view!{
                        <button class="button" disabled=room.busy on:click=move |_|edit.run(true)>"Revise"</button>
                    })}
                    {matches!(card_state, CardState::Draft | CardState::Failed | CardState::Interrupted).then(||view!{
                        <button class="button" disabled=room.busy on:click=move |_|edit.run(false)>"Edit card"</button>
                        <button class="icon-button" disabled=room.busy aria-label="Delete card" on:click=move |_|{
                            if web_sys::window().is_some_and(|w|w.confirm_with_message("Delete this card?").unwrap_or(false)){
                                room.act(BoardAction::Delete{card:id.get_value()});
                            }
                        }><Icon glyph=Glyph::Trash/></button>
                    })}
                    {(card_state==CardState::Queued && !card.error.is_empty()).then(||view!{
                        <button class="button" disabled=room.busy on:click=move |_|room.act(BoardAction::Refresh)>"Check merges"</button>
                    })}
                </div>
            })}
        </article>
    }
}

#[component]
fn Editor(room: BoardRoom, draft: CardDraft) -> impl IntoView {
    let settings = room.settings.get_untracked();
    let title = RwSignal::new(draft.title);
    let details = RwSignal::new(draft.details);
    let session = RwSignal::new(draft.session_id);
    let deps = RwSignal::new(draft.depends_on);
    let commands = RwSignal::new(room.board.with_untracked(|b| {
        b.as_ref()
            .map(|b| b.commands.join("\n"))
            .unwrap_or_default()
    }));
    let parallel = RwSignal::new(
        room.board
            .with_untracked(|b| b.as_ref().map(|b| b.max_parallel).unwrap_or(2)),
    );
    let id = room.editing_id.get_untracked();
    let id_exists = id.is_some();
    let excluded_id = StoredValue::new(id.clone());
    let feedback = RwSignal::new(String::new());
    let revising = room.revise.get_untracked();
    let leads = room.room.task.with_untracked(|task| {
        task.as_ref()
            .map(|task| task.members.clone())
            .unwrap_or_default()
    });
    let dialog = modal();
    let save = move |_| {
        if settings {
            let cmds: Vec<String> = commands
                .get_untracked()
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .take(17)
                .collect();
            if cmds.len() > 16 || parallel.get_untracked() < 1 || parallel.get_untracked() > 8 {
                room.error.set(Some(
                    "Use up to 16 commands and a limit of 1–8 cards.".into(),
                ));
                return;
            }
            room.act(BoardAction::Settings {
                commands: cmds,
                max_parallel: parallel.get_untracked(),
            });

            return;
        }
        if revising {
            let text = feedback.get_untracked();
            if text.trim().is_empty() {
                return;
            }
            room.act(BoardAction::Revise {
                card: id.clone().unwrap_or_default(),
                feedback: text,
            });

            return;
        }
        if title.get_untracked().trim().is_empty() || session.get_untracked().is_empty() {
            return;
        }
        room.act(BoardAction::Save {
            card: id.clone(),
            draft: CardDraft {
                title: title.get_untracked().trim().to_owned(),
                details: details.get_untracked(),
                session_id: session.get_untracked(),
                depends_on: deps.get_untracked(),
            },
        });
    };
    view! {
       <dialog class="dialog board-modal" node_ref=dialog aria-labelledby="board-editor-title"
           on:close=move |_|{room.editing.set(None);room.error.set(None)}>
       <form class="board-editor" on:submit=move |e|{e.prevent_default();save(())}>
       <h3 id="board-editor-title">{if settings{"Project checks"}else if revising{"Revise card"}else if id_exists{"Edit card"}else{"New card"}}</h3>
    <Show when=move ||revising><label>"Feedback for the lead"<textarea required rows="4" prop:value=move||feedback.get() on:input=move|e|feedback.set(event_target_value(&e)) /></label></Show>
       <Show when=move ||settings>
           <label>"Commands (one per line, up to 16)"
               <textarea rows="5" spellcheck="false" placeholder="cargo test" prop:value=move||commands.get()
                   on:input=move|e|commands.set(event_target_value(&e)) />
           </label>
           <label>"Maximum parallel cards (1–8)"
               <input type="number" min="1" max="8" required prop:value=move||parallel.get().to_string()
                   on:input=move|e|parallel.set(event_target_value(&e).parse().unwrap_or(2)) />
           </label>
           <p class="board-note">"These checks apply to every task in this project. Cockpit runs each line in the lead’s checkout using /bin/sh. Only enter commands you trust. A failed check allows one repair turn."</p>
       </Show>
       <Show when=move ||!settings && !revising>
           <label>"Title"
               <input required maxlength="120" prop:value=move||title.get() on:input=move|e|title.set(event_target_value(&e)) />
           </label>
           <label>"Instructions"
               <textarea rows="4" maxlength="8000" prop:value=move||details.get() on:input=move|e|details.set(event_target_value(&e)) />
           </label>
           <label>"Lead"
               <select required prop:value=move||session.get() on:change=move|e|session.set(event_target_value(&e))>
                   <option value="">"Choose a lead"</option>
                   {leads.clone().into_iter().map(|m|{
                       let label=if m.helper.is_some(){"helper"}else if m.options.plan{"plan only"}
                           else if m.folder.is_some(){"managed checkout"}else{"shared checkout"};
                       let selected = m.session_id == session.get_untracked();
                       view!{<option value=m.session_id selected=selected>{format!("{} · {label}",m.name)}</option>}
                   }).collect_view()}
               </select>
           </label>
           <fieldset class="board-deps">
               <legend>"Prerequisites"</legend>
               {move||room.board.with(|b|b.as_ref().map(|b|b.cards.iter()
                   .filter(|c|Some(c.id.as_str())!=excluded_id.get_value().as_deref())
                   .map(|c|{
                       let cid=StoredValue::new(c.id.clone());
                       let label=c.draft.title.clone();
                       view!{<label class="board-check">
                           <input type="checkbox" prop:checked=move||deps.with(|ds|ds.contains(&cid.get_value()))
                               on:change=move |_|deps.update(|ds|{
                                   let key=cid.get_value();
                                   if ds.contains(&key) {ds.retain(|d|*d!=key)} else {ds.push(key)}
                               })/>
                           {label}
                       </label>}
                   }).collect_view()).unwrap_or_default())}
           </fieldset>
           <p class="board-note">"Shared checkouts run one card at a time. Each parallel lead needs a separate managed checkout."</p>
       </Show>
       {move ||room.error.get().map(|e|view!{<div class="board-error" role="alert">{e}</div>})}
       <footer><button type="button" class="button" on:click=move |_|{room.editing.set(None);room.error.set(None)}>"Cancel"</button><button type="submit" class="button is-primary" disabled=room.busy>{if settings{"Save settings"}else if revising{"Save revision"}else{"Save card"}}</button></footer>
       </form></dialog>}
}

#[component]
fn Detail(room: BoardRoom, card: BoardCard) -> impl IntoView {
    let dialog = modal();
    let id = StoredValue::new(card.id);
    let draft = StoredValue::new(card.draft.clone());
    let edit = move |revise| {
        room.detail.set(None);
        room.error.set(None);
        room.settings.set(false);
        room.editing_id.set(Some(id.get_value()));
        room.revise.set(revise);
        room.editing.set(Some(draft.get_value()));
    };
    let lead = room.room.task.with_untracked(|t| {
        let task = t.as_ref()?;
        let member = task
            .members
            .iter()
            .find(|m| m.session_id == card.draft.session_id)?;
        Some((
            member.name.clone(),
            member.folder.clone().unwrap_or_else(|| task.folder.clone()),
        ))
    });
    let context = lead
        .as_ref()
        .map(|(name, f)| format!("{name} · {}", checkout(room.room, f)));
    let disabled =
        move || room.busy.get() || room.room.task.with(|t| t.as_ref().is_none_or(|t| t.done));
    view! {
    <dialog class="dialog board-modal" node_ref=dialog on:close=move |_|room.detail.set(None) aria-label="Card details">
    <section class="board-detail"><button class="button board-close" on:click=move |_|room.detail.set(None)>"Close"</button><h3>{card.draft.title}</h3><p class="board-state">{state_name(card.state)}{format!(" · {}",crate::format::plural(card.attempts.into(),"attempt"))}</p><p>{context}</p><pre>{card.draft.details}</pre>
    {(!card.result.is_empty()).then(||view!{<section><h4>"Outcome"</h4><pre>{card.result}</pre></section>})}
    {(!card.check_result.is_empty()).then(||view!{<section><h4>"Checks"</h4><pre>{card.check_result}</pre></section>})}
    {(card.state==CardState::Review && card.commit.is_none()).then(||view!{<p class="board-note">"Commit any changes in Source control before accepting this card."</p>})}
    {card.commit.as_ref().map(|commit|view!{<p>"Commit "<code>{commit.clone()}</code>" · Dependent branches must contain this commit."</p>})}
    {(!card.error.is_empty()).then(||view!{<section class="board-error"><h4>"Error"</h4><pre>{card.error}</pre></section>})}
    <footer class="board-actions">
        {lead.map(|(_,folder)|view!{<button class="button" on:click=move |_|{
            let cockpit=room.room.cockpit;
            cockpit.navigate(folder.clone(),Some(draft.get_value().session_id),false);
            crate::left::show(cockpit,crate::left::Page::Git);
        }>"Source control"</button>})}
        {(card.state==CardState::Review).then(||view!{<button class="button is-primary" disabled=disabled on:click=move |_|{
            room.detail.set(None);room.act(BoardAction::Accept{card:id.get_value()});
        }>"Accept"</button>})}
        {matches!(card.state,CardState::Review|CardState::Failed).then(||view!{<button class="button" disabled=disabled on:click=move |_|edit(true)>"Revise"</button>})}
        {matches!(card.state,CardState::Draft|CardState::Interrupted).then(||view!{<button class="button" disabled=disabled on:click=move |_|edit(false)>"Edit card"</button>})}
        {(card.state==CardState::Failed).then(||view!{<button class="button" disabled=disabled on:click=move |_|{
            room.detail.set(None);room.settings.set(true);room.editing_id.set(None);room.revise.set(false);room.editing.set(Some(CardDraft::default()));
        }>"Project checks"</button>})}
    </footer>
    </section></dialog>}
}

fn modal() -> NodeRef<html::Dialog> {
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        if let Some(el) = dialog.get() {
            let _ = el.show_modal();
        }
    });
    dialog
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn primary_checkout_always_runs_alone() {
        let managed = std::collections::HashSet::from(["worktree"]);
        assert!(checkout_busy(&managed, "main", "main"));
        assert!(checkout_busy(&managed, "main", "worktree"));
        assert!(!checkout_busy(&managed, "main", "second"));
        assert!(checkout_busy(
            &std::collections::HashSet::from(["main"]),
            "main",
            "second"
        ));
    }
    #[test]
    fn filters_partition_the_board_and_surface_decisions() {
        use CardState::*;
        for state in [
            Draft,
            Queued,
            Running,
            Checking,
            Review,
            Failed,
            Interrupted,
            Done,
        ] {
            assert_eq!(
                [
                    "Failed",
                    "Interrupted",
                    "Review",
                    "Working",
                    "Waiting",
                    "Done"
                ]
                .iter()
                .filter(|n| matches_filter(n, state))
                .count(),
                1
            );
        }
        assert!(priority(Failed) < priority(Draft));
        assert!(priority(Review) < priority(Queued));
        assert!(matches_filter("Working", Checking));
    }
}
