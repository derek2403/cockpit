//! What is left of a task that is done: what each cluster wrote before its chat was deleted.
use super::*;
use crate::{brain::AfterTask, format::plural};
use protocol::PlanMessage;

/// The last one of each cluster, as a summary that failed can be asked for again.
fn summaries(messages: &[PlanMessage]) -> Vec<PlanMessage> {
    let mut found: Vec<PlanMessage> = Vec::new();
    for message in messages.iter().filter(|m| m.closing) {
        found.retain(|m| m.session_id != message.session_id);
        found.push(message.clone());
    }
    found
}

#[component]
pub(super) fn Summary(room: Room) -> impl IntoView {
    let task = room.task;
    let list = Memo::new(move |_| {
        room.plan
            .with(|p| p.as_ref().map(|p| summaries(&p.messages)))
    });
    let pending = Signal::derive(move || room.pending());
    let left = Memo::new(move |_| task.with(|t| t.as_ref().map_or(0, |t| t.members.len())));
    let note = move || {
        let left = left.get();
        let chats = plural(left as u32, "chat");
        if pending.get() {
            "The clusters write their summaries. Each chat is deleted after that.".to_owned()
        } else if left > 0 {
            format!("{chats} of this task still there.")
        } else if list.with(|l| l.as_ref().is_some_and(Vec::is_empty)) {
            "No summaries were written for this task.".to_owned()
        } else {
            String::new()
        }
    };
    view! {
        <div class="plan-stream">
            <div class="plan-transcript plan-summary">
                <p class="plan-objective">{move || task.with(|t| t.as_ref().map(|t| t.goal.clone()))}</p>
                <Show when=move || list.with(Option::is_some) fallback=|| view!{<p class="muted">"Loading summaries…"</p>}>
                    <For each=move || list.get().unwrap_or_default() key=|m| (m.id.clone(), m.state as u8, m.text.len()) let:message>
                        <chat::Message room=room message=message />
                    </For>
                    <p class="muted" role="status">{note}</p>
                </Show>
                {move || task.get().filter(|t| t.done).map(|task| view!{ <AfterTask task=task busy=pending /> })}
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_summary_of_each_cluster_counts() {
        let message = |id: &str, session: Option<&str>, closing, state| PlanMessage {
            id: id.into(),
            session_id: session.map(Into::into),
            author: "Backend".into(),
            text: String::new(),
            at_ms: 0,
            state,
            recipients: vec![],
            closing,
        };
        let messages = [
            message("plan", Some("a"), false, PlanState::Done),
            message("ask", None, false, PlanState::Done),
            message("a1", Some("a"), true, PlanState::Failed),
            message("b1", Some("b"), true, PlanState::Done),
            message("a2", Some("a"), true, PlanState::Done),
        ];
        let ids: Vec<_> = summaries(&messages).into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["b1", "a2"]);
    }
}
