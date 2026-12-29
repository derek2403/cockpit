//! Start a fresh chat without switching the files under another chat or Brain card.
use super::*;
use crate::{api, route::encode, settings::Settings};
use protocol::{Branches, Changes, NewSession, WorktreeAction, WorktreeOverview, WorktreeRequest};

#[derive(Clone)]
enum Target {
    Folder(String),
    Branch(String, Option<String>),
    New,
    Unavailable,
}

struct Choices {
    branch: String,
    head: String,
    rows: Vec<(String, Target)>,
}

async fn choices(settings: &Settings, path: &str) -> Result<Option<Choices>, api::Failure> {
    let changes: Changes = api::exchange(settings, "GET", path, None, 60000).await?;
    let (Some(branch), Some(head)) = (changes.branch, changes.head) else {
        return Ok(None);
    };
    let branches: Branches =
        api::exchange(settings, "GET", &format!("{path}/branches"), None, 60000).await?;
    let others: WorktreeOverview = api::exchange(
        settings,
        "GET",
        &format!("{path}/worktrees/overview"),
        None,
        60000,
    )
    .await?;
    let mut rows = vec![("New branch…".to_owned(), Target::New)];
    for b in &branches.list {
        let name = &b.name;
        let local = branches
            .list
            .iter()
            .any(|item| item.remote.is_none() && item.name == *name);
        if *name == branch || (local && b.remote.is_some()) {
            continue;
        }
        if b.elsewhere {
            let folder = others
                .managed
                .iter()
                .find(|w| w.branch == *name)
                .map(|w| &w.folder)
                .or_else(|| {
                    others
                        .other
                        .iter()
                        .find(|w| w.branch.as_ref() == Some(name))
                        .and_then(|w| w.folder.as_ref())
                });
            rows.push(match folder {
                Some(f) => (format!("{name} · {f}"), Target::Folder(f.clone())),
                None => (format!("{name} · open folder first"), Target::Unavailable),
            });
        } else {
            let label = b
                .remote
                .as_ref()
                .map_or_else(|| name.clone(), |remote| format!("{remote}/{name}"));
            rows.push((label, Target::Branch(name.clone(), b.remote.clone())));
        }
    }
    Ok(Some(Choices { branch, head, rows }))
}

#[component]
pub(super) fn NewChat(folder: String, open: RwSignal<bool>) -> impl IntoView {
    let cockpit = use_cockpit();
    let path = StoredValue::new(format!("/api/folders/{}/changes", encode(&folder)));
    let list = RwSignal::new(None::<Choices>);
    let chosen = RwSignal::new(0_usize);
    let name = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(String::new());
    let settings = cockpit.settings.get_value();
    spawn_local(async move {
        let Some(url) = path.try_get_value() else {
            return;
        };
        match choices(&settings, &url).await {
            Ok(data) => {
                list.try_set(data);
            }
            Err(api::Failure::NotFound) => {}
            Err(e) => {
                error.try_set(e.message());
            }
        }
    });
    let pick = move || {
        list.with(|l| {
            let choices = l.as_ref()?;
            let (_, target) = choices.rows.get(chosen.get().checked_sub(1)?)?;
            Some((target.clone(), choices.branch.clone(), choices.head.clone()))
        })
    };
    let start = move |agent| {
        if busy.get_untracked() {
            return;
        }
        let Some((target, branch, head)) = untrack(pick) else {
            open.set(false);
            cockpit.new_chat(agent);
            return;
        };
        let action = match target {
            Target::Folder(folder) => {
                open.set(false);
                spawn_local(cockpit.create_session(folder, false, agent));
                return;
            }
            Target::Branch(name, remote) => WorktreeAction::Checkout {
                name,
                remote,
                agent,
            },
            Target::New => WorktreeAction::Create {
                name: name.get_untracked().trim().into(),
                agent,
            },
            Target::Unavailable => return,
        };
        let request = WorktreeRequest {
            branch,
            head,
            action,
        };
        let url = format!("{}/worktrees", path.get_value());
        let settings = cockpit.settings.get_value();
        let route = cockpit.route.get_untracked();
        busy.set(true);
        error.set(String::new());
        spawn_local(async move {
            let result = api::exchange::<NewSession>(
                &settings,
                "POST",
                &url,
                serde_json::to_string(&request).ok(),
                330000,
            )
            .await;
            cockpit.refresh_folders();
            if busy.try_set(false).is_some() || cockpit.route.try_get_untracked() != Some(route) {
                return;
            }
            match result {
                Ok(chat) => {
                    open.set(false);
                    cockpit.navigate(chat.folder, Some(chat.session_id), false);
                }
                Err(e) => error.set(e.message()),
            }
        });
    };
    let last = cockpit.last_agent();
    let agents = [Agent::Claude, Agent::Codex]
        .into_iter()
        .filter(|a| *a == Agent::Claude || cockpit.has_codex());
    let buttons = agents.map(|agent| view! {
        <li class="session-row">
            <button type="button" class="session" aria-current=(last == agent).then_some("true")
                disabled=move || busy.get() || (chosen.get() == 1 && name.with(|s| s.trim().is_empty()))
                on:click=move |_| start(agent)>
                <span class="session-title"><AgentMark agent=agent />"New chat with " {agent_name(agent)}</span>
                {(last == agent).then(|| view! { <span class="session-meta">"Last choice"</span> })}
            </button>
        </li>
    }).collect_view();
    view! {
        {move || list.with(|l| l.as_ref().map(|l| view! {
            <div class="chat-checkout" on:keydown=move |e| e.stop_propagation()>
                <label>"Branch"
                    <select disabled=busy on:change=move |e| {
                        error.set(String::new());
                        chosen.set(event_target_value(&e).parse().unwrap_or_default())
                    }>
                        <option value="0">{l.branch.clone()}" · current"</option>
                        {l.rows.iter().enumerate().map(|(i,(label,target))| view!{
                            <option value=(i+1).to_string() disabled=matches!(target,Target::Unavailable)>{label.clone()}</option>
                        }).collect_view()}
                    </select>
                </label>
                <Show when=move || chosen.get()==1>
                    <input aria-label="New branch" placeholder="feature/search" autocapitalize="none" spellcheck="false" disabled=busy bind:value=name />
                </Show>
                <Show when=move || matches!(pick(),Some((Target::Branch(..) | Target::New,..)))>
                    <span>"Opens a separate checkout. Uncommitted edits stay here."</span>
                </Show>
            </div>
        }))}
        <Show when=move || busy.get()><p class="picker-note" role="status">"Preparing checkout…"</p></Show>
        <Show when=move || !error.with(String::is_empty)><p class="picker-note" role="alert">{error}</p></Show>
        <ul>{buttons}</ul>
    }
}
