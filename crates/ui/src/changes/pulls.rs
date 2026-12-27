//! GitHub CLI is optional. Opening the page never pushes or publishes a branch.
use super::{Review, api, folder_on_screen, url, use_cockpit};
use leptos::prelude::*;
use protocol::{CreatePullRequest, PullRequest};
use wasm_bindgen_futures::spawn_local;

#[component]
pub(super) fn PullRequests(review: Review) -> impl IntoView {
    let cockpit = use_cockpit();
    let here = Memo::new(move |_| {
        let folder = folder_on_screen(cockpit)?;
        review.read(|c| {
            c.push.remote.as_ref()?;
            Some((folder, c.branch.clone()?, c.head.clone()?))
        })
    });
    let available = RwSignal::new(None::<Vec<PullRequest>>);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(String::new());
    let more = RwSignal::new(false);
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
                    Ok(pulls) => available.set(pulls),
                    Err(e) => error.set(e.message()),
                }
            }
        });
    };
    Effect::new(move |_| {
        here.track();
        available.set(None);
        more.set(false);
        title.set(String::new());
        body.set(String::new());
        base.set(String::new());
        load(false)
    });
    let pr = move || available.with(|v| v.as_ref()?.first().cloned());
    let summary = move || {
        pr().map(|p| {
            format!(
                "#{} · {}",
                p.number,
                if p.draft && p.state == "OPEN" {
                    "draft".into()
                } else {
                    p.state.to_lowercase()
                }
            )
        })
        .unwrap_or_else(|| "New pull request…".into())
    };
    let disabled = move || busy.get() || !review.is_ready(cockpit);
    view! {
        <Show when=move || available.with(Option::is_some)>
            <section class="git-tools" aria-label="Pull request">
                <div class="git-actions">
                    <button type="button" class="button" aria-expanded=move || more.get().to_string() on:click=move |_| more.update(|v| *v = !*v)>{summary}</button>
                    <button type="button" class="button" disabled=disabled on:click=move |_| load(false)>"Refresh PR"</button>
                </div>
                <Show when=move || more.get()>
                    {move || pr().map(|pr| view! {
                        <a href=pr.url target="_blank" rel="noopener noreferrer">{pr.title}</a>
                        {if pr.checks.is_empty(){ "No checks reported." }else{ "" }}
                        {pr.checks.into_iter().map(|c| {
                            let result = c.conclusion.filter(|s| !s.is_empty()).unwrap_or(c.status).to_lowercase().replace('_'," ");
                            view! { <div>{c.name}" · "{result}</div> }
                        }).collect_view()}
                    })}
                    <Show when=move || pr().is_none_or(|p| p.state!="OPEN")>
                        <input aria-label="Pull request title" placeholder="Title" bind:value=title />
                        <input aria-label="Base branch" placeholder="Base branch (optional)" bind:value=base />
                        <textarea aria-label="Pull request description" placeholder="Description" rows="3" bind:value=body></textarea>
                        <span class="changes-note">"Uses the branch on GitHub. Push your commits first."</span>
                        <button type="button" class="button" disabled=move || disabled() || title.with(|s| s.trim().is_empty()) on:click=move |_| load(true)>"Create pull request"</button>
                    </Show>
                </Show>
                <span role="status">{move || error.get()}</span>
            </section>
        </Show>
    }
}
