//! Token accounting and provider plan status for Brain.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageProvider {
    Claude,
    Codex,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenCounts {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Provider reported a total without a trustworthy input/output/cache breakdown.
    #[serde(default)]
    pub unclassified: u64,
}

impl TokenCounts {
    pub fn total(self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .saturating_add(self.unclassified)
    }

    pub fn saturating_add(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_add(other.input),
            output: self.output.saturating_add(other.output),
            cache_read: self.cache_read.saturating_add(other.cache_read),
            cache_write: self.cache_write.saturating_add(other.cache_write),
            unclassified: self.unclassified.saturating_add(other.unclassified),
        }
    }

    pub fn saturating_sub(self, previous: Self) -> Self {
        Self {
            input: self.input.saturating_sub(previous.input),
            output: self.output.saturating_sub(previous.output),
            cache_read: self.cache_read.saturating_sub(previous.cache_read),
            cache_write: self.cache_write.saturating_sub(previous.cache_write),
            unclassified: self.unclassified.saturating_sub(previous.unclassified),
        }
    }
}

/// One persisted, already-differenced accounting bucket. Child ids distinguish nested agents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageBucket {
    pub day: String,
    pub provider: UsageProvider,
    pub task_id: Option<String>,
    pub session_id: String,
    pub member_id: Option<String>,
    pub child_id: Option<String>,
    pub counts: TokenCounts,
    /// False for provider child totals that are already included in the member aggregate.
    #[serde(default = "included_by_default")]
    pub included_in_budget: bool,
}

fn included_by_default() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskBudget {
    /// Cumulative task tokens at which the UI should warn.
    pub warn_at: u64,
    /// Cumulative task tokens at which the daemon blocks another prompt pending confirmation.
    pub stop_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetDecision {
    Allowed,
    Warn,
    Stop,
    NeedsConfirmation,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlanUsage {
    pub provider: Option<UsageProvider>,
    /// Exact provider windows. Never inferred from token counts.
    pub five_hour: Option<super::UsageWindow>,
    pub seven_day: Option<super::UsageWindow>,
    pub updated_at_ms: Option<u64>,
    /// Whether this provider has been enabled for task prompts.
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageLedgerSnapshot {
    pub buckets: Vec<UsageBucket>,
    pub task_budgets: std::collections::BTreeMap<String, TaskBudget>,
    pub plan_usage: Vec<PlanUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UsageAction {
    SetBudget {
        task_id: String,
        budget: Option<TaskBudget>,
    },
    SetProviderEnabled {
        provider: UsageProvider,
        enabled: bool,
    },
    ConfirmNextPrompt {
        task_id: String,
    },
}
