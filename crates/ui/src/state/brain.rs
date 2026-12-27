//! Roster changes matter to ordinary chats as well. Only a visible tree needs live snapshots.
use super::*;
use protocol::{AgentSnapshot, BrainMember, BrainTask, TaskInfo};

#[derive(Clone, Copy)]
pub struct Brain {
    pub tasks: RwSignal<Remote<Vec<BrainTask>>>,
    pub agents: RwSignal<Remote<Vec<AgentSnapshot>>>,
    pub selected: RwSignal<Option<String>>,
    pub open_child: RwSignal<Option<(String, Vec<TaskInfo>)>>,
    revision: StoredValue<u64>,
    roster: StoredValue<Rc<Coalesce>, LocalStorage>,
    live: StoredValue<Rc<Coalesce>, LocalStorage>,
}

impl Brain {
    pub(super) fn new() -> Self {
        Self {
            tasks: RwSignal::default(),
            agents: RwSignal::default(),
            selected: RwSignal::default(),
            open_child: RwSignal::default(),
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
    pub fn plan_only(self) -> bool {
        self.route.with(|route| {
            route.session.as_ref().is_some_and(|id| {
                self.brain.tasks.with(|tasks| {
                    tasks
                        .value
                        .iter()
                        .flatten()
                        .any(|task| task.members.iter().skip(1).any(|m| &m.session_id == id))
                })
            })
        })
    }

    pub fn refresh_brain(self) {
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
        });
        self.refresh_agents();
    }

    pub(super) fn refresh_agents(self) {
        if self.left.get_untracked() != Page::Brain || is_hidden() {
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
