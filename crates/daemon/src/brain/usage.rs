//! Persistent Brain usage accounting. Provider reports are cumulative per session, so this
//! store differences them before accumulating task totals; child reports stay independently keyed.
use std::{path::Path, sync::Mutex};

use protocol::{
    BudgetDecision, PlanUsage, TaskBudget, TokenCounts, UsageBucket, UsageLedgerSnapshot,
    UsageProvider,
};
use serde::{Deserialize, Serialize};

use crate::state::{lock, read_private, write_private};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Baseline {
    provider: UsageProvider,
    session_id: String,
    child_id: Option<String>,
    counts: TokenCounts,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Saved {
    snapshot: UsageLedgerSnapshot,
    #[serde(default)]
    baselines: Vec<Baseline>,
    #[serde(default)]
    confirmed_tasks: Vec<String>,
}

pub struct Ledger {
    path: std::path::PathBuf,
    saved: Mutex<Saved>,
}

#[derive(Debug, Clone, Copy)]
pub struct Attribution<'a> {
    pub task_id: Option<&'a str>,
    pub member_id: Option<&'a str>,
    pub child_id: Option<&'a str>,
    pub included_in_budget: bool,
}

fn day_label(now_ms: u64) -> String {
    // Howard Hinnant's civil_from_days, with Unix epoch days as input.
    let z = (now_ms / 86_400_000) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

impl Ledger {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("brain-usage.json");
        Self {
            saved: Mutex::new(read_private(&path)),
            path,
        }
    }

    fn persist(&self, saved: &Saved) {
        if let Ok(bytes) = serde_json::to_vec(saved)
            && let Err(error) = write_private(&self.path, &bytes)
        {
            tracing::warn!("could not save Brain usage: {error}");
        }
    }

    pub fn snapshot(&self) -> UsageLedgerSnapshot {
        lock(&self.saved).snapshot.clone()
    }

    pub fn configure_budget(&self, task_id: &str, budget: Option<TaskBudget>) {
        let mut saved = lock(&self.saved);
        saved.confirmed_tasks.retain(|id| id != task_id);
        if let Some(budget) = budget {
            saved
                .snapshot
                .task_budgets
                .insert(task_id.to_owned(), budget);
        } else {
            saved.snapshot.task_budgets.remove(task_id);
        }
        self.persist(&saved);
    }

    /// Record a cumulative provider report. Returns only the new counts so callers can render
    /// an incremental update. A reset or roll back starts a new baseline without subtracting.
    pub fn record_cumulative(
        &self,
        provider: UsageProvider,
        session_id: &str,
        attribution: Attribution<'_>,
        cumulative: TokenCounts,
        now_ms: u64,
    ) -> TokenCounts {
        let mut saved = lock(&self.saved);
        let Attribution {
            task_id,
            member_id,
            child_id,
            included_in_budget,
        } = attribution;
        let baseline = saved.baselines.iter_mut().find(|b| {
            b.provider == provider
                && b.session_id == session_id
                && b.child_id.as_deref() == child_id
        });
        let delta = if let Some(baseline) = baseline {
            let delta = cumulative.saturating_sub(baseline.counts);
            baseline.counts = cumulative;
            delta
        } else {
            saved.baselines.push(Baseline {
                provider,
                session_id: session_id.to_owned(),
                child_id: child_id.map(str::to_owned),
                counts: cumulative,
            });
            cumulative
        };
        if delta.total() > 0 {
            let day = day_label(now_ms);
            if let Some(bucket) = saved.snapshot.buckets.iter_mut().find(|b| {
                b.day == day
                    && b.provider == provider
                    && b.task_id.as_deref() == task_id
                    && b.session_id == session_id
                    && b.member_id.as_deref() == member_id
                    && b.child_id.as_deref() == child_id
                    && b.included_in_budget == included_in_budget
            }) {
                bucket.counts = bucket.counts.saturating_add(delta);
            } else {
                saved.snapshot.buckets.push(UsageBucket {
                    day,
                    provider,
                    task_id: task_id.map(str::to_owned),
                    session_id: session_id.to_owned(),
                    member_id: member_id.map(str::to_owned),
                    child_id: child_id.map(str::to_owned),
                    counts: delta,
                    included_in_budget,
                });
            }
            self.persist(&saved);
        }
        delta
    }

    pub fn report_limits(&self, provider: UsageProvider, usage: &protocol::UsageSnapshot) {
        self.set_plan_usage(PlanUsage {
            provider: Some(provider),
            five_hour: usage.five_hour.clone(),
            seven_day: usage.seven_day.clone(),
            updated_at_ms: usage.updated_at_ms,
            enabled: true,
        });
    }

    fn set_plan_usage(&self, mut plan: PlanUsage) {
        let mut saved = lock(&self.saved);
        if let Some(current) = saved
            .snapshot
            .plan_usage
            .iter_mut()
            .find(|p| p.provider == plan.provider)
        {
            // A fresh CLI report must never unpause a provider.
            plan.enabled = current.enabled;
            *current = plan;
        } else {
            saved.snapshot.plan_usage.push(plan);
        }
        self.persist(&saved);
    }

    pub(crate) fn exhausted(&self, provider: UsageProvider) -> bool {
        let now = crate::state::now_ms();
        lock(&self.saved)
            .snapshot
            .plan_usage
            .iter()
            .filter(|p| p.provider == Some(provider))
            .flat_map(|p| [&p.five_hour, &p.seven_day])
            .flatten()
            .any(|w| w.used_percent >= 100.0 && w.resets_at_ms.is_none_or(|t| t > now))
    }

    pub fn provider_enabled(&self, provider: UsageProvider) -> bool {
        lock(&self.saved)
            .snapshot
            .plan_usage
            .iter()
            .find(|p| p.provider == Some(provider))
            .is_none_or(|p| p.enabled)
    }

    pub fn set_provider_enabled(&self, provider: UsageProvider, enabled: bool) {
        let mut saved = lock(&self.saved);
        if let Some(plan) = saved
            .snapshot
            .plan_usage
            .iter_mut()
            .find(|p| p.provider == Some(provider))
        {
            plan.enabled = enabled;
        } else {
            saved.snapshot.plan_usage.push(PlanUsage {
                provider: Some(provider),
                enabled,
                ..Default::default()
            });
        }
        self.persist(&saved);
    }

    fn total(saved: &Saved, task_id: &str) -> u64 {
        saved
            .snapshot
            .buckets
            .iter()
            .filter(|b| b.included_in_budget && b.task_id.as_deref() == Some(task_id))
            .fold(0u64, |sum, b| sum.saturating_add(b.counts.total()))
    }

    fn check(saved: &Saved, task_id: &str) -> BudgetDecision {
        let Some(budget) = saved.snapshot.task_budgets.get(task_id) else {
            return BudgetDecision::Allowed;
        };
        let total = Self::total(saved, task_id);
        if total >= budget.stop_at {
            BudgetDecision::Stop
        } else if total >= budget.warn_at {
            BudgetDecision::Warn
        } else {
            BudgetDecision::Allowed
        }
    }

    pub fn decision(&self, task_id: &str) -> BudgetDecision {
        Self::check(&lock(&self.saved), task_id)
    }

    /// The confirmation authorizes exactly the next prompt for this task.
    pub fn confirm_next_prompt(&self, task_id: &str) -> bool {
        let mut saved = lock(&self.saved);
        if Self::check(&saved, task_id) != BudgetDecision::Stop {
            return false;
        }
        if !saved.confirmed_tasks.iter().any(|id| id == task_id) {
            saved.confirmed_tasks.push(task_id.to_owned());
        }
        self.persist(&saved);
        true
    }

    pub fn authorize_prompt(&self, task_id: Option<&str>, confirmed: bool) -> BudgetDecision {
        let Some(task_id) = task_id else {
            return BudgetDecision::Allowed;
        };
        let mut saved = lock(&self.saved);
        let decision = Self::check(&saved, task_id);
        if !matches!(
            decision,
            BudgetDecision::Stop | BudgetDecision::NeedsConfirmation
        ) || !confirmed
        {
            return decision;
        }
        if let Some(index) = saved.confirmed_tasks.iter().position(|id| id == task_id) {
            saved.confirmed_tasks.remove(index);
            self.persist(&saved);
            BudgetDecision::Allowed
        } else {
            decision
        }
    }
}

impl super::Rooms {
    pub(crate) fn usage_identity(&self, session_id: uuid::Uuid) -> Option<(String, String)> {
        lock(&self.current).iter().find_map(|task| {
            task.members
                .iter()
                .find(|member| member.session_id == session_id.to_string())
                .map(|member| (task.id.clone(), member.session_id.clone()))
        })
    }
}

pub async fn get(
    axum::extract::State(state): axum::extract::State<crate::state::Shared>,
) -> axum::Json<UsageLedgerSnapshot> {
    axum::Json(state.brain.usage.snapshot())
}

pub async fn change(
    axum::extract::State(state): axum::extract::State<crate::state::Shared>,
    body: Result<axum::Json<protocol::UsageAction>, axum::extract::rejection::JsonRejection>,
) -> Result<axum::Json<UsageLedgerSnapshot>, (axum::http::StatusCode, axum::Json<protocol::ApiError>)>
{
    use protocol::UsageAction;
    let axum::Json(action) = body.map_err(|_| {
        (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(protocol::ApiError {
                error: "Cannot read the usage change".into(),
            }),
        )
    })?;
    match action {
        UsageAction::SetBudget { task_id, budget } => {
            if !lock(&state.brain.current)
                .iter()
                .any(|task| task.id == task_id)
            {
                return Err((
                    axum::http::StatusCode::NOT_FOUND,
                    axum::Json(protocol::ApiError {
                        error: "Unknown task".into(),
                    }),
                ));
            }
            if budget.is_some_and(|b| b.stop_at == 0 || b.warn_at > b.stop_at) {
                return Err((
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(protocol::ApiError {
                        error: "Set a positive stop limit with a warning limit no higher than it"
                            .into(),
                    }),
                ));
            }
            state.brain.usage.configure_budget(&task_id, budget);
        }
        UsageAction::SetProviderEnabled { provider, enabled } => {
            state.brain.usage.set_provider_enabled(provider, enabled)
        }
        UsageAction::ConfirmNextPrompt { task_id } => {
            if !lock(&state.brain.current)
                .iter()
                .any(|task| task.id == task_id)
            {
                return Err((
                    axum::http::StatusCode::NOT_FOUND,
                    axum::Json(protocol::ApiError {
                        error: "Unknown task".into(),
                    }),
                ));
            }
            if !state.brain.usage.confirm_next_prompt(&task_id) {
                return Err((axum::http::StatusCode::BAD_REQUEST, axum::Json(protocol::ApiError { error: "A confirmation is only available after this task reaches its stop budget".into() })));
            }
        }
    }
    super::board::wake(&state);
    Ok(axum::Json(state.brain.usage.snapshot()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn differences_cumulative_counts_and_enforces_budget_with_one_confirmation() {
        let dir = std::env::temp_dir().join(format!(
            "brain-usage-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = Ledger::load(&dir);
        ledger.configure_budget(
            "task",
            Some(TaskBudget {
                warn_at: 10,
                stop_at: 20,
            }),
        );
        assert!(!ledger.confirm_next_prompt("task"));
        let attribution = Attribution {
            task_id: Some("task"),
            member_id: Some("member"),
            child_id: None,
            included_in_budget: true,
        };
        let first = ledger.record_cumulative(
            UsageProvider::Claude,
            "session",
            attribution,
            TokenCounts {
                input: 8,
                output: 2,
                ..Default::default()
            },
            1_800_000_000_000,
        );
        let next = ledger.record_cumulative(
            UsageProvider::Claude,
            "session",
            attribution,
            TokenCounts {
                input: 18,
                output: 4,
                ..Default::default()
            },
            1_800_000_000_000,
        );
        assert_eq!(first.total(), 10);
        assert_eq!(next.total(), 12);
        assert_eq!(ledger.decision("task"), BudgetDecision::Stop);
        assert_eq!(Ledger::total(&lock(&ledger.saved), "task"), 22);
        assert!(ledger.confirm_next_prompt("task"));
        assert_eq!(
            ledger.authorize_prompt(Some("task"), true),
            BudgetDecision::Allowed
        );
        assert_eq!(
            ledger.authorize_prompt(Some("task"), true),
            BudgetDecision::Stop
        );
        assert_eq!(ledger.snapshot().buckets[0].day, "2027-01-15");
        ledger.set_plan_usage(PlanUsage {
            provider: Some(UsageProvider::Claude),
            five_hour: Some(protocol::UsageWindow {
                used_percent: 72.5,
                resets_at_ms: Some(1_800_000_000_000),
            }),
            seven_day: None,
            updated_at_ms: Some(1_800_000_000_000),
            enabled: true,
        });
        ledger.set_provider_enabled(UsageProvider::Claude, false);
        let report = ledger.snapshot().plan_usage[0].clone();
        ledger.set_plan_usage(PlanUsage {
            enabled: true,
            ..report
        });
        let snapshot = Ledger::load(&dir).snapshot();
        assert_eq!(
            snapshot.plan_usage[0]
                .five_hour
                .as_ref()
                .unwrap()
                .used_percent,
            72.5
        );
        assert!(!snapshot.plan_usage[0].enabled);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn claude_child_report_is_visible_but_not_added_to_aggregate_budget() {
        let dir = std::env::temp_dir().join(format!(
            "brain-child-usage-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = Ledger::load(&dir);
        ledger.configure_budget(
            "task",
            Some(TaskBudget {
                warn_at: 5,
                stop_at: 10,
            }),
        );
        ledger.record_cumulative(
            UsageProvider::Claude,
            "session",
            Attribution {
                task_id: Some("task"),
                member_id: Some("member"),
                child_id: None,
                included_in_budget: true,
            },
            TokenCounts {
                input: 4,
                output: 2,
                ..Default::default()
            },
            1_800_000_000_000,
        );
        ledger.record_cumulative(
            UsageProvider::Claude,
            "session",
            Attribution {
                task_id: Some("task"),
                member_id: Some("member"),
                child_id: Some("child"),
                included_in_budget: false,
            },
            TokenCounts {
                unclassified: 900,
                ..Default::default()
            },
            1_800_000_000_000,
        );
        assert_eq!(ledger.decision("task"), BudgetDecision::Warn);
        let child = ledger
            .snapshot()
            .buckets
            .into_iter()
            .find(|bucket| bucket.child_id.as_deref() == Some("child"))
            .unwrap();
        assert_eq!(child.counts.unclassified, 900);
        assert!(!child.included_in_budget);
        let actual = Ledger::total(&lock(&ledger.saved), "task");
        ledger.configure_budget(
            "task",
            Some(TaskBudget {
                warn_at: actual,
                stop_at: actual + 1,
            }),
        );
        assert!(!ledger.confirm_next_prompt("task"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
