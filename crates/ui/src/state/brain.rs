//! Roster changes matter to ordinary chats as well. Only a visible tree needs live snapshots.
use super::*;
use crate::dom::storage;
use protocol::{AgentSnapshot, BrainMember, BrainProgress, BrainTask, LeftCopy, TaskInfo};

const PLAN_ROUTE: &str = "cockpit.planning";

/// What the workspace of a task shows.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Chat,
    Board,
    /// Of a task that is done.
    Summary,
}

#[derive(Clone, Copy)]
pub struct Brain {
    pub tasks: RwSignal<Remote<Vec<BrainTask>>>,
    /// Apart from the tasks, as a new count must not build their panels again.
    progress: RwSignal<Remote<Vec<BrainProgress>>>,
    pub agents: RwSignal<Remote<Vec<AgentSnapshot>>>,
    pub planning: RwSignal<bool>,
    pub active_cards: RwSignal<Vec<(String, String)>>,
    pub tab: RwSignal<Tab>,
    pub plan_changes: RwSignal<()>,
    pub selected: RwSignal<Option<String>>,
    pub open_child: RwSignal<Option<(String, Vec<TaskInfo>)>>,
    /// What became of the copies of the project whose clusters were deleted just now, until
    /// the user has read it. Their task may be gone by then.
    pub copies: RwSignal<Vec<LeftCopy>>,
    revision: StoredValue<u64>,
    roster: StoredValue<Rc<Coalesce>, LocalStorage>,
    live: StoredValue<Rc<Coalesce>, LocalStorage>,
}

impl Brain {
    pub(super) fn new() -> Self {
        Self {
            tasks: RwSignal::default(),
            progress: RwSignal::default(),
            agents: RwSignal::default(),
            planning: RwSignal::new(storage::get(PLAN_ROUTE).as_deref() == Some(&fragment())),
            active_cards: RwSignal::default(),
            tab: RwSignal::default(),
            plan_changes: RwSignal::default(),
            selected: RwSignal::default(),
            open_child: RwSignal::default(),
            copies: RwSignal::default(),
            revision: StoredValue::default(),
            roster: StoredValue::new_local(Rc::default()),
            live: StoredValue::new_local(Rc::default()),
        }
    }

    pub fn saved(self, task: BrainTask) {
        self.revision.update_value(|n| *n += 1);
        self.tasks.update(|remote| {
            let tasks = remote.value.get_or_insert_default();
            if let Some(row) = tasks.iter_mut().find(|row| row.id == task.id) {
                *row = task;
            } else {
                tasks.push(task);
            }
        });
    }

    pub fn deleted(self, task: &str) {
        self.revision.update_value(|n| *n += 1);
        self.tasks.update(|remote| {
            if let Some(tasks) = &mut remote.value {
                tasks.retain(|row| row.id != task);
            }
        });
    }

    /// How far the steps of a task are, if it has any.
    pub fn progress(self, task: &str) -> Option<BrainProgress> {
        self.progress.with(|remote| {
            let mut all = remote.value.iter().flatten();
            all.find(|progress| progress.id == task).cloned()
        })
    }

    pub fn member(self, session: &str) -> Option<BrainMember> {
        self.tasks.with(|remote| {
            remote
                .value
                .as_ref()?
                .iter()
                .flat_map(|t| &t.members)
                .find(|m| m.session_id == session)
                .cloned()
        })
    }
}

impl Cockpit {
    pub fn planning(self) -> bool {
        self.left.get() == Page::Brain && self.brain.planning.get()
    }

    pub(super) fn remember_view(self) {
        // A link to a different session should always open that chat.
        let route = self.planning().then(|| self.route.with(Route::fragment));
        storage::set(PLAN_ROUTE, route.as_deref().unwrap_or_default());
    }

    /// Whether the member in view begins each prompt with a plan.
    pub fn plans_first(self) -> bool {
        self.member(|at, m| at != 0 && m.folder.is_none()) || self.plan_only()
    }

    /// Whether it never edits, not even after the user has approved a plan.
    pub fn plan_only(self) -> bool {
        self.member(|_, m| m.helper.is_some() || m.options.plan)
    }

    // As the daemon decides it.
    fn member(self, is_so: impl Fn(usize, &BrainMember) -> bool) -> bool {
        self.route.with(|route| {
            route.session.as_ref().is_some_and(|id| {
                self.brain.tasks.with(|tasks| {
                    tasks
                        .value
                        .iter()
                        .flatten()
                        .flat_map(|task| task.members.iter().enumerate())
                        .any(|(at, m)| &m.session_id == id && is_so(at, m))
                })
            })
        })
    }

    pub fn refresh_brain(self) {
        self.brain.plan_changes.set(());
        self.brain.roster.get_value().run(move || async move {
            let Some(settings) = self.settings.try_get_value() else {
                return;
            };
            let rev = self.brain.revision.get_value();
            let result = api::exchange(
                &settings,
                "GET",
                "/api/brain",
                None,
                api::REQUEST_TIMEOUT_MS,
            )
            .await;
            if self.brain.revision.try_get_value() == Some(rev) {
                store(self, self.brain.tasks, result);
            }
            let path = "/api/brain/progress";
            let result = api::exchange(&settings, "GET", path, None, api::REQUEST_TIMEOUT_MS).await;
            store(self, self.brain.progress, result);
        });
        self.refresh_agents();
    }

    /// For a page that shows what the agents do.
    pub fn refresh_brain_agents(self) {
        self.refresh_agents();
    }

    pub(super) fn refresh_agents(self) {
        if (self.left.get_untracked() != Page::Brain
            && !self.panel_open.get_untracked()
            && !self.brain.planning.get_untracked())
            || is_hidden()
        {
            return;
        }
        self.brain.live.get_value().run(move || async move {
            let Some(settings) = self.settings.try_get_value() else {
                return;
            };
            let result = api::exchange(
                &settings,
                "GET",
                "/api/agents",
                None,
                api::REQUEST_TIMEOUT_MS,
            )
            .await;
            store(self, self.brain.agents, result);
        });
    }
}
