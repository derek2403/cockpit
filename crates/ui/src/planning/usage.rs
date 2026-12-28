use super::Room;
use leptos::{html, prelude::*};
use protocol::{
    Agent, BrainAction, PlanUsage, RunOptions, TaskBudget, UsageAction, UsageLedgerSnapshot,
    UsageProvider,
};
use wasm_bindgen_futures::spawn_local;

fn provider_name(provider: UsageProvider) -> &'static str {
    match provider {
        UsageProvider::Claude => "Claude",
        UsageProvider::Codex => "Codex",
    }
}
fn tokens(counts: protocol::TokenCounts) -> String {
    if counts.unclassified > 0 && counts.unclassified == counts.total() {
        return format!("{} tokens, included in the lead total", counts.total());
    }
    let mut text = format!(
        "{} total · {} input · {} output · {} cache read · {} cache write",
        counts.total(),
        counts.input,
        counts.output,
        counts.cache_read,
        counts.cache_write
    );
    if counts.unclassified > 0 {
        text.push_str(&format!(" · {} reported total", counts.unclassified));
    }
    text
}
fn percent(limit: Option<&protocol::UsageWindow>) -> String {
    limit.map_or_else(
        || "Not reported".into(),
        |w| format!("{:.0}% used", w.used_percent),
    )
}
fn task_total(snapshot: &UsageLedgerSnapshot, task: &str) -> protocol::TokenCounts {
    snapshot
        .buckets
        .iter()
        .filter(|b| b.task_id.as_deref() == Some(task) && b.included_in_budget)
        .fold(protocol::TokenCounts::default(), |sum, b| {
            sum.saturating_add(b.counts)
        })
}

#[component]
pub(super) fn Usage(room: Room) -> impl IntoView {
    let opened = RwSignal::new(false);
    let snapshot = RwSignal::<Option<UsageLedgerSnapshot>>::new(None);
    let busy = RwSignal::new(false);
    let error = RwSignal::<Option<String>>::new(None);
    let warn = RwSignal::new(String::new());
    let stop = RwSignal::new(String::new());
    let dialog = NodeRef::<html::Dialog>::new();
    let task_id = move || room.id.get_value();

    let confirmed = RwSignal::new(false);
    let load = move || {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        confirmed.set(false);
        let check_codex = room.cockpit.has_codex();
        let settings = room.cockpit.settings.get_value();
        spawn_local(async move {
            let first = crate::api::exchange::<UsageLedgerSnapshot>(
                &settings,
                "GET",
                "/api/brain/usage",
                None,
                crate::api::REQUEST_TIMEOUT_MS,
            )
            .await;
            if check_codex
                && first.as_ref().is_ok_and(|s| {
                    s.plan_usage
                        .iter()
                        .find(|u| u.provider == Some(UsageProvider::Codex))
                        .is_none_or(|u| u.enabled)
                })
            {
                // This only reads the provider's account limits; it never starts a turn.
                let _ = crate::api::exchange::<protocol::UsageSnapshot>(
                    &settings,
                    "GET",
                    "/api/codex/usage",
                    None,
                    crate::api::REQUEST_TIMEOUT_MS,
                )
                .await;
            }
            let result = crate::api::exchange(
                &settings,
                "GET",
                "/api/brain/usage",
                None,
                crate::api::REQUEST_TIMEOUT_MS,
            )
            .await
            .or(first);
            if busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(value) => {
                    let budget = value.task_budgets.get(&task_id());
                    warn.set(budget.map_or_else(String::new, |b| b.warn_at.to_string()));
                    stop.set(budget.map_or_else(String::new, |b| b.stop_at.to_string()));
                    snapshot.set(Some(value));
                    error.set(None);
                }
                Err(e) => {
                    error.set(Some(e.message()));
                    room.cockpit.check(&e);
                }
            }
        });
    };
    let apply = move |action: UsageAction| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        let settings = room.cockpit.settings.get_value();
        let body = serde_json::to_string(&action).expect("serializable usage action");
        spawn_local(async move {
            let result = crate::api::exchange(
                &settings,
                "POST",
                "/api/brain/usage",
                Some(body),
                crate::api::REQUEST_TIMEOUT_MS,
            )
            .await;
            if busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(value) => {
                    match action {
                        UsageAction::ConfirmNextPrompt { .. } => confirmed.set(true),
                        UsageAction::SetBudget { .. } => confirmed.set(false),
                        _ => {}
                    }
                    snapshot.set(Some(value));
                    error.set(None);
                }
                Err(e) => {
                    error.set(Some(e.message()));
                    room.cockpit.check(&e);
                }
            }
        });
    };
    Effect::new(move || {
        if let Some(dialog) = dialog.get() {
            if opened.get() && !dialog.open() {
                let _ = dialog.show_modal();
            } else if !opened.get() && dialog.open() {
                dialog.close();
            }
        }
    });
    let save_budget = move |_| {
        let warning = warn.get_untracked().trim().parse::<u64>().ok();
        let cap = stop.get_untracked().trim().parse::<u64>().ok();
        let budget = match (warning, cap) {
            (None, None) => None,
            (Some(warn_at), Some(stop_at)) if stop_at > 0 && warn_at <= stop_at => {
                Some(TaskBudget { warn_at, stop_at })
            }
            _ => {
                error.set(Some("Enter a warning and a larger positive stop limit, or clear both to disable the budget.".into()));
                return;
            }
        };
        apply(UsageAction::SetBudget {
            task_id: task_id(),
            budget,
        });
    };
    let unavailable = move |provider| {
        busy.get()
            || snapshot.with(|snapshot| {
                snapshot.as_ref().is_none_or(|s| {
                    s.plan_usage
                        .iter()
                        .find(|u| u.provider == Some(provider))
                        .is_some_and(|u| !u.enabled)
                        || (!confirmed.get()
                            && s.task_budgets
                                .get(&task_id())
                                .is_some_and(|b| task_total(s, &task_id()).total() >= b.stop_at))
                })
            })
            || room.task.with(|task| task.as_ref().is_none_or(|t| t.done))
    };
    let continue_with = move |agent: Agent| {
        let id = task_id();
        let goal = room.task.with(|task| {
            task.as_ref()
                .map_or_else(String::new, |task| task.goal.clone())
        });
        let name = match agent {
            Agent::Claude => "Claude continuation",
            Agent::Codex => "Codex continuation",
        };
        let message = format!(
            "Continue this task from its shared task memory. The task goal is:\n\n{goal}\n\nFirst review the memory and current progress, then continue the work. Report any missing context before making changes."
        );
        let prompt = format!("Add {name} and send one turn?\n\n{message}");
        if !web_sys::window().is_some_and(|w| w.confirm_with_message(&prompt).unwrap_or(false)) {
            return;
        }
        let action = BrainAction::Invite {
            id,
            name: name.into(),
            agent,
            options: RunOptions::default(),
            message,
        };
        let settings = room.cockpit.settings.get_value();
        busy.set(true);
        spawn_local(async move {
            let body = serde_json::to_string(&action).expect("serializable brain action");
            let result = crate::api::exchange::<protocol::BrainTask>(
                &settings,
                "POST",
                "/api/brain",
                Some(body),
                60_000,
            )
            .await;
            if busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(_) => {
                    room.cockpit.refresh_brain();
                    opened.set(false);
                }
                Err(e) => {
                    error.set(Some(e.message()));
                    room.cockpit.check(&e);
                }
            }
        });
    };

    view! {
        <button type="button" class="button is-quiet brain-usage-open" aria-label="Task usage and provider limits" on:click=move |_|{opened.set(true);load();}>
            "Usage"
        </button>
        <dialog class="dialog brain-usage" aria-labelledby="brain-usage-title" node_ref=dialog on:close=move |_|opened.set(false)>
            <div class="dialog-head">
                <h2 id="brain-usage-title">"Task usage"</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_|opened.set(false)>"×"</button>
            </div>
            <section class="brain-usage-budget">
                <h3>"Task budget"</h3>
                <p>{move||format!("{} tokens recorded",snapshot.get().map_or(0,|s|task_total(&s,&task_id()).total()))}</p>
                <label>"Warn at tokens"<input type="number" disabled=busy min="0" step="1000" prop:value=warn on:input=move|ev|warn.set(event_target_value(&ev)) /></label>
                <label>"Stop at tokens"<input type="number" disabled=busy min="1" step="1000" prop:value=stop on:input=move|ev|stop.set(event_target_value(&ev)) /></label>
                <button class="button" type="button" disabled=busy on:click=save_budget>"Save budget"</button>
                {move||snapshot.get().and_then(|s|s.task_budgets.get(&task_id()).copied().map(|budget|(s,budget))).map(|(s,budget)|{
                    let total=task_total(&s,&task_id()).total();
                    if total>=budget.stop_at && confirmed.get(){view!{<p role="status">"One more prompt approved."</p>}.into_any()}else if total>=budget.stop_at {view!{<p role="alert">"Budget reached. The next task prompt is stopped until you confirm it."<button class="button is-primary" disabled=busy on:click=move |_|apply(UsageAction::ConfirmNextPrompt{task_id:task_id()})>"Confirm one more prompt"</button></p>}.into_any()}
                    else if total>=budget.warn_at {view!{<p role="status">"Task token warning threshold reached."</p>}.into_any()}
                    else {view!{<p role="status">"Budget active. Cockpit warns at the first limit, then pauses at the stop limit."</p>}.into_any()}
                })}
            </section>
            <p>"Plan percentages come from each provider. Switching a provider off pauses new prompts in all chats."</p>
            {move || error.get().map(|e|view!{<p role="alert" class="error-box">{e}</p>})}
            <section class="brain-usage-limits" aria-label="Provider switches and plan limits">
                <h3>"All chats · Providers and plan limits"</h3>
                <For each=||[UsageProvider::Claude,UsageProvider::Codex] key=|p|*p let:provider>
                    <div class="brain-usage-provider">
                        <label><input type="checkbox"
                            prop:checked=move||snapshot.get().and_then(|s|s.plan_usage.iter().find(|u|u.provider==Some(provider)).map(|u|u.enabled)).unwrap_or(true)
                            disabled=busy
                            on:change=move|ev|apply(UsageAction::SetProviderEnabled{provider,enabled:event_target_checked(&ev)}) />
                            {provider_name(provider)}" prompts enabled across all chats"</label>
                        {move||snapshot.get().and_then(|s|s.plan_usage.iter().find(|u|u.provider==Some(provider)).cloned()).map(|plan:PlanUsage|view!{
                            <span>{"5 hours · "}{percent(plan.five_hour.as_ref())}{" / 7 days · "}{percent(plan.seven_day.as_ref())}</span>
                        }.into_any()).unwrap_or_else(||view!{<span>"Plan limit not reported"</span>}.into_any())}
                    </div>
                </For>
            </section>
            <section class="brain-usage-detail">
                <h3>"Members and subagents by day (UTC)"</h3>
                {move||snapshot.get().map(|s|{
                    let id=task_id();
                    let rows=s.buckets.into_iter().rev().filter(|b|b.task_id.as_deref()==Some(&id)).collect::<Vec<_>>();
                    let names=room.task.with(|task| task.as_ref().map(|task| task.members.iter().map(|member|(member.session_id.clone(),member.name.clone())).collect::<std::collections::HashMap<_,_>>()).unwrap_or_default());
                    view!{<div class="brain-usage-rows">{rows.is_empty().then_some("No tokens reported for this task yet.")}<For each=move||rows.clone().into_iter() key=|b|format!("{}:{}:{}:{:?}",b.day,provider_name(b.provider),b.session_id,b.child_id) let:bucket>
                        <p><strong>{bucket.day.clone()}</strong>{" · "}{provider_name(bucket.provider)}{" · member "}{bucket.member_id.as_ref().and_then(|id|names.get(id)).cloned().unwrap_or_else(||bucket.member_id.clone().unwrap_or_else(||bucket.session_id.clone()))}{bucket.child_id.clone().map(|id|format!(" · child {id}")).unwrap_or_default()}<br/><span>{tokens(bucket.counts)}</span></p>
                    </For></div>}
                })}
            </section>
            <section class="brain-usage-continue">
                <h3>"Continue with another provider"</h3>
                <p>"Starts a new task member and sends its first prompt. This spends a turn with that provider. If the task budget is stopped, confirm one more prompt first."</p>
                <button class="button" type="button" disabled=move||unavailable(UsageProvider::Claude) on:click=move |_|continue_with(Agent::Claude)>"Preview Claude prompt"</button>
                <button class="button" type="button" disabled=move||unavailable(UsageProvider::Codex) || !room.cockpit.has_codex() on:click=move |_|continue_with(Agent::Codex)>"Preview Codex prompt"</button>
            </section>
        </dialog>
    }
}
