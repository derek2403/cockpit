use super::Room;
use crate::{
    agent::AgentMark,
    api,
    format::plural,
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
    /// The id and title of a card that is about to go.
    deleting: RwSignal<Option<(String, String)>>,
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
                        if room.busy.is_disposed() {
                            return;
                        }
                        room.cockpit.brain.plan_changes.set(());
                        room.tab.set(crate::state::Tab::Board);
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
        deleting: RwSignal::default(),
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
    let no_checks = move || {
        br.board
            .with(|b| b.as_ref().is_some_and(|b| b.commands.is_empty()))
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
            "Start cards".to_owned()
        } else {
            format!("Start {}", plural(n as u32, "card"))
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
                    "Choose a cluster for “{}” first.",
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
                        "First set the checks that say if a card is done.".into()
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
            <nav class="board-filters" aria-label="Filter cards" hidden=move ||br.board.with(|b|b.as_ref().is_none_or(|b|b.cards.is_empty()))>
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
                    <button class="button" class:is-primary=no_checks disabled=disabled on:click=settings><Icon glyph=Glyph::Settings/>"Checks"</button>
                    <button class="button" disabled=disabled on:click=new><Icon glyph=Glyph::Plus/>"Add card"</button>
                    <Show when=move || !no_checks()>
                        <button class="button is-primary" disabled=no_plan on:click=review>{review_label}</button>
                    </Show>
                    {move ||preview.get().then(||view!{
                        <dialog class="dialog brain-dialog" aria-label="Start these cards?" node_ref=modal() on:close=move |_|preview.set(false)>
                            <div class="dialog-head"><h2>"Start these cards?"</h2>
                                <button type="button" class="icon-button" aria-label="Close" on:click=move |_|preview.set(false)><Icon glyph=Glyph::Close/></button>
                            </div>
                            <div class="brain-fields">
                                {move || br.board.get().zip(room.task.get()).map(|(board,task)|view!{<Preview board=board task=task room=room/>})}
                                <Show when=changed><p role="alert" class="error-box">"The board changed. Close this and open it again to see the new plan."</p></Show>
                            </div>
                            <div class="brain-buttons">
                                <button type="button" class="button" on:click=move |_|preview.set(false)>"Cancel"</button>
                                <button type="button" class="button is-primary" disabled=move ||no_plan()||changed() on:click=approve>{review_label}</button>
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
                                <Show when=move ||br.board.with(|b|b.as_ref().is_some_and(|b|b.cards.is_empty()))>
                                    <p class="board-note">"No cards yet. Add one, or press Make cards in the planning chat."</p>
                                </Show>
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
            {move || br.deleting.get().map(|(card,title)|view!{<Delete room=br card=card title=title />})}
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
        let mut status = "Has no cluster".to_string();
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
                format!("Starts once accepted and merged: {}", needs.join(", "))
            } else if checkout_busy(&occupied, &task.folder, folder) {
                "Waits for its folder".into()
            } else if slots == 0 {
                "Waits for a free place".into()
            } else {
                slots -= 1;
                occupied.insert(folder);
                ready += 1;
                "Starts now".into()
            };
        }
        rows.push(view!{<div class="preview-row"><b>{card.draft.title.clone()}</b><p>{who}</p><small>{status}</small></div>});
    }
    let n = rows.len();
    view! {
        <p>{format!("{ready} can start now. Up to {} run at once in this project.",board.max_parallel)}</p>
        {rows}
        <div><p class="muted">{if board.unprotected {
            "When a card is finished, cockpit runs these checks, without protection:"
        } else {
            "When a card is finished, cockpit runs these checks, protected from the rest of this Mac:"
        }}</p><pre class="board-checks">{board.commands.join("\n")}</pre></div>
        <p class="muted">{format!("One prompt per card, and one more if a check fails: up to {}. Limits and budgets still count. Nothing is merged or pushed without you.",2*n)}</p>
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
        CardState::Queued => "Waiting to start",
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
    let title = card.draft.title.clone();
    let state = card.state;
    let assigned = lead.is_some();
    // Those that are done hold nothing up any more.
    let needs = room.board.with_untracked(|b| {
        let cards = b.iter().flat_map(|b| &b.cards);
        let open =
            cards.filter(|c| card.draft.depends_on.contains(&c.id) && c.state != CardState::Done);
        open.map(|c| c.draft.title.clone())
            .collect::<Vec<_>>()
            .join(", ")
    });
    let is_lane = matches!(
        state,
        CardState::Running | CardState::Review | CardState::Done
    );
    let error = card.error.clone();
    let id = StoredValue::new(card.id.clone());
    view! {
        <article class="board-card" class:needs-you=priority(state)==0 style:order=priority(state).to_string()>
            <button class="board-card-title" on:click=move |_| room.detail.set(Some(id.get_value()))>
                <b>{title}</b><span class:is-lane=is_lane>{state_name(state)}</span>
            </button>
            {lead.map(|member| {
                let name = member.name.clone(); let agent = member.agent; let session_id = member.session_id.clone();
                let folder = member.folder.clone().unwrap_or_else(|| room.room.task.with(|task|task.as_ref().map(|task|task.folder.clone()).unwrap_or_default()));
                view! { <button class="board-lead" title="Open this chat" on:click=move |_| room.room.cockpit.navigate(folder.clone(), Some(session_id.clone()), false)><AgentMark agent=agent/>{name}</button> }
            })}
            {(!assigned).then(||view!{<small class="board-blocker">"Has no cluster"</small>})}
            {(!needs.is_empty() && state!=CardState::Done).then(||view!{<small>{format!("After {needs}")}</small>})}
            {(!error.is_empty()).then(||view!{<small class="board-blocker">{error}</small>})}
            <Actions room=room card=card />
        </article>
    }
}

/// What can be done with a card, on the board and in its details.
#[component]
fn Actions(room: BoardRoom, card: BoardCard) -> impl IntoView {
    let state = card.state;
    let is_stuck = state == CardState::Queued && !card.error.is_empty();
    let id = StoredValue::new(card.id);
    let draft = StoredValue::new(card.draft);
    let edit = move |revise: bool| {
        room.error.set(None);
        room.settings.set(false);
        room.editing_id.set(Some(id.get_value()));
        room.revise.set(revise);
        room.editing.set(Some(draft.get_value()));
        room.detail.set(None);
    };
    let act = move |action: fn(String) -> BoardAction| {
        room.act(action(id.get_value()));
        room.detail.set(None);
    };
    let delete = move |_| {
        let title = draft.with_value(|d| d.title.clone());
        room.deleting.set(Some((id.get_value(), title)));
        room.detail.set(None);
    };
    let disabled =
        move || room.busy.get() || room.room.task.with(|t| t.as_ref().is_none_or(|t| t.done));
    (state != CardState::Done).then(|| view! {
        <div class="board-card-actions">
            {matches!(state,CardState::Running|CardState::Checking|CardState::Queued).then(||view!{
                <button class="button" disabled=disabled on:click=move |_|act(|card|BoardAction::Stop{card})>{if state==CardState::Queued {"Do not start"} else {"Stop"}}</button>
            })}
            {(state==CardState::Review).then(||view!{
                <button class="button is-primary" disabled=disabled on:click=move |_|act(|card|BoardAction::Accept{card})>"Accept"</button>
            })}
            {matches!(state,CardState::Review|CardState::Failed).then(||view!{
                <button class="button" class:is-primary=state==CardState::Failed disabled=disabled on:click=move |_|edit(true)>"Ask for changes"</button>
            })}
            {matches!(state, CardState::Draft | CardState::Failed | CardState::Interrupted).then(||view!{
                <button class="button" disabled=disabled on:click=move |_|edit(false)>"Edit"</button>
                <button class="icon-button" disabled=disabled aria-label="Delete card" title="Delete card" on:click=delete><Icon glyph=Glyph::Trash/></button>
            })}
            {is_stuck.then(||view!{
                <button class="button" disabled=disabled on:click=move |_|{room.act(BoardAction::Refresh);room.detail.set(None)}>"Check merges"</button>
            })}
        </div>
    })
}

#[component]
fn Delete(room: BoardRoom, card: String, title: String) -> impl IntoView {
    let dialog = modal();
    let close = move || room.deleting.set(None);
    let card = StoredValue::new(card);
    view! {
        <dialog class="dialog brain-dialog" node_ref=dialog aria-label="Delete this card?" on:close=move |_|close()>
            <div class="dialog-head"><h2>"Delete this card?"</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_|close()><Icon glyph=Glyph::Close/></button>
            </div>
            <div class="brain-fields"><p>{title}</p></div>
            <div class="brain-buttons">
                <button type="button" class="button" on:click=move |_|close()>"Cancel"</button>
                <button type="button" class="button is-delete" disabled=room.busy
                    on:click=move |_|{room.act(BoardAction::Delete{card:card.get_value()});close()}>"Delete"</button>
            </div>
        </dialog>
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
    let unprotected = RwSignal::new(
        room.board
            .with_untracked(|b| b.as_ref().is_some_and(|b| b.unprotected)),
    );
    let id = room.editing_id.get_untracked();
    let id_exists = id.is_some();
    let excluded_id = StoredValue::new(id.clone());
    let id_shown = id.clone();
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
                unprotected: unprotected.get_untracked(),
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
    let close = move || {
        room.editing.set(None);
        room.error.set(None);
    };
    let has_others = room.board.with_untracked(|b| {
        b.iter()
            .flat_map(|b| &b.cards)
            .any(|c| Some(&c.id) != id_shown.as_ref())
    });
    let (heading, confirm) = match (settings, revising, id_exists) {
        (true, ..) => ("Checks", "Save"),
        (_, true, _) => ("Ask for changes", "Save"),
        (.., true) => ("Edit card", "Save"),
        _ => ("New card", "Add card"),
    };
    view! {
    <dialog class="dialog brain-dialog" node_ref=dialog aria-labelledby="board-editor-title" on:close=move |_|close()>
    <div class="dialog-head"><h2 id="board-editor-title">{heading}</h2>
        <button type="button" class="icon-button" aria-label="Close" on:click=move |_|close()><Icon glyph=Glyph::Close/></button>
    </div>
    <form on:submit=move |e|{e.prevent_default();save(())}>
    <div class="brain-fields">
    <Show when=move ||revising><label>"What should change?"<textarea required rows="4" prop:value=move||feedback.get() on:input=move|e|feedback.set(event_target_value(&e)) /></label>
           <p class="muted">"The card goes back to the backlog with this. Start it again from there."</p></Show>
    <Show when=move ||settings>
        <p class="muted">"Commands that must pass before a card goes to Review, for every task of this project. A cluster gets one try to repair a failed check."</p>
        <label>"Commands, one per line"
            <textarea class="board-commands" rows="4" spellcheck="false" autocapitalize="off" placeholder="cargo test" prop:value=move||commands.get()
                on:input=move|e|commands.set(event_target_value(&e)) />
        </label>
        <label>"Cards at the same time, up to 8"
            <input type="number" min="1" max="8" prop:value=move||parallel.get().to_string()
                on:input=move|e|parallel.set(event_target_value(&e).parse().unwrap_or(2)) />
        </label>
        <label class="brain-role-edit">
            <input type="checkbox" prop:checked=move||unprotected.get()
                on:change=move|e|unprotected.set(event_target_checked(&e)) />
            "Run checks without protection"
        </label>
        <p class="muted">"Checks run code that no one has reviewed yet. Protected, they can change only the folder of the cluster and cannot reach the network, or the sign-ins, hidden files and app data in your home folder. Turn this on only for projects that need more, such as Docker."</p>
    </Show>
    <Show when=move ||!settings && !revising>
        <label>"Title"
            <input required maxlength="120" prop:value=move||title.get() on:input=move|e|title.set(event_target_value(&e)) />
        </label>
        <label>"What to do"
            <textarea rows="4" maxlength="8000" prop:value=move||details.get() on:input=move|e|details.set(event_target_value(&e)) />
        </label>
        <label>"Cluster"
            <select required prop:value=move||session.get() on:change=move|e|session.set(event_target_value(&e))>
                <option value="">"Choose a cluster"</option>
                {leads.clone().into_iter().map(|m|{
                    let label=if m.helper.is_some(){"helper"}else if m.options.plan{"only plans"}
                        else if m.folder.is_some(){"own copy"}else{"shared folder"};
                    let selected = m.session_id == session.get_untracked();
                    view!{<option value=m.session_id selected=selected>{format!("{} · {label}",m.name)}</option>}
                }).collect_view()}
            </select>
        </label>
        <p class="muted">"Only clusters with their own copy can run cards at the same time."</p>
        <Show when=move ||has_others>
        <fieldset class="board-deps">
            <legend>"Start after"</legend>
            {move||room.board.with(|b|b.as_ref().map(|b|b.cards.iter()
                .filter(|c|Some(c.id.as_str())!=excluded_id.get_value().as_deref())
                .map(|c|{
                    let cid=StoredValue::new(c.id.clone());
                    let label=c.draft.title.clone();
                    view!{<label class="brain-role-edit">
                        <input type="checkbox" prop:checked=move||deps.with(|ds|ds.contains(&cid.get_value()))
                            on:change=move |_|deps.update(|ds|{
                                let key=cid.get_value();
                                if ds.contains(&key) {ds.retain(|d|*d!=key)} else {ds.push(key)}
                            })/>
                        {label}
                    </label>}
                }).collect_view()).unwrap_or_default())}
        </fieldset>
        </Show>
    </Show>
    </div>
    {move ||room.error.get().map(|e|view!{<div class="error-box" role="alert">{e}</div>})}
    <div class="brain-buttons">
        <button type="button" class="button" on:click=move |_|close()>"Cancel"</button>
        <button type="submit" class="button is-primary" disabled=room.busy>{confirm}</button>
    </div>
    </form></dialog>}
}

#[component]
fn Detail(room: BoardRoom, card: BoardCard) -> impl IntoView {
    let dialog = modal();
    let close = move || room.detail.set(None);
    let tries = match card.attempts {
        0 | 1 => String::new(),
        n => format!(" · {n} attempts"),
    };
    let shown = card.clone();
    let session = StoredValue::new(card.draft.session_id.clone());
    let lead = room.room.task.with_untracked(|t| {
        let task = t.as_ref()?;
        let member = task
            .members
            .iter()
            .find(|m| m.session_id == card.draft.session_id)?;
        let folder = member.folder.clone().unwrap_or_else(|| task.folder.clone());
        Some((member.name.clone(), folder))
    });
    let place = lead
        .as_ref()
        .map(|(name, folder)| format!(" · {name} · {}", checkout(room.room, folder)));
    let changes = move |folder: String| {
        let cockpit = room.room.cockpit;
        cockpit.navigate(folder, Some(session.get_value()), false);
        crate::left::show(cockpit, crate::left::Page::Git);
    };
    let checks = move |_| {
        room.error.set(None);
        room.editing_id.set(None);
        room.revise.set(false);
        room.settings.set(true);
        room.editing.set(Some(CardDraft::default()));
        room.detail.set(None);
    };
    view! {
    <dialog class="dialog brain-dialog" node_ref=dialog on:close=move |_|close() aria-label="Card details">
        <div class="dialog-head"><h2>{card.draft.title}</h2>
            <button type="button" class="icon-button" aria-label="Close" on:click=move |_|close()><Icon glyph=Glyph::Close/></button>
        </div>
        <div class="brain-fields board-detail">
            <p class="muted">{state_name(card.state)}{tries}{place}</p>
            {(!card.error.is_empty()).then(||view!{<p class="error-box">{card.error}</p>})}
            {(!card.draft.details.trim().is_empty()).then(||view!{<p>{card.draft.details}</p>})}
            {(!card.result.is_empty()).then(||view!{<section><h4>"Result"</h4><p>{card.result}</p></section>})}
            {(!card.check_result.is_empty()).then(||view!{<section><h4>"Checks"</h4><pre>{card.check_result}</pre></section>})}
            {(card.state==CardState::Review && card.commit.is_none()).then(||view!{<p class="muted">"Commit its changes under Source control before you accept it."</p>})}
            {card.commit.as_ref().map(|commit|view!{<p class="muted">"Accepted at commit "<code>{commit.chars().take(7).collect::<String>()}</code></p>})}
            <div class="board-links">
                {lead.filter(|_|!matches!(card.state,CardState::Draft|CardState::Queued)).map(|(_,folder)|view!{<button type="button" class="button" on:click=move |_|changes(folder.clone())>"See its changes"</button>})}
                {(card.state==CardState::Failed).then(||view!{<button type="button" class="button" on:click=checks>"Change the checks"</button>})}
            </div>
            <Actions room=room card=shown />
        </div>
    </dialog>}
}

fn modal() -> NodeRef<html::Dialog> {
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        if let Some(el) = dialog.get() {
            crate::dom::show_modal(&el);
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
