//! The second half of a task: its steps as a flow that runs. Positions follow from what
//! waits for what, so there is nothing to arrange.
mod branches;
mod parallel;
mod review;
mod zoom;
use super::{Room, lay_out};
use crate::{
    agent::AgentMark,
    api, dom,
    format::elapsed,
    icons::{Glyph, Icon},
    route::encode,
};
use leptos::{html, prelude::*};
use protocol::{
    AgentSnapshot, Board, BoardAction, BoardCard, BoardRequest, BrainMember, CardDraft, CardState,
};
use std::collections::HashMap;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

/// After this long without anything new an agent may hang.
const QUIET_MS: u64 = 3 * 60_000;
const KEPT: usize = 6;

/// What each agent was seen doing on this page, and when the last of it began.
type Seen = HashMap<String, (Vec<String>, u64)>;

/// A line pulled from one step, in the coordinates of the canvas.
#[derive(Clone, PartialEq)]
struct Drag {
    from: String,
    start: (f64, f64),
    end: (f64, f64),
}

#[derive(Clone, Copy)]
pub(super) struct BoardRoom {
    room: Room,
    board: RwSignal<Option<Board>>,
    busy: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    /// The step beside the canvas.
    chosen: RwSignal<Option<String>>,
    seen: RwSignal<Seen>,
    drag: RwSignal<Option<Drag>>,
    zoom: RwSignal<f64>,
    revision: StoredValue<u64>,
    settings: RwSignal<bool>,
    /// Whether to ask how clusters that share a folder should run.
    asking: RwSignal<bool>,
    /// What the last merge came to.
    merged: RwSignal<Option<String>>,
    /// Whether to show what a merge would do.
    reviewing: RwSignal<bool>,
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
        if let BoardAction::Start { cards } = &action {
            let checkout =
                |c: &BoardCard| untrack(|| self.member(&c.draft.session_id)).and_then(|m| m.folder);
            let crosses = board
                .cards
                .iter()
                .filter(|c| cards.contains(&c.id))
                .any(|c| {
                    board.cards.iter().any(|dep| {
                        c.draft.depends_on.contains(&dep.id) && checkout(c) != checkout(dep)
                    })
                });
            // Those who chose branches of their own have been told.
            let was_asked = self.asking.get_untracked();
            self.asking.set(false);
            if crosses && !was_asked && !window().confirm_with_message(
                "Run these steps and allow Cockpit to merge completed dependencies into the checkouts that need them? Nothing is pushed."
            ).unwrap_or(false) {
                return;
            }
        }
        self.busy.set(true);
        self.error.set(None);
        self.merged.set(None);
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

fn is_active(state: CardState) -> bool {
    matches!(
        state,
        CardState::Queued | CardState::Running | CardState::Checking
    )
}

fn can_change(state: CardState) -> bool {
    matches!(
        state,
        CardState::Draft | CardState::Failed | CardState::Interrupted
    )
}

fn state_name(state: CardState) -> &'static str {
    match state {
        CardState::Draft => "Ready",
        CardState::Queued => "Waiting",
        CardState::Running => "Working",
        CardState::Checking => "Running the checks",
        CardState::Review => "Waits for you",
        CardState::Failed => "Failed",
        CardState::Interrupted => "Stopped",
        CardState::Done => "Done",
    }
}

fn state_class(state: CardState) -> &'static str {
    match state {
        CardState::Draft | CardState::Queued => "",
        CardState::Running | CardState::Checking => "is-working",
        CardState::Review | CardState::Interrupted => "needs-you",
        CardState::Failed => "has-failed",
        CardState::Done => "is-done",
    }
}

/// How far along each step is and its place among those beside it, which are centred.
fn places(cards: &[BoardCard]) -> Vec<(f64, f64)> {
    let mut levels = vec![0usize; cards.len()];
    // The daemon refuses circles. Without that this would still end.
    for _ in 0..cards.len() {
        for i in 0..cards.len() {
            let after = &cards[i].draft.depends_on;
            let before = cards.iter().zip(&levels);
            levels[i] = before
                .filter(|(c, _)| after.contains(&c.id))
                .map(|(_, level)| (level + 1).min(cards.len()))
                .max()
                .unwrap_or_default();
        }
    }
    let count = |level| levels.iter().filter(|&&l| l == level).count();
    let most = levels.iter().map(|&l| count(l)).max().unwrap_or_default();
    levels
        .iter()
        .enumerate()
        .map(|(i, &level)| {
            let above = levels[..i].iter().filter(|&&l| l == level).count();
            let row = above as f64 + (most - count(level)) as f64 / 2.;
            (level as f64, row)
        })
        .collect()
}

/// From the right of one step to the left of the next.
fn across((c1, r1): (f64, f64), (c2, r2): (f64, f64)) -> String {
    let (x1, y1) = (40. + c1 * 280. + 216., 28. + r1 * 146. + 58.);
    let (x2, y2) = (40. + c2 * 280., 28. + r2 * 146. + 58.);
    let bend = ((x2 - x1) / 2.).min(90.);
    format!("M{x1} {y1}C{} {y1} {} {y2} {x2} {y2}", x1 + bend, x2 - bend)
}

/// The same from top to bottom, for a narrow window.
fn down((c1, r1): (f64, f64), (c2, r2): (f64, f64)) -> String {
    let (x1, y1) = (14. + r1 * 208. + 99., 20. + c1 * 156. + 116.);
    let (x2, y2) = (14. + r2 * 208. + 99., 20. + c2 * 156.);
    format!("M{x1} {y1}C{x1} {} {x2} {} {x2} {y2}", y1 + 22., y2 - 22.)
}

fn progress(cards: &[BoardCard]) -> String {
    if cards.is_empty() {
        return String::new();
    }
    let count = |states: &[CardState]| cards.iter().filter(|c| states.contains(&c.state)).count();
    let mut words = vec![format!(
        "{} of {} done",
        count(&[CardState::Done]),
        cards.len()
    )];
    for (n, what) in [
        (count(&[CardState::Running, CardState::Checking]), "working"),
        (count(&[CardState::Queued]), "waiting"),
        (
            count(&[CardState::Review, CardState::Interrupted, CardState::Failed]),
            "for you",
        ),
    ] {
        if n > 0 {
            words.push(format!("{n} {what}"));
        }
    }
    words.join(" \u{b7} ")
}

impl BoardRoom {
    fn cards(self) -> Vec<BoardCard> {
        self.board
            .with(|b| b.as_ref().map(|b| b.cards.clone()).unwrap_or_default())
    }

    fn member(self, session: &str) -> Option<BrainMember> {
        self.room.task.with(|t| {
            let mut members = t.as_ref()?.members.iter();
            members.find(|m| m.session_id == session).cloned()
        })
    }

    fn folder(self, member: &BrainMember) -> String {
        let own = member.folder.clone();
        own.unwrap_or_else(|| {
            let task = self.room.task;
            task.with(|t| t.as_ref().map(|t| t.folder.clone()).unwrap_or_default())
        })
    }

    fn agent(self, session: &str) -> Option<AgentSnapshot> {
        self.room.cockpit.brain.agents.with(|r| {
            let mut all = r.value.iter().flatten();
            all.find(|a| a.session_id == session).cloned()
        })
    }

    fn is_locked(self) -> bool {
        self.busy.get() || self.room.task.with(|t| t.as_ref().is_none_or(|t| t.done))
    }

    fn change(self, card: &BoardCard, with: impl FnOnce(&mut CardDraft)) {
        let mut draft = card.draft.clone();
        with(&mut draft);
        if draft != card.draft {
            self.act(BoardAction::Save {
                card: Some(card.id.clone()),
                draft,
            });
        }
    }

    /// Lets `to` wait for `from`, or no longer.
    fn connect(self, from: &str, to: &str) {
        let cards = untrack(|| self.cards());
        let Some(card) = cards.iter().find(|c| c.id == to && from != to) else {
            return;
        };
        if !can_change(card.state) {
            self.error
                .set(Some("Stop this step before changing it.".into()));
            return;
        }
        self.change(card, |draft| {
            if draft.depends_on.iter().any(|d| d == from) {
                draft.depends_on.retain(|d| d != from);
            } else {
                draft.depends_on.push(from.to_owned());
            }
        });
    }

    fn run(self) {
        let cards = untrack(|| self.cards());
        let ready: Vec<_> = cards.iter().filter(|c| can_change(c.state)).collect();
        if let Some(card) = ready
            .iter()
            .find(|c| untrack(|| self.member(&c.draft.session_id)).is_none())
        {
            self.chosen.set(Some(card.id.clone()));
            self.error.set(Some(format!(
                "Choose a cluster for \u{201c}{}\u{201d} first.",
                card.draft.title
            )));
            return;
        }
        if !self.asking.get_untracked() && untrack(|| self.sharing()).len() > 1 {
            self.asking.set(true);
            return;
        }
        let cards = ready.into_iter().map(|c| c.id.clone()).collect();
        self.act(BoardAction::Start { cards });
    }

    /// The one line on a step: what happens in it right now, or what holds it up.
    fn says(self, card: &BoardCard) -> (String, bool) {
        let session = &card.draft.session_id;
        match card.state {
            CardState::Running => {
                let agent = self.agent(session);
                if agent.as_ref().is_some_and(|a| a.waiting) {
                    return ("Needs your answer".into(), true);
                }
                let now = self.room.cockpit.now.get();
                let since = self.seen.with(|s| s.get(session).map(|(_, at)| *at));
                let quiet = now.saturating_sub(since.unwrap_or(now));
                if quiet > QUIET_MS {
                    return (format!("Nothing new for {}", elapsed(quiet)), true);
                }
                let doing = agent.and_then(|a| a.activity).filter(|a| !a.is_empty());
                // Only the prompt so far.
                let doing = doing.filter(|a| !a.starts_with("Step: "));
                (doing.unwrap_or_else(|| "Working".into()), false)
            }
            CardState::Draft if self.member(session).is_none() => ("Choose a cluster".into(), true),
            CardState::Queued if card.error.is_empty() => {
                let cards = self.cards();
                let before = cards
                    .iter()
                    .find(|c| card.draft.depends_on.contains(&c.id) && c.state != CardState::Done);
                let next = if self.member(session).is_some_and(|m| m.folder.is_none()) {
                    "Waiting for the shared checkout"
                } else {
                    "Waiting for a free slot or checkout"
                }
                .to_owned();
                (
                    before.map_or(next, |c| format!("After {}", c.draft.title)),
                    false,
                )
            }
            CardState::Done => {
                let took = card.ended_ms.zip(card.started_ms);
                let took = took.map(|(end, start)| elapsed(end.saturating_sub(start)));
                (
                    took.map_or("Done".into(), |t| format!("Done in {t}")),
                    false,
                )
            }
            state if card.error.is_empty() => (state_name(state).into(), false),
            _ => (card.error.clone(), false),
        }
    }
}

/// `scroll_into_view` can move the whole page as well.
fn show_step(canvas: &web_sys::HtmlElement, step: &web_sys::Element) {
    const ROOM: f64 = 20.;
    let (step, around) = (
        step.get_bounding_client_rect(),
        canvas.get_bounding_client_rect(),
    );
    let right = (step.right() + ROOM - around.right()).max(0.);
    let left = (step.left() - right - ROOM - around.left()).min(0.);
    canvas.set_scroll_left(canvas.scroll_left() + (right + left) as i32);
    // In a narrow window the panel lies over the lower part.
    let above = step.top() - ROOM - around.top();
    if around.width() < 700. || above < 0. || step.bottom() > around.bottom() {
        canvas.set_scroll_top(canvas.scroll_top() + above as i32);
    }
}

#[component]
pub(super) fn BoardView(room: Room) -> impl IntoView {
    let canvas = NodeRef::<html::Div>::new();
    let parallel_open = RwSignal::new(false);
    let br = BoardRoom {
        zoom: zoom::setup(canvas),
        room,
        board: RwSignal::default(),
        busy: RwSignal::default(),
        error: RwSignal::default(),
        chosen: RwSignal::default(),
        seen: RwSignal::default(),
        drag: RwSignal::default(),
        revision: StoredValue::default(),
        settings: RwSignal::default(),
        asking: RwSignal::new(false),
        merged: RwSignal::new(None),
        reviewing: RwSignal::new(false),
    };
    let brain = room.cockpit.brain;
    Effect::new(move || {
        brain.plan_changes.track();
        br.load();
    });
    // They came only with the Brain panel, which may be closed.
    Effect::new(move || room.cockpit.refresh_brain_agents());
    let cards = Memo::new(move |_| br.cards());
    Effect::new(move || {
        let rows = cards.with(|cards| {
            let mut rows = Vec::new();
            for c in cards {
                if matches!(c.state, CardState::Running | CardState::Checking) {
                    let words = format!("{} \u{b7} {}", state_name(c.state), c.draft.title);
                    rows.push((c.draft.session_id.clone(), words));
                }
            }
            rows
        });
        brain.active_cards.set(rows);
    });
    on_cleanup(move || {
        brain.active_cards.try_set(Vec::new());
    });
    Effect::new(move || {
        let running: Vec<_> = cards.with(|cards| {
            let running = cards.iter().filter(|c| c.state == CardState::Running);
            running.map(|c| c.draft.session_id.clone()).collect()
        });
        let now = dom::now_ms();
        let doing: Vec<_> = running
            .into_iter()
            .map(|id| {
                let doing = br.agent(&id).and_then(|a| a.activity).unwrap_or_default();
                (id, doing)
            })
            .collect();
        br.seen.update(|seen| {
            seen.retain(|id, _| doing.iter().any(|(running, _)| running == id));
            for (id, doing) in doing {
                let (log, at) = seen.entry(id).or_insert_with(|| (Vec::new(), now));
                if !doing.is_empty() && log.last() != Some(&doing) {
                    log.push(doing);
                    let over = log.len().saturating_sub(KEPT);
                    log.drain(..over);
                    *at = now;
                }
            }
        });
    });
    let rows = move || {
        cards.with(|cards| {
            let at = places(cards);
            cards.iter().cloned().zip(at).collect::<Vec<_>>()
        })
    };
    let size = move || {
        let at = cards.with(|c| places(c));
        let most = |of: fn(&(f64, f64)) -> f64| at.iter().map(of).fold(0., f64::max) + 1.;
        (most(|p| p.0), most(|p| p.1))
    };
    let lines = move |path: fn((f64, f64), (f64, f64)) -> String| {
        cards.with(|cards| {
            let at = places(cards);
            let mut lines = Vec::new();
            for (card, &to) in cards.iter().zip(&at) {
                for (before, &from) in cards.iter().zip(&at) {
                    if card.draft.depends_on.contains(&before.id) {
                        let class = match (before.state, card.state) {
                            (_, CardState::Running | CardState::Checking) => "is-working",
                            (CardState::Done, _) => "is-done",
                            _ => "",
                        };
                        lines.push(view! { <path class=class d=path(from, to) /> });
                    }
                }
            }
            lines
        })
    };
    let has_cards = Memo::new(move |_| cards.with(|c| !c.is_empty()));
    let running = Memo::new(move |_| cards.with(|c| c.iter().any(|c| is_active(c.state))));
    let ready =
        Memo::new(move |_| cards.with(|c| c.iter().filter(|c| can_change(c.state)).count()));
    let add = move |_| {
        // After the last one, by the same cluster: mostly right, and quick to change.
        let last = cards.with_untracked(|c| c.last().map(|c| (c.id.clone(), c.draft.clone())));
        let (id, draft) = last.unwrap_or_default();
        br.act(BoardAction::Save {
            card: None,
            draft: CardDraft {
                title: "New step".into(),
                session_id: draft.session_id,
                depends_on: (!id.is_empty()).then_some(id).into_iter().collect(),
                ..Default::default()
            },
        });
    };
    // A step that was just added is there to be written.
    Effect::new(move |before: Option<usize>| {
        let count = cards.with(Vec::len);
        if before.is_some_and(|before| before > 0 && count == before + 1) {
            let new = cards.with(|c| c.last().map(|c| c.id.clone()));
            br.chosen.set(new);
        }
        count
    });
    // The panel takes some of the room, so the step may be behind it now.
    Effect::new(move || {
        let Some(id) = br.chosen.get() else { return };
        request_animation_frame(move || {
            let step = document().query_selector(&format!("[data-step=\"{id}\"]"));
            if let (Ok(Some(step)), Some(canvas)) = (step, canvas.try_get_untracked().flatten()) {
                show_step(&canvas, &step);
            }
        });
    });
    let chosen = Memo::new(move |_| {
        let id = br.chosen.get()?;
        cards.with(|c| c.iter().find(|c| c.id == id).cloned())
    });
    view! {
        <section class="flow" aria-label="Steps">
            <header class="flow-head">
                <p>{move || cards.with(|c| progress(c))}</p>
                <button type="button" class="button" on:click=move |_| {br.error.set(None); br.settings.set(true);}>
                    <Icon glyph=Glyph::Settings/>"Checks"
                </button>
                <Show when=move || has_cards.get() && !running.get()>
                    <button type="button" class="button" disabled=move || br.is_locked() on:click=move |_| parallel_open.set(true)>"Parallel"</button>
                    <button type="button" class="button" disabled=move || br.is_locked() on:click=add><Icon glyph=Glyph::Plus/>"Add step"</button>
                    <button type="button" class="button" disabled=move || br.is_locked() on:click=move |_| {
                        if window().confirm_with_message("Take all steps off? What they changed in the project stays.").unwrap_or(false) {
                            br.chosen.set(None);
                            br.act(BoardAction::Clear);
                        }
                    }><Icon glyph=Glyph::Trash/>"Clear"</button>
                </Show>
            </header>
            {move || br.error.get().map(|e| view! {
                <p class="flow-error" role="alert"><span>{e}</span>
                    <button type="button" class="button is-small" on:click=move |_| {br.error.set(None); br.load();}>"OK"</button>
                </p>
            })}
            <div class="flow-body">
                <div class="flow-canvas" node_ref=canvas>
                    <Show when=move || has_cards.get() fallback=move || view! { <Empty br=br /> }>
                        <div class="flow-stage" style:--cols=move || size().0.to_string() style:--rows=move || size().1.to_string()>
                            <svg class="flow-lines is-wide" aria-hidden="true">{move || lines(across)}</svg>
                            <svg class="flow-lines is-tall" aria-hidden="true">{move || lines(down)}</svg>
                            <For each=rows key=|(card, at)| format!("{card:?}{at:?}") let((card, at))>
                                <Step br=br card=card at=at />
                            </For>
                            <svg class="flow-lines" aria-hidden="true">
                                {move || br.drag.get().map(|d| view! {
                                    <path class="is-working" d=format!("M{} {}L{} {}", d.start.0, d.start.1, d.end.0, d.end.1) />
                                })}
                            </svg>
                        </div>
                    </Show>
                </div>
                <Show when=move || has_cards.get()>
                    <zoom::Controls canvas=canvas zoom=br.zoom />
                </Show>
                {move || chosen.get().map(|card| view! { <Side br=br card=card /> })}
            </div>
            <Show when=move || has_cards.get()>
                <footer class="flow-run">
                    <p>{move || if let Some(merged) = br.merged.get() {
                        merged
                    } else if running.get() {
                        "The agents can change files. Nothing is pushed.".to_owned()
                    } else if ready.get() > 0 {
                        format!("Independent steps can run together in separate copies. Agents can edit and commit on {}.", crate::host::current().this)
                    } else {
                        "Look at the result under Source control. Nothing is pushed.".to_owned()
                    }}</p>
                    <Show when=move || running.get()>
                        <button type="button" class="button" disabled=move || br.is_locked() on:click=move |_| br.act(BoardAction::StopAll)>
                            <Icon glyph=Glyph::Stop/>"Stop"
                        </button>
                    </Show>
                    <Show when=move || !running.get() && br.has_own_branches()>
                        <branches::Merge br=br />
                    </Show>
                    <Show when=move || ready.get() != 0>
                        <button type="button" class="button is-primary" disabled=move || br.is_locked() || room.pending() on:click=move |_| br.run()>
                            <Icon glyph=Glyph::Play/>{move || match ready.get() {
                                n if n == br.cards().len() => "Run all".to_owned(),
                                1 => "Run 1 step".to_owned(),
                                n => format!("Run {n} steps"),
                            }}
                        </button>
                    </Show>
                </footer>
            </Show>
            <Show when=move || parallel_open.get()><parallel::Parallel br=br open=parallel_open /></Show>
            <Show when=move || br.settings.get()><Checks br=br /></Show>
            <Show when=move || br.asking.get()><branches::Ask br=br /></Show>
            <Show when=move || br.reviewing.get()><review::Review br=br /></Show>
        </section>
    }
}

#[component]
fn Empty(br: BoardRoom) -> impl IntoView {
    let room = br.room;
    let lead = move || {
        room.task.with(|t| {
            let mut members = t.as_ref()?.members.iter();
            members.find(|m| m.helper.is_none()).cloned()
        })
    };
    view! {
        <div class="flow-empty">
            {move || if br.board.with(Option::is_none) {
                view! { <p>"Loading the steps…"</p> }.into_any()
            } else if room.pending() {
                view! { <h3>"Laying out the steps…"</h3><p>"They appear here as soon as the plan is split up."</p> }.into_any()
            } else if room.has_messages() {
                view! {
                    <h3>"Turn the plan into steps"</h3>
                    <p>"One cluster merges the plan and gives every step to a cluster. You can change them before you press Run."</p>
                    {lead().map(|lead| view! {
                        <button type="button" class="button is-primary" disabled=room.busy on:click=move |_| lay_out(room, lead.session_id.clone())>
                            <Icon glyph=Glyph::Columns/>"Lay out the steps"
                        </button>
                    })}
                }.into_any()
            } else {
                view! {
                    <h3>"Plan it first"</h3>
                    <p>"Tell your clusters what you want. The steps come from that plan."</p>
                    <button type="button" class="button is-primary" on:click=move |_| room.tab.set(crate::state::Tab::Chat)>"Go to the plan"</button>
                }.into_any()
            }}
        </div>
    }
}

/// Who may do a step.
fn choices(br: BoardRoom, session: &str) -> impl IntoView + use<> {
    let members = br
        .room
        .task
        .with(|t| t.as_ref().map(|t| t.members.clone()).unwrap_or_default());
    let is_open = !members.iter().any(|m| m.session_id == session);
    let session = session.to_owned();
    view! {
        {is_open.then(|| view! { <option value="" selected=true>"Choose a cluster"</option> })}
        {members.into_iter().map(|m| {
            let only_plans = m.options.plan || m.helper.is_some();
            let name = if only_plans { format!("{} (only plans)", m.name) } else { m.name };
            let selected = m.session_id == session;
            view! { <option value=m.session_id selected=selected>{name}</option> }
        }).collect_view()}
    }
}

#[component]
fn Step(br: BoardRoom, card: BoardCard, at: (f64, f64)) -> impl IntoView {
    let state = card.state;
    let id = StoredValue::new(card.id.clone());
    let card = StoredValue::new(card);
    let session = card.with_value(|c| c.draft.session_id.clone());
    let who = session.clone();
    let member = Memo::new(move |_| br.member(&who));
    let agent = move || member.get().map(|m| view! { <AgentMark agent=m.agent/> });
    let says = Memo::new(move |_| card.with_value(|c| br.says(c)));
    let choose = move || {
        let is_chosen = br
            .chosen
            .with_untracked(|c| c.as_ref() == Some(&id.get_value()));
        br.chosen.set((!is_chosen).then(|| id.get_value()));
    };
    let point = move |e: &web_sys::PointerEvent| {
        let target = e.current_target()?.dyn_into::<web_sys::Element>().ok()?;
        let stage = target
            .closest(".flow-stage")
            .ok()??
            .get_bounding_client_rect();
        Some((
            (f64::from(e.client_x()) - stage.left()) / br.zoom.get_untracked(),
            (f64::from(e.client_y()) - stage.top()) / br.zoom.get_untracked(),
        ))
    };
    let grab = move |e: web_sys::PointerEvent| {
        let Some(at) = point(&e) else { return };
        e.prevent_default();
        if let Some(port) = e
            .current_target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        {
            let _ = port.set_pointer_capture(e.pointer_id());
        }
        br.drag.set(Some(Drag {
            from: id.get_value(),
            start: at,
            end: at,
        }));
    };
    let pull = move |e: web_sys::PointerEvent| {
        if br.drag.with_untracked(Option::is_some)
            && let Some(at) = point(&e)
        {
            br.drag.update(|d| {
                if let Some(d) = d {
                    d.end = at;
                }
            });
        }
    };
    let drop = move |e: web_sys::PointerEvent| {
        let Some(drag) = br.drag.try_update(Option::take).flatten() else {
            return;
        };
        let (x, y) = (e.client_x() as f32, e.client_y() as f32);
        let to = document()
            .element_from_point(x, y)
            .and_then(|el| el.closest("[data-step]").ok().flatten())
            .and_then(|el| el.get_attribute("data-step"));
        if let Some(to) = to {
            br.connect(&drag.from, &to);
        }
    };
    let title = card.with_value(|c| c.draft.title.clone());
    let pauses = card.with_value(|c| c.draft.pause) && state != CardState::Done;
    view! {
        <article class=format!("flow-step {}", state_class(state)) data-step=id.get_value()
            class:is-chosen=move || br.chosen.with(|c| c.as_ref() == Some(&id.get_value()))
            style:--col=at.0.to_string() style:--row=at.1.to_string()>
            <button type="button" class="flow-title" title=title.clone() on:click=move |_| choose()>{title.clone()}</button>
            <div class="flow-who">
                {agent}
                {if can_change(state) {
                    view! {
                        <select aria-label="Cluster for this step" disabled=move || br.is_locked()
                            on:change=move |e| {
                                let session = event_target_value(&e);
                                card.with_value(|c| br.change(c, |d| d.session_id = session));
                            }>{move || choices(br, &session)}</select>
                    }.into_any()
                } else {
                    view! { <span>{move || member.get().map(|m| m.name)}</span> }.into_any()
                }}
            </div>
            <button type="button" class="flow-says" class:needs-you=move || says.get().1 on:click=move |_| choose()>
                <i></i><span>{move || says.get().0}</span>
                {pauses.then(|| view! { <small>"Asks you"</small> })}
            </button>
            <button type="button" class="flow-port" title="Drag to the step that comes next" aria-label="Drag to the step that comes next"
                on:pointerdown=grab on:pointermove=pull on:pointerup=drop
                on:pointercancel=move |_| br.drag.set(None)></button>
        </article>
    }
}

/// Everything about one step, beside the canvas or over its lower half.
#[component]
fn Side(br: BoardRoom, card: BoardCard) -> impl IntoView {
    let state = card.state;
    let can_edit = can_change(state);
    let title = RwSignal::new(card.draft.title.clone());
    let details = RwSignal::new(card.draft.details.clone());
    let after = RwSignal::new(card.draft.depends_on.clone());
    let pause = RwSignal::new(card.draft.pause);
    let session = RwSignal::new(card.draft.session_id.clone());
    let feedback = RwSignal::new(String::new());
    let id = card.id.clone();
    let others: Vec<_> = untrack(|| br.cards())
        .into_iter()
        .filter(|c| c.id != id)
        .map(|c| (c.id, c.draft.title))
        .collect();
    let member = untrack(|| br.member(&card.draft.session_id));
    let place = member.clone().map(|m| untrack(|| br.folder(&m)));
    let cockpit = br.room.cockpit;
    let who = StoredValue::new(card.draft.session_id.clone());
    let show = move |changes: bool| {
        let Some(folder) =
            untrack(|| br.member(&who.get_value())).map(|m| untrack(|| br.folder(&m)))
        else {
            return;
        };
        cockpit.brain.planning.set(false);
        cockpit.navigate(folder, Some(who.get_value()), false);
        if changes {
            crate::left::show(cockpit, crate::left::Page::Git);
        }
    };
    let saved = StoredValue::new(card.clone());
    let edited = move || CardDraft {
        title: title.get().trim().to_owned(),
        details: details.get(),
        session_id: session.get(),
        depends_on: after.get(),
        pause: pause.get(),
    };
    let is_changed = Memo::new(move |_| saved.with_value(|c| c.draft != edited()));
    let act = move |action: fn(String) -> BoardAction| {
        br.act(action(saved.with_value(|c| c.id.clone())));
    };
    let log = move || {
        br.seen
            .with(|s| s.get(&who.get_value()).map(|(log, _)| log.clone()))
            .unwrap_or_default()
    };
    let time = move || {
        let start = saved.with_value(|c| c.started_ms)?;
        let end = saved.with_value(|c| c.ended_ms);
        let end = end.unwrap_or_else(|| cockpit.now.get());
        Some(format!(" \u{b7} {}", elapsed(end.saturating_sub(start))))
    };
    view! {
        <aside class="flow-side" aria-label="Step">
            <header>
                <span class=state_class(state)><i></i>{state_name(state)}{time}</span>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| br.chosen.set(None)><Icon glyph=Glyph::Close/></button>
            </header>
            {(!card.error.is_empty()).then(|| view! { <p class="error-box">{card.error.clone()}</p> })}
            {if can_edit {
                view! {
                    <label>"Step"<input maxlength="120" prop:value=title on:input=move |e| title.set(event_target_value(&e)) /></label>
                    <label>"Cluster"
                        <select on:change=move |e| session.set(event_target_value(&e))>{untrack(|| choices(br, &session.get()))}</select>
                    </label>
                    <label>"What to do"
                        <textarea rows="7" maxlength="8000" prop:value=details on:input=move |e| details.set(event_target_value(&e))></textarea>
                    </label>
                    {(!others.is_empty()).then(|| view! {
                        <fieldset><legend>"Starts after"</legend>
                            {others.into_iter().map(|(id, name)| {
                                let id = StoredValue::new(id);
                                view! {
                                    <label class="flow-check"><input type="checkbox" prop:checked=move || after.with(|a| a.contains(&id.get_value()))
                                        on:change=move |_| after.update(|a| {
                                            let id = id.get_value();
                                            if a.contains(&id) { a.retain(|d| *d != id) } else { a.push(id) }
                                        }) />{name}</label>
                                }
                            }).collect_view()}
                        </fieldset>
                    })}
                    <label class="flow-check"><input type="checkbox" prop:checked=pause on:change=move |e| pause.set(event_target_checked(&e)) />
                        "Ask me before the next step"</label>
                    <div class="flow-buttons">
                        <button type="button" class="button is-primary" disabled=move || br.is_locked() || !is_changed.get() || title.with(|t| t.trim().is_empty())
                            on:click=move |_| saved.with_value(|c| br.change(c, |d| *d = edited()))>"Save"</button>
                        <button type="button" class="button" disabled=move || br.is_locked() || is_changed.get() || session.with(String::is_empty)
                            on:click=move |_| act(|card| BoardAction::Start { cards: vec![card] })><Icon glyph=Glyph::Play/>"Run only this"</button>
                        <button type="button" class="icon-button" aria-label="Delete this step" title="Delete this step" disabled=move || br.is_locked()
                            on:click=move |_| act(|card| BoardAction::Delete { card })><Icon glyph=Glyph::Trash/></button>
                    </div>
                }.into_any()
            } else {
                view! {
                    <h3>{card.draft.title.clone()}</h3>
                    {(!card.draft.details.is_empty()).then(|| view! { <p class="flow-text">{card.draft.details.clone()}</p> })}
                    {move || (state == CardState::Running && !log().is_empty()).then(|| view! {
                        <section><h4>"Doing"</h4><ol class="flow-log">{log().into_iter().rev().map(|line| view! { <li>{line}</li> }).collect_view()}</ol></section>
                    })}
                    {(!card.result.is_empty()).then(|| view! { <section><h4>"Result"</h4><div class="markdown" inner_html=crate::markdown::to_html(&card.result)></div></section> })}
                }.into_any()
            }}
            {(!card.check_result.is_empty()).then(|| view! { <section><h4>"Checks"</h4><pre>{card.check_result.clone()}</pre></section> })}
            {(state == CardState::Review).then(|| view! {
                <div class="flow-buttons">
                    <button type="button" class="button is-primary" disabled=move || br.is_locked() on:click=move |_| act(|card| BoardAction::Accept { card })>"Continue"</button>
                </div>
            })}
            {matches!(state, CardState::Review | CardState::Failed).then(|| view! {
                <label>"What should change?"<textarea rows="3" maxlength="4000" prop:value=feedback on:input=move |e| feedback.set(event_target_value(&e))></textarea></label>
                <div class="flow-buttons">
                    <button type="button" class="button" disabled=move || br.is_locked() || feedback.with(|f| f.trim().is_empty())
                        on:click=move |_| br.act(BoardAction::Revise { card: saved.with_value(|c| c.id.clone()), feedback: feedback.get_untracked() })>"Add this to the step"</button>
                </div>
            })}
            {member.is_some().then(|| view! {
                <div class="flow-buttons flow-links">
                    <button type="button" class="button" on:click=move |_| show(false)>"Open chat"</button>
                    {(!matches!(state, CardState::Draft | CardState::Queued)).then(|| view! {
                        <button type="button" class="button" on:click=move |_| show(true)>"See changes"</button>
                    })}
                    {is_active(state).then(|| view! {
                        <button type="button" class="button" disabled=move || br.is_locked() on:click=move |_| act(|card| BoardAction::Stop { card })>"Stop this step"</button>
                    })}
                </div>
            })}
            {place.map(|folder| view! { <p class="flow-place">"Works in "{folder}". Steps in the same folder run one at a time."</p> })}
        </aside>
    }
}

/// Commands that every step has to pass, for the whole project.
#[component]
fn Checks(br: BoardRoom) -> impl IntoView {
    let board = br.board.get_untracked().unwrap_or_default();
    let commands = RwSignal::new(board.commands.join("\n"));
    let parallel = RwSignal::new(board.max_parallel);
    let unprotected = RwSignal::new(board.unprotected);
    let dialog = modal();
    let close = move || br.settings.set(false);
    let save = move || {
        let commands = commands.get_untracked();
        let lines = commands.lines().map(str::trim).filter(|l| !l.is_empty());
        br.act(BoardAction::Settings {
            commands: lines.map(str::to_owned).collect(),
            unprotected: unprotected.get_untracked(),
            max_parallel: parallel.get_untracked(),
        });
    };
    view! {
        <dialog class="dialog brain-dialog" node_ref=dialog aria-label="Checks" on:close=move |_| close()>
            <div class="dialog-head"><h2>"Checks"</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| close()><Icon glyph=Glyph::Close/></button>
            </div>
            <form on:submit=move |e| {e.prevent_default(); save();}>
                <div class="brain-fields">
                    <p class="muted">{if crate::host::is_mac() {
                        "Optional. Commands that must pass after every step of this project, such as your tests. The agent gets one try to repair what fails."
                    } else {
                        "This server has no sandbox. Steps with check commands will stop before completion because the checks cannot run here."
                    }}</p>
                    <label>"Commands, one per line"
                        <textarea class="flow-commands" rows="4" spellcheck="false" autocapitalize="off" placeholder="cargo test" prop:value=commands
                            on:input=move |e| commands.set(event_target_value(&e))></textarea>
                    </label>
                    <label>"Steps at the same time, up to 8"
                        <input type="number" min="1" max="8" prop:value=move || parallel.get().to_string()
                            on:input=move |e| parallel.set(event_target_value(&e).parse().unwrap_or(2)) />
                    </label>
                    {crate::host::is_mac().then(|| view! {
                        <label class="flow-check"><input type="checkbox" prop:checked=unprotected on:change=move |e| unprotected.set(event_target_checked(&e)) />
                            "Run checks without protection"</label>
                        <p class="muted">"Protected, they can change only the folder of the cluster and cannot reach the network, or the sign-ins, hidden files and app data in your home folder. Turn this on only for projects that need more, such as Docker."</p>
                    })}
                </div>
                {move || br.error.get().map(|e| view! { <div class="error-box" role="alert">{e}</div> })}
                <div class="brain-buttons">
                    <button type="button" class="button" on:click=move |_| close()>"Cancel"</button>
                    <button type="submit" class="button is-primary" disabled=br.busy>"Save"</button>
                </div>
            </form>
        </dialog>
    }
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

    fn card(id: &str, after: &[&str], state: CardState) -> BoardCard {
        BoardCard {
            id: id.into(),
            draft: CardDraft {
                title: id.into(),
                depends_on: after.iter().map(|s| (*s).to_owned()).collect(),
                ..Default::default()
            },
            state,
            source: None,
            result: String::new(),
            check_result: String::new(),
            error: String::new(),
            attempts: 0,
            commit: None,
            started_ms: None,
            ended_ms: None,
        }
    }

    #[test]
    fn parallel_copies_reuse_slots_and_leave_started_steps_alone() {
        use CardState::*;
        let mut cards = vec![
            card("a", &[], Draft),
            card("b", &[], Draft),
            card("c", &[], Draft),
            card("d", &["a"], Draft),
            card("e", &[], Interrupted),
        ];
        cards[4].attempts = 1;
        let groups = parallel::groups(&cards, 2);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].2, ["a", "c", "d"]);
        assert_eq!(groups[1].2, ["b"]);
        assert!(parallel::groups(&cards, 1).is_empty());
        cards[1].draft.session_id = "second".into();
        assert!(
            parallel::groups(&cards, 2)
                .iter()
                .all(|(_, slot, _)| *slot == 0)
        );
        cards[1].draft.session_id.clear();
        cards[0].state = Done;
        assert_eq!(parallel::groups(&cards, 2)[0].2, ["b", "d"]);
        cards[0].state = Draft;
        assert!(parallel::groups(&[cards[0].clone(), cards[3].clone()], 2).is_empty());
    }

    #[test]
    fn steps_stand_behind_what_they_wait_for() {
        use CardState::*;
        // Not in the order in which they run.
        let cards = [
            card("last", &["left", "right"], Draft),
            card("left", &["first"], Queued),
            card("right", &["first"], Running),
            card("first", &[], Done),
        ];
        assert_eq!(places(&cards), [(2., 0.5), (1., 0.), (1., 1.), (0., 0.5)]);
        assert_eq!(
            progress(&cards),
            "1 of 4 done \u{b7} 1 working \u{b7} 1 waiting"
        );
        assert!(places(&[]).is_empty());
        // Refused by the daemon, but it must not hang the page.
        assert_eq!(places(&[card("a", &["a"], Draft)]).len(), 1);
    }
}
