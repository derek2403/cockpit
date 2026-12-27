//! Provider reports can arrive mid-turn. Apply the task limit to all of its
//! running chats, including a helper waiting for another CLI.
use super::{Rooms, Shared, lock, usage::Attribution};
use crate::state::now_ms;
use protocol::{BudgetDecision, ChatEvent, TokenCounts, UsageProvider};
use uuid::Uuid;

impl Rooms {
    pub(crate) fn record_tokens(
        &self,
        state: &Shared,
        id: Uuid,
        provider: UsageProvider,
        child_id: Option<&str>,
        counts: TokenCounts,
    ) {
        let identity = self.usage_identity(id);
        let task_id = identity.as_ref().map(|(task, _)| task.as_str());
        let before = task_id.map(|task| self.usage.decision(task));
        let delta = self.usage.record_cumulative(
            provider,
            &id.to_string(),
            Attribution {
                task_id,
                member_id: identity.as_ref().map(|(_, member)| member.as_str()),
                child_id,
                included_in_budget: !(provider == UsageProvider::Claude && child_id.is_some()),
            },
            counts,
            now_ms(),
        );
        let Some(task) = task_id else { return };
        if delta.total() == 0 {
            return;
        }
        let after = self.usage.decision(task);
        // A confirmed extra turn begins over the limit. Do not interrupt it
        // again on every token report.
        if before == Some(after) {
            return;
        }
        let notice = match after {
            BudgetDecision::Warn => "This task has reached its token warning threshold.",
            BudgetDecision::Stop => {
                "Task token budget reached. Open Usage in Brain to confirm another turn."
            }
            _ => return,
        };
        super::board::wake(state);
        let members = lock(&self.current)
            .iter()
            .find(|t| t.id == task)
            .into_iter()
            .flat_map(|t| &t.members)
            .filter_map(|m| Uuid::parse_str(&m.session_id).ok())
            .collect::<Vec<_>>();
        for member in members {
            let session = state.runner.session(member);
            if session.is_active() {
                session.tell(ChatEvent::Notice {
                    text: notice.to_string(),
                });
                // Claude gives us the totals with its final result. Preserve
                // that result and stop its still-running peers.
                if after == BudgetDecision::Stop
                    && !(provider == UsageProvider::Claude && member == id)
                {
                    session.abort();
                }
            }
        }
    }
}
