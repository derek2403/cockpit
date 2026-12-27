//! A checkout and chat for each parallel branch. Merge and Remove always need confirmation.
use super::{LONG_TIMEOUT_MS, Review, api, folder_on_screen, url, use_cockpit};
use leptos::prelude::*;
use protocol::{Agent, NewSession, Worktree, WorktreeAction as Action, WorktreeRequest};
use wasm_bindgen_futures::spawn_local;

#[component]
pub(super) fn Worktrees(review: Review) -> impl IntoView {
    let cockpit = use_cockpit();
    let here = Memo::new(move |_| {
        let folder = folder_on_screen(cockpit)?;
        review.read(|c| Some((folder, c.branch.clone()?, c.head.clone()?)))
    });
    let trees = RwSignal::new(Vec::<Worktree>::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(String::new());
    let confirm = RwSignal::new(None::<Action>);
    let more = RwSignal::new(false);
    let creating = RwSignal::new(false);
    let name = RwSignal::new(String::new());
    let agent = RwSignal::new(cockpit.last_agent());
    let current = move || here.get().map(|(_, branch, _)| branch).unwrap_or_default();
    let disabled = move || busy.get() || !review.is_ready(cockpit);
    let run = move |action: Option<Action>| {
        let Some((folder, branch, head)) = here.get_untracked() else {
            return;
        };
        let path = url(&folder, "worktrees");
        let settings = cockpit.settings.get_value();
        let before = cockpit.route.get_untracked();
        busy.set(true);
        error.set(String::new());
        confirm.set(None);
        spawn_local(async move {
            if let Some(action) = action {
                let wanted = WorktreeRequest {
                    branch: branch.clone(),
                    head: head.clone(),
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
                if here.try_get_untracked().flatten()
                    != Some((folder.clone(), branch.clone(), head.clone()))
                {
                    return;
                }
                busy.set(false);
                match result {
                    Ok(Some(chat)) => {
                        cockpit.refresh_folders();
                        if cockpit.route.get_untracked() == before {
                            cockpit.sidebar_open.set(false);
                            cockpit.navigate(chat.folder, Some(chat.session_id), false);
                        }
                        return;
                    }
                    Ok(None) => {
                        review.refresh(cockpit);
                        cockpit.refresh_folders();
                    }
                    Err(e) => {
                        error.set(e.message());
                        return;
                    }
                }
            }
            let result = api::exchange(&settings, "GET", &path, None, 60000).await;
            if here.try_get_untracked().flatten() == Some((folder, branch, head)) {
                busy.set(false);
                match result {
                    Ok(list) => trees.set(list),
                    Err(e) => error.set(e.message()),
                }
            }
        })
    };
    Effect::new(move |_| {
        here.track();
        more.set(false);
        busy.set(false);
        trees.set(vec![]);
        confirm.set(None);
        creating.set(false);
        name.set(String::new());
    });
    let open = move |_| {
        more.update(|v| *v = !*v);
        if more.get_untracked() {
            run(None)
        }
    };
    let ask = move |action| {
        creating.set(false);
        confirm.set(Some(action));
    };
    let create = move |_| {
        run(Some(Action::Create {
            name: name.get_untracked().trim().into(),
            agent: agent.get_untracked(),
        }))
    };
    view! {
        <Show when=move || here.with(Option::is_some)>
            <section class="git-tools" aria-label="Worktrees">
                <div class="git-actions">
                    <button type="button" class="button" on:click=open disabled=disabled aria-expanded=move || more.get().to_string()>"Worktrees"</button>
                    <Show when=move || more.get()>
                        <button type="button" class="button" on:click=move |_| run(None) disabled=disabled>"Refresh"</button>
                    </Show>
                </div>
                <Show when=move || more.get()>
                    <div class="tree-branch"><strong>{current}</strong><span class="changes-note">"Current checkout"</span></div>
                    {move || trees.get().into_iter().map(|tree|{
                        let status=if tree.clean {"Clean"}else{"Uncommitted changes"};
                        let commits=format!("{} · {} commit{}",status,tree.ahead,if tree.ahead==1{""}else{"s"});
                        let folder=tree.folder.clone();
                        let merge=tree.clone();
                        let remove=tree.clone();
                        view! {
                            <div class="tree-branch"><code>{tree.branch}</code><span class="changes-note">{commits}</span></div>
                            <div class="git-actions">
                                <button type="button" class="button" disabled=disabled on:click=move |_| run(Some(Action::Open{folder:folder.clone()}))>"Open chat"</button>
                                <button type="button" class="button" disabled=move || disabled() || !tree.clean || tree.ahead==0 on:click=move |_| ask(Action::Merge{tree:merge.clone()})>"Merge…"</button>
                                <button type="button" class="button" disabled=move || disabled() || !tree.clean on:click=move |_| ask(Action::Remove{tree:remove.clone()})>"Remove…"</button>
                            </div>
                        }
                    }).collect_view()}
                    {move || confirm.get().map(|action|{
                        let (question,label)=match action {
                            Action::Merge{tree}=>(format!("Merge {} into {}? The worktree will stay open.",tree.branch,current()),"Merge"),
                            Action::Remove{tree}=>(format!("Remove the checkout for {}? Its branch and commits will be kept.",tree.branch),"Remove"),
                            _=>unreachable!(),
                        };
                        view!{
                            <p>{question}</p>
                            <div class="git-actions">
                                <button type="button" class="button" on:click=move |_| confirm.set(None)>"Cancel"</button>
                                <button type="button" class="button is-primary" disabled=disabled on:click=move |_| run(confirm.get_untracked())>{label}</button>
                            </div>
                        }
                    })}
                    <div class="tree-branch">
                        <span class="changes-note">"Start from "{current}</span>
                        <button type="button" class="button is-primary" disabled=disabled on:click=move |_| {
                            confirm.set(None);
                            creating.update(|v| *v = !*v)
                        }>{move || if creating.get() {"Cancel"} else {"New worktree…"}}</button>
                    </div>
                    <Show when=move || creating.get()>
                        <input placeholder="New branch" aria-label="New branch" bind:value=name />
                        <div class="git-actions">
                            <Show when=move || cockpit.has_codex()>
                                <select aria-label="Agent" on:change=move |ev| agent.set(if event_target_value(&ev)=="codex"{Agent::Codex}else{Agent::Claude})>
                                    <option value="claude" selected=move || agent.get()==Agent::Claude>"Claude"</option>
                                    <option value="codex" selected=move || agent.get()==Agent::Codex>"Codex"</option>
                                </select>
                            </Show>
                            <button type="button" class="button is-primary" disabled=move || disabled() || name.with(|s| s.trim().is_empty()) on:click=create>"Start chat"</button>
                        </div>
                    </Show>
                    <span role="status">{move || error.get()}</span>
                </Show>
            </section>
        </Show>
    }
}
