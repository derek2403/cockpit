//! A planning round sends one turn to each selected lead. The conversation
//! belongs to the task, while notes are shared across the whole project.
mod board;
mod chat;
mod memory;
mod usage;

use leptos::{html, prelude::*};
use protocol::{BrainTask, PlanAction, PlanState, Planning};
use wasm_bindgen_futures::spawn_local;

use crate::{
    api,
    brain::{NewCluster, NewTask, active_task},
    dom::{self, storage},
    icons::{Glyph, Icon},
    route::encode,
    state::{Cockpit, use_cockpit},
};

#[derive(Clone, Copy)]
struct Room {
    cockpit: Cockpit,
    id: StoredValue<String>,
    task: Memo<Option<BrainTask>>,
    plan: RwSignal<Option<Planning>>,
    busy: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    load_error: RwSignal<Option<String>>,
    memory: RwSignal<bool>,
    note: RwSignal<String>,
    source: RwSignal<Option<String>>,
    note_id: RwSignal<Option<String>>,
    kind: RwSignal<protocol::PlanNoteKind>,
    scope: RwSignal<String>,
    editing: RwSignal<bool>,
    revision: StoredValue<u64>,
    tab: RwSignal<bool>,
}

impl Room {
    fn load(self) {
        self.revision.update_value(|n| *n += 1);
        let revision = self.revision.get_value();
        let settings = self.cockpit.settings.get_value();
        let path = format!("/api/brain/plan?id={}", encode(&self.id.get_value()));
        spawn_local(async move {
            let result =
                api::exchange(&settings, "GET", &path, None, api::REQUEST_TIMEOUT_MS).await;
            if self.revision.try_get_value() != Some(revision) {
                return;
            }
            match result {
                Ok(value) => {
                    self.plan.set(Some(value));
                    self.load_error.set(None);
                }
                Err(e) => {
                    self.load_error.set(Some(e.message()));
                    self.cockpit.check(&e);
                }
            }
        });
    }

    fn submit(self, action: PlanAction, saved: impl FnOnce() + 'static) {
        if self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        self.error.set(None);
        let settings = self.cockpit.settings.get_value();
        let body = serde_json::to_string(&action).expect("serializable planning action");
        spawn_local(async move {
            let result = api::exchange(
                &settings,
                "POST",
                "/api/brain/plan",
                Some(body),
                api::REQUEST_TIMEOUT_MS,
            )
            .await;
            if self.busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(plan) => {
                    self.revision.update_value(|n| *n += 1);
                    self.plan.set(Some(plan));
                    saved();
                    // A fast lead can finish between the POST and its response.
                    self.load();
                }
                Err(e) => {
                    self.error.set(Some(e.message()));
                    self.cockpit.check(&e);
                    self.load();
                }
            }
        });
    }

    fn has_messages(self) -> bool {
        self.plan
            .with(|plan| plan.as_ref().is_some_and(|p| !p.messages.is_empty()))
    }

    fn pending(self) -> bool {
        self.plan.with(|plan| {
            plan.as_ref()
                .is_some_and(|p| p.messages.iter().any(|m| m.state == PlanState::Pending))
        })
    }
}

#[component]
pub fn PlanningPage() -> impl IntoView {
    let cockpit = use_cockpit();
    let task = Memo::new(move |_| active_task(cockpit));
    // Keep drafts, scroll and focus when the roster or agent state changes.
    let selected = Memo::new(move |_| task.with(|task| task.as_ref().map(|t| t.id.clone())));
    let ready = move || cockpit.brain.tasks.with(|r| r.value.is_some());
    let folder = move || cockpit.route.with(|r| r.folder.clone().unwrap_or_default());
    move || {
        match selected.get() {
        Some(id) => view!{ <Workspace id=id task=task /> }.into_any(),
        None => view!{
            <section class="plan-welcome">
                <Show when=ready fallback=move || cockpit.brain.tasks.with(|r|r.error.clone().unwrap_or_else(||"Loading tasks…".into()))>
                    <Icon glyph=Glyph::Brain />
                    <h2>"Plan a task together"</h2>
                    <p>"Set a goal, add a cluster for each part of the work and ask their leads to plan it here."</p>
                    <NewTask folder=folder() />
                </Show>
            </section>
        }.into_any(),
    }
    }
}

#[component]
fn Workspace(id: String, task: Memo<Option<BrainTask>>) -> impl IntoView {
    let cockpit = use_cockpit();
    let key = StoredValue::new(format!("cockpit.board.{id}"));
    let tab = RwSignal::new(storage::get(&key.get_value()).is_some());
    Effect::new(move |_| storage::set(&key.get_value(), if tab.get() { "board" } else { "" }));
    let chat_tab = NodeRef::<html::Button>::new();
    let board_tab = NodeRef::<html::Button>::new();
    let switch = move |event: leptos::ev::KeyboardEvent| {
        let next = match event.key().as_str() {
            "Home" => false,
            "End" => true,
            "ArrowLeft" | "ArrowRight" => !tab.get_untracked(),
            _ => return,
        };
        event.prevent_default();
        tab.set(next);
        let button = if next { board_tab } else { chat_tab };
        if let Some(button) = button.get() {
            let _ = button.focus();
        }
    };
    let room = Room {
        cockpit,
        id: StoredValue::new(id),
        task,
        plan: RwSignal::default(),
        busy: RwSignal::default(),
        error: RwSignal::default(),
        load_error: RwSignal::default(),
        memory: RwSignal::default(),
        note: RwSignal::default(),
        source: RwSignal::default(),
        note_id: RwSignal::default(),
        kind: RwSignal::new(protocol::PlanNoteKind::Decision),
        scope: RwSignal::new("project".into()),
        editing: RwSignal::default(),
        revision: StoredValue::default(),
        tab,
    };
    Effect::new(move || {
        cockpit.brain.plan_changes.track();
        room.load();
    });
    let notes = move || {
        room.plan.with(|p| {
            p.as_ref()
                .map_or(0, |p| p.memory.len() + p.task_memory.len())
        })
    };
    view! {
        <div class="planning" class:show-notes=room.memory on:keydown=move |e|{if e.key()=="Escape" && room.memory.get_untracked(){room.memory.set(false);}}>
            <section class="plan-main" aria-label="Task workspace">
                <div class="plan-bar">
                    <div>
                        <h2>{move ||task.with(|t|t.as_ref().map(|t|t.title.clone()))}</h2>

                    </div>
                    <usage::Usage room=room />
                    <div class="plan-tabs" role="tablist" on:keydown=switch aria-label="Task workspace">
                        <button node_ref=chat_tab role="tab" tabindex=move ||if tab.get(){-1}else{0} aria-selected=move ||(!room.tab.get()).to_string() class:active=move ||!room.tab.get() on:click=move |_|room.tab.set(false)>"Planning chat"</button>
                        <button node_ref=board_tab role="tab" tabindex=move ||if tab.get(){0}else{-1} aria-selected=move ||room.tab.get().to_string() class:active=room.tab on:click=move |_|room.tab.set(true)>"Board"</button>
                    </div>
                    <button type="button" class="button plan-open-notes" on:click=move |_|room.memory.set(true)>
                        <Icon glyph=Glyph::Pin />"Memory" <span>{notes}</span>
                    </button>
                </div>
                <div class="plan-chat-wrap" class:plan-tab-hidden=move ||room.tab.get()><chat::Conversation room=room /></div>
                <Show when=move ||room.tab.get()><board::BoardView room=room /></Show>
            </section>
            <memory::Memory room=room />
            {move || room.error.get().or_else(||room.load_error.get()).map(|e|view!{
                <div role="alert" class="plan-error">
                    {e}
                    <button class="button" on:click=move |_|{
                        room.error.set(None);
                        room.load_error.set(None);
                        room.load();
                    }>{if room.error.get_untracked().is_some() {"Dismiss"}else{"Retry"}}</button>
                </div>
            })}
        </div>
    }
}
