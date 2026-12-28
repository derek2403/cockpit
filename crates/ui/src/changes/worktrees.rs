//! Worktrees live in a dialog so a branch and its confirmation fit even on a phone.
use super::menu::Door;
use super::{LONG_TIMEOUT_MS, Review, api, folder_on_screen, is_running, url, use_cockpit};
use crate::{
    agent::agent_name,
    icons::{Glyph, Icon},
};
use leptos::{html, prelude::*};
use protocol::{
    Agent, NewSession, Worktree, WorktreeAction as Action, WorktreeOverview, WorktreeRequest,
};
use wasm_bindgen_futures::spawn_local;

fn short(hash: &str) -> &str {
    hash.get(..7).unwrap_or(hash)
}

fn comparison(ahead: u64, behind: u64) -> String {
    match (ahead, behind) {
        (0, 0) => "Up to date".into(),
        (n, 0) => format!("{n} ahead"),
        (0, n) => format!("{n} behind"),
        (a, b) => format!("{a} ahead · {b} behind"),
    }
}

#[component]
fn TreeRow(
    tree: Worktree,
    busy: Signal<bool>,
    can_merge: Signal<bool>,
    choose: Callback<Action>,
) -> impl IntoView {
    let folder = tree.folder.clone();
    let cockpit = use_cockpit();
    let checkout = tree.folder.clone();
    let owners = move || {
        cockpit.brain.tasks.with(|list| {
            list.value
                .iter()
                .flatten()
                .flat_map(|t| {
                    let checkout = &checkout;
                    t.members
                        .iter()
                        .filter(move |m| m.folder.as_ref() == Some(checkout))
                        .map(move |m| format!("{} · {}", t.title, m.name))
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
    };
    let merge = tree.clone();
    let remove = tree.clone();
    let status = if !tree.clean {
        "Uncommitted changes"
    } else if tree.ignored {
        "Contains ignored files"
    } else {
        "Clean"
    };
    view! {
        <li class="worktree-row">
            <div class="tree-info">
                <strong>{tree.branch}</strong>
                <span>{owners}</span>
                <span>{agent_name(tree.agent)}" · "{comparison(tree.ahead,tree.behind)}" · "{status}</span>
            </div>
            <div class="tree-actions">
                <button class="button" disabled=busy on:click=move |_| choose.run(Action::Open{folder:folder.clone()})>"Open chat"</button>
                <button class="button" disabled=move || busy.get() || !can_merge.get() || !tree.clean || tree.ahead==0
                    on:click=move |_| choose.run(Action::Merge{tree:merge.clone()})>"Merge…"</button>
                <button class="button is-quiet" disabled=move || busy.get() || !tree.clean || tree.ignored
                    on:click=move |_| choose.run(Action::Remove{tree:remove.clone()})>"Remove…"</button>
            </div>
            {(!tree.clean || tree.ignored).then(||view!{
                <p class="changes-note">{if tree.clean {"Move ignored files out before removing this checkout."}else{"Commit or move changes before merging or removing."}}</p>
            })}
        </li>
    }
}

#[component]
pub(super) fn Worktrees(review: Review, door: Door) -> impl IntoView {
    let cockpit = use_cockpit();
    let side = crate::panel::use_side();
    let dialog = NodeRef::<html::Dialog>::new();
    let here = Memo::new(move |_| {
        let folder = folder_on_screen(cockpit)?;
        review.read(|c| Some((folder, c.branch.clone(), c.head.clone()?)))
    });
    let current = move || {
        here.get()
            .and_then(|(_, branch, _)| branch)
            .unwrap_or_else(|| "Detached HEAD".into())
    };
    let attached = move || {
        here.with(|point| {
            point
                .as_ref()
                .is_some_and(|(_, branch, _)| branch.is_some())
        })
    };
    let changes = move || review.count() > 0;
    let can_merge = Signal::derive(move || {
        !changes() && !is_running(cockpit) && review.read(|c| c.blocked.is_none())
    });
    let data = RwSignal::new(None::<WorktreeOverview>);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(String::new());
    let notice = RwSignal::new(String::new());
    let confirm = RwSignal::new(None::<Action>);
    let creating = RwSignal::new(false);
    let name = RwSignal::new(String::new());
    let agent = RwSignal::new(cockpit.last_agent());
    let request = StoredValue::new(0_u64);
    let disabled = move || busy.get() || !review.is_ready(cockpit);
    let row_busy = Signal::derive(move || disabled() || !attached());
    let close = move || {
        if let Some(d) = dialog.get_untracked() {
            d.close();
        }
    };
    let reset = move || {
        confirm.set(None);
        creating.set(false);
        error.set(String::new());
        notice.set(String::new());
        name.set(String::new());
    };
    let run = move |action: Option<Action>| {
        let Some(point) = here.get_untracked() else {
            return;
        };
        let (folder, branch, head) = point.clone();
        let path = url(&folder, "worktrees");
        let settings = cockpit.settings.get_value();
        let before = cockpit.route.get_untracked();
        request.update_value(|n| *n += 1);
        let id = request.get_value();
        busy.set(true);
        error.set(String::new());
        spawn_local(async move {
            let valid = || {
                request.try_get_value() == Some(id)
                    && here.try_with_untracked(|value| value.as_ref() == Some(&point)) == Some(true)
            };
            if let Some(action) = action {
                let Some(branch) = branch else {
                    busy.try_set(false);
                    return;
                };
                let done = match &action {
                    Action::Merge { tree } => format!("Merged {} into {branch}.", tree.branch),
                    Action::Remove { tree } => {
                        format!("Removed checkout. Kept branch {}.", tree.branch)
                    }
                    _ => String::new(),
                };
                let wanted = WorktreeRequest {
                    branch,
                    head,
                    action,
                };
                let result = api::exchange::<Option<NewSession>>(
                    &settings,
                    "POST",
                    &path,
                    serde_json::to_string(&wanted).ok(),
                    LONG_TIMEOUT_MS,
                )
                .await;
                if !valid() {
                    return;
                }
                match result {
                    Ok(Some(chat)) => {
                        busy.set(false);
                        cockpit.refresh_folders();
                        close();
                        if cockpit.route.get_untracked() == before {
                            cockpit.sidebar_open.set(false);
                            cockpit.navigate(chat.folder, Some(chat.session_id), false);
                        }
                        return;
                    }
                    Ok(None) => {
                        confirm.set(None);
                        notice.set(done);
                        review.refresh(cockpit);
                        cockpit.refresh_folders();
                    }
                    Err(e) => {
                        busy.set(false);
                        error.set(e.message());
                        return;
                    }
                }
            }
            let result =
                api::exchange(&settings, "GET", &format!("{path}/overview"), None, 60000).await;
            if valid() {
                busy.set(false);
                match result {
                    Ok(list) => data.set(Some(list)),
                    Err(e) => error.set(e.message()),
                }
            }
        })
    };
    // A merge changes HEAD. Keep the dialog open, refresh the comparison and
    // invalidate any confirmation or late response tied to the previous commit.
    Effect::new(move |before: Option<Option<String>>| {
        let folder = here.get().map(|(folder, _, _)| folder);
        if before.is_some_and(|old| old != folder) {
            close();
        } else if dialog.get_untracked().is_some_and(|d| d.open()) {
            confirm.set(None);
            data.set(None);
            run(None);
        }
        folder
    });
    let open = Callback::new(move |()| {
        reset();
        data.set(None);
        agent.set(untrack(|| side.agent()).unwrap_or_else(|| cockpit.last_agent()));
        if let Some(d) = dialog.get_untracked() {
            crate::dom::show_modal(&d);
            run(None)
        }
    });
    door.leads_to(move || here.with(Option::is_some) && !disabled(), open);
    let choose = Callback::new(move |action: Action| {
        if untrack(disabled) {
            return;
        }
        reset();
        match action {
            Action::Open { .. } => run(Some(action)),
            _ => confirm.set(Some(action)),
        }
    });
    let create = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        let name = name.get_untracked().trim().to_string();
        if !name.is_empty() && !untrack(disabled) {
            run(Some(Action::Create {
                name,
                agent: agent.get_untracked(),
            }));
        }
    };
    let listing = move || !creating.get() && confirm.with(Option::is_none);
    view! {
        <dialog class="dialog worktree-dialog" node_ref=dialog aria-label="Worktrees"
            on:close=move |_| {request.update_value(|n|*n+=1);busy.set(false);reset();data.set(None)}>
            <div class="dialog-head">
                <h2>"Worktrees"</h2>
                <div class="tree-actions">
                    <Show when=listing>
                        <button class="icon-button" title="Refresh worktrees" aria-label="Refresh worktrees" disabled=disabled
                            on:click=move |_| {reset();review.refresh(cockpit);run(None)}><Icon glyph=Glyph::Restart /></button>
                    </Show>
                    <button class="icon-button" title="Close" aria-label="Close worktrees" on:click=move |_|close()><Icon glyph=Glyph::Close /></button>
                </div>
            </div>
            <div class="tree-current">
                <Icon glyph=Glyph::Branch />
                <div class="tree-info">
                    <strong>{current}</strong>
                    <span>"Current checkout · "{move ||here.with(|v|v.as_ref().map(|(_,_,head)|short(head).to_owned()))}</span>
                </div>
                <Show when=move || listing() && attached()>
                    <button class="button is-primary" disabled=disabled on:click=move |_|{reset();creating.set(true)}>
                        <Icon glyph=Glyph::Plus />"New worktree"
                    </button>
                </Show>
            </div>
            <div class="tree-body">
                <Show when=move || !error.with(String::is_empty)>
                    <div class="error-box" role="alert">{move ||error.get()}</div>
                </Show>
                <Show when=move || !notice.with(String::is_empty)>
                    <p class="changes-done" role="status"><Icon glyph=Glyph::Check />{move ||notice.get()}</p>
                </Show>
                <Show when=move || busy.get()><p class="changes-note" role="status">"Updating worktrees…"</p></Show>
                <Show when=listing>
                    <Show when=move || !attached()><p class="changes-note">"Switch to a branch to create or manage worktrees."</p></Show>
                    <Show when=move || !can_merge.get() && data.with(|d|d.as_ref().is_some_and(|d|!d.managed.is_empty()))>
                        <p class="changes-note">"Finish running chats and commit changes in the current checkout before merging."</p>
                    </Show>
                    {move ||data.get().map(|page|{
                        let empty=page.managed.is_empty() && page.other.is_empty();
                        let other=!page.other.is_empty();
                        view!{
                            {empty.then(||view!{<p class="tree-empty">"No other worktrees. Create one to start a separate chat on a new branch."</p>})}
                            <ul>{page.managed.into_iter().map(|tree|view!{<TreeRow tree=tree busy=row_busy can_merge=can_merge choose=choose/>}).collect_view()}</ul>
                            {other.then(||view!{
                                <h3>"Other Git checkouts"</h3>
                                <ul>{page.other.into_iter().map(|checkout| {
                                    let kind=if checkout.primary{"Primary checkout"}else{"Linked checkout"};
                                    view!{
                                        <li class="worktree-row">
                                            <div class="tree-info">
                                                <strong>{checkout.branch.unwrap_or_else(||"Detached HEAD".into())}</strong>
                                                <span>{kind}" · "{short(&checkout.head).to_owned()}</span>
                                            </div>
                                            {checkout.folder.map(|folder|view!{
                                                <button class="button" on:click=move |_|{close();cockpit.open_folder(folder.clone())}>"Open folder"</button>
                                            })}
                                        </li>
                                    }
                                }).collect_view()}</ul>
                            })}
                        }
                    })}
                </Show>
                <Show when=move ||creating.get()>
                    <form on:submit=create class="tree-create">
                        <label>"New branch"<input aria-label="New branch" placeholder="feature/search" autocapitalize="none" autocomplete="off" spellcheck="false" bind:value=name /></label>
                        <Show when=move ||cockpit.has_codex()>
                            <label>"Agent"<select prop:value=move ||if agent.get()==Agent::Codex{"codex"}else{"claude"}
                                on:change=move |ev|agent.set(if event_target_value(&ev)=="codex"{Agent::Codex}else{Agent::Claude})>
                                <option value="claude">"Claude"</option><option value="codex">"Codex"</option>
                            </select></label>
                        </Show>
                        <p class="changes-note">"Starts at the last commit on "{current}". Uncommitted changes stay here."</p>
                        <div class="tree-actions">
                            <button type="button" class="button" disabled=busy on:click=move |_|reset()>"Cancel"</button>
                            <button type="submit" class="button is-primary" disabled=move ||disabled() || name.with(|s|s.trim().is_empty())>"Start chat"</button>
                        </div>
                    </form>
                </Show>
                {move ||confirm.get().map(|action|{
                    let (question,note,label)=match &action {
                        Action::Merge{tree}=>(format!("Merge {} into {}?", tree.branch,current()),"The checkout will stay open.","Merge"),
                        Action::Remove{tree}=>(format!("Remove the checkout for {}?",tree.branch),"The branch and its commits will be kept.","Remove"),
                        _=>unreachable!()
                    };
                    view!{
                        <div class="tree-confirm">
                            <strong>{question}</strong><p class="changes-note">{note}</p>
                            <div class="tree-actions">
                                <button class="button" disabled=busy on:click=move |_|reset()>"Cancel"</button>
                                <button class="button is-primary" class:is-remove=label=="Remove" disabled=disabled
                                    on:click=move |_|run(Some(action.clone()))>{label}</button>
                            </div>
                        </div>
                    }
                })}
            </div>
        </dialog>
    }
}

#[test]
fn relative_to_current_branch() {
    assert_eq!(comparison(0, 0), "Up to date");
    assert_eq!(comparison(0, 1), "1 behind");
    assert_eq!(comparison(2, 0), "2 ahead");
    assert_eq!(comparison(3, 4), "3 ahead · 4 behind");
}
