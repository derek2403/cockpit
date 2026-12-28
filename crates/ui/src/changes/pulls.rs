//! GitHub CLI is optional, and only asked once the dialog opens. That never pushes or publishes
//! a branch.
use super::menu::Door;
use super::{Review, api, folder_on_screen, url, use_cockpit};
use crate::icons::{Glyph, Icon};
use leptos::{html, prelude::*};
use protocol::{CreatePullRequest, PullRequest};
use wasm_bindgen_futures::spawn_local;

#[component]
pub(super) fn PullRequests(review: Review, door: Door) -> impl IntoView {
    let cockpit = use_cockpit();
    let here = Memo::new(move |_| {
        let folder = folder_on_screen(cockpit)?;
        review.read(|c| {
            c.push.remote.as_ref()?;
            Some((folder, c.branch.clone()?, c.head.clone()?))
        })
    });
    let dialog = NodeRef::<html::Dialog>::new();
    // None at all while they are on their way, and none inside if GitHub CLI cannot tell.
    let available = RwSignal::new(None::<Option<Vec<PullRequest>>>);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(String::new());
    let title = RwSignal::new(String::new());
    let body = RwSignal::new(String::new());
    let base = RwSignal::new(String::new());
    let load = move |create: bool| {
        let Some(point) = here.get_untracked() else {
            return;
        };
        let (folder, branch, head) = point.clone();
        let path = url(&folder, "pull-request");
        let settings = cockpit.settings.get_value();
        let wanted = create.then(|| CreatePullRequest {
            branch,
            head,
            base: base.get_untracked(),
            title: title.get_untracked(),
            body: body.get_untracked(),
        });
        busy.set(true);
        error.set(String::new());
        spawn_local(async move {
            let current = || here.try_get_untracked().as_ref() == Some(&Some(point.clone()));
            if let Some(wanted) = wanted {
                let result = api::exchange::<bool>(
                    &settings,
                    "POST",
                    &path,
                    serde_json::to_string(&wanted).ok(),
                    60000,
                )
                .await;
                if !current() {
                    return;
                }
                if let Err(e) = result {
                    error.set(e.message());
                    busy.set(false);
                    return;
                }
                title.set(String::new());
                body.set(String::new());
                base.set(String::new());
            }
            let result = api::exchange(&settings, "GET", &path, None, 60000).await;
            if current() {
                busy.set(false);
                match result {
                    Ok(pulls) => available.set(Some(pulls)),
                    Err(e) => error.set(e.message()),
                }
            }
        });
    };
    let is_open = move || dialog.get_untracked().is_some_and(|dialog| dialog.open());
    Effect::new(move |_| {
        here.track();
        available.set(None);
        error.set(String::new());
        title.set(String::new());
        body.set(String::new());
        base.set(String::new());
        busy.set(false);
        if is_open() {
            load(false);
        }
    });
    let open = Callback::new(move |()| {
        if let Some(dialog) = dialog.get_untracked() {
            crate::dom::show_modal(&dialog);
            load(false);
        }
    });
    door.leads_to(move || here.with(Option::is_some), open);
    let pr = move || available.with(|v| v.as_ref()?.as_ref()?.first().cloned());
    let can_ask = move || available.with(|v| matches!(v, Some(Some(_))));
    let note = move || match available.get() {
        _ if !error.with(String::is_empty) => String::new(),
        None => "Looking\u{2026}".into(),
        Some(None) => {
            format!(
                "Pull requests need a repository on GitHub, and its gh tool installed and signed in on {}.",
                crate::host::current().name
            )
        }
        Some(Some(_)) => String::new(),
    };
    let disabled = move || busy.get() || !review.is_ready(cockpit);
    view! {
        <dialog class="dialog pull-dialog" node_ref=dialog aria-label="Pull request" on:keydown=|event| event.stop_propagation()>
            <div class="dialog-head">
                <h2>"Pull request"</h2>
                <div class="tree-actions">
                    <button type="button" class="icon-button" aria-label="Refresh" title="Refresh" disabled=disabled on:click=move |_| load(false)>
                        <Icon glyph=Glyph::Restart />
                    </button>
                    <button type="button" class="icon-button" aria-label="Close" title="Close" on:click=move |_| if let Some(dialog) = dialog.get_untracked() { dialog.close() }>
                        <Icon glyph=Glyph::Close />
                    </button>
                </div>
            </div>
            <div class="git-tools">
                {move || Some(note()).filter(|note| !note.is_empty()).map(|note| view! { <p class="changes-note" role="status">{note}</p> })}
                {move || pr().map(|pr| {
                    let state = if pr.draft && pr.state == "OPEN" { "draft".to_owned() } else { pr.state.to_lowercase() };
                    let has_checks = !pr.checks.is_empty();
                    view! {
                        <a href=pr.url target="_blank" rel="noopener noreferrer">{pr.title}</a>
                        <p class="changes-note">{format!("#{} \u{b7} {state}", pr.number)}{(!has_checks).then_some(" \u{b7} no checks reported")}</p>
                        {pr.checks.into_iter().map(|c| {
                            let result = c.conclusion.filter(|s| !s.is_empty()).unwrap_or(c.status).to_lowercase().replace('_', " ");
                            view! { <div>{c.name}" \u{b7} "{result}</div> }
                        }).collect_view()}
                    }
                })}
                <Show when=move || can_ask() && pr().is_none_or(|p| p.state != "OPEN")>
                    <input aria-label="Pull request title" placeholder="Title" bind:value=title />
                    <input aria-label="Base branch" placeholder="Base branch (optional)" bind:value=base />
                    <textarea aria-label="Pull request description" placeholder="Description" rows="3" bind:value=body></textarea>
                    <span class="changes-note">"Uses the branch on GitHub. Push your commits first."</span>
                    <button type="button" class="button is-primary" disabled=move || disabled() || title.with(|s| s.trim().is_empty()) on:click=move |_| load(true)>"Create pull request"</button>
                </Show>
                {move || Some(error.get()).filter(|error| !error.is_empty()).map(|error| view! { <p class="error-box" role="alert"><span>{error}</span></p> })}
            </div>
        </dialog>
    }
}
