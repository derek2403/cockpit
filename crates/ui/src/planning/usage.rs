use super::Room;
use crate::{
    agent::AgentMark,
    icons::{Glyph, Icon},
};
use leptos::{html, prelude::*};
use protocol::{
    Agent, BrainAction, RunOptions, TaskBudget, UsageAction, UsageLedgerSnapshot, UsageProvider,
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
                crate::dom::show_modal(&dialog);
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
                error.set(Some(
                    "Fill in both, with the warning below the stop. Clear both for no limit."
                        .into(),
                ));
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

    // The Mac may know the limits of Claude before a task has used any.
    let limits = move |provider| {
        let plan = snapshot.with(|s| {
            let rows = &s.as_ref()?.plan_usage;
            rows.iter().find(|u| u.provider == Some(provider)).cloned()
        });
        let reported = plan.map(|plan| (plan.five_hour, plan.seven_day));
        let known = match provider {
            UsageProvider::Claude => room.cockpit.usage.get(),
            UsageProvider::Codex => room.cockpit.codex_usage.get(),
        };
        let (five, seven) = reported.unwrap_or_default();
        [
            ("5 hours", five.or(known.five_hour)),
            ("Week", seven.or(known.seven_day)),
        ]
    };
    let enabled = move |provider| {
        snapshot.with(|s| {
            s.as_ref()
                .and_then(|s| s.plan_usage.iter().find(|u| u.provider == Some(provider)))
                .is_none_or(|u| u.enabled)
        })
    };
    let total =
        move || snapshot.with(|s| s.as_ref().map_or(0, |s| task_total(s, &task_id()).total()));
    let budget =
        Memo::new(move |_| snapshot.with(|s| s.as_ref()?.task_budgets.get(&task_id()).copied()));

    view! {
        <button type="button" class="button brain-usage-open" title="What this task has used, and its limits" on:click=move |_|{opened.set(true);load();}>
            "Usage"
        </button>
        <dialog class="dialog brain-dialog brain-usage" aria-labelledby="brain-usage-title" node_ref=dialog on:close=move |_|opened.set(false)>
            <div class="dialog-head">
                <h2 id="brain-usage-title">"Usage"</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_|opened.set(false)><Icon glyph=Glyph::Close/></button>
            </div>
            <div class="brain-fields">
            {move || error.get().map(|e|view!{<p role="alert" class="error-box">{e}</p>})}
            <section aria-label="Plan limits">
                {[UsageProvider::Claude,UsageProvider::Codex].into_iter().filter(|p|*p==UsageProvider::Claude||room.cockpit.has_codex()).map(|provider|view!{
                    <div class="usage-provider">
                        <button type="button" class="switch-row" role="switch" aria-checked=move||enabled(provider).to_string() disabled=busy
                            on:click=move |_|apply(UsageAction::SetProviderEnabled{provider,enabled:!untrack(||enabled(provider))})>
                            <span class="switch-text"><b>{provider_name(provider)}</b>
                                <span>{move||if enabled(provider){"On, in all chats"}else{"Off: takes no new prompts, in any chat"}}</span>
                            </span>
                            <span class="switch"></span>
                        </button>
                        {move||limits(provider).into_iter().map(|(name,window)|view!{
                            <div class="usage-window">
                                <span>{name}</span>
                                <i><i style:width=format!("{:.0}%",window.as_ref().map_or(0.0,|w|w.used_percent.clamp(0.0,100.0)))></i></i>
                                <span>{window.map_or_else(||"No data".into(),|w|format!("{:.0}%",w.used_percent))}</span>
                            </div>
                        }).collect_view()}
                    </div>
                }).collect_view()}
            </section>
            <section class="brain-usage-detail">
                <h3>"This task"<span>{move||format!("{} tokens",crate::format::tokens(total()))}</span></h3>
                {move||snapshot.get().map(|s|{
                    let id=task_id();
                    let names=room.task.with(|task| task.as_ref().map(|task| task.members.iter().map(|member|(member.session_id.clone(),member.name.clone())).collect::<std::collections::HashMap<_,_>>()).unwrap_or_default());
                    let rows=s.buckets.into_iter().rev().filter(|b|b.task_id.as_deref()==Some(&id)).map(|bucket|{
                        let member=bucket.member_id.as_ref().and_then(|id|names.get(id)).cloned().unwrap_or_else(||"Removed cluster".into());
                        view!{
                            <p title=tokens(bucket.counts)>
                                <span>{bucket.day}</span>
                                <b>{member}{bucket.child_id.is_some().then_some(" · subagent")}</b>
                                <span>{crate::format::tokens(bucket.counts.total())}</span>
                            </p>
                        }
                    }).collect_view();
                    view!{<div class="brain-usage-rows">{rows}</div>}
                })}
            </section>
            <section class="brain-usage-budget">
                <h3>"Token limit for this task"</h3>
                <p class="muted">{move||match budget.get(){
                    None=>"None set. With one, cockpit warns you first and then stops new prompts.",
                    Some(_) if confirmed.get()=>"One more prompt is allowed.",
                    Some(b) if total()>=b.stop_at=>"Reached. New prompts wait until you allow one.",
                    Some(b) if total()>=b.warn_at=>"Close to the limit.",
                    Some(_)=>"On. Cockpit warns you first and then stops new prompts.",
                }}</p>
                <Show when=move||budget.get().is_some_and(|b|total()>=b.stop_at) && !confirmed.get()>
                    <button type="button" class="button" disabled=busy on:click=move |_|apply(UsageAction::ConfirmNextPrompt{task_id:task_id()})>"Allow one more prompt"</button>
                </Show>
                <div class="usage-limits">
                    <label>"Warn at"<input type="number" inputmode="numeric" placeholder="e.g. 500000" disabled=busy min="0" step="1000" prop:value=warn on:input=move|ev|warn.set(event_target_value(&ev)) /></label>
                    <label>"Stop at"<input type="number" inputmode="numeric" placeholder="e.g. 1000000" disabled=busy min="1" step="1000" prop:value=stop on:input=move|ev|stop.set(event_target_value(&ev)) /></label>
                    <button class="button" type="button" disabled=busy on:click=save_budget>"Save"</button>
                </div>
            </section>
            <Show when=move||room.cockpit.has_codex()>
                <section class="brain-usage-continue">
                    <h3>"Out of usage?"</h3>
                    <p class="muted">"Hand the task to a new cluster of the other agent. It reads the memory and goes on."</p>
                    <div>
                        <button class="button" type="button" disabled=move||unavailable(UsageProvider::Claude) on:click=move |_|continue_with(Agent::Claude)><AgentMark agent=Agent::Claude/>"Continue with Claude"</button>
                        <button class="button" type="button" disabled=move||unavailable(UsageProvider::Codex) on:click=move |_|continue_with(Agent::Codex)><AgentMark agent=Agent::Codex/>"Continue with Codex"</button>
                    </div>
                </section>
            </Show>
            </div>
        </dialog>
    }
}
