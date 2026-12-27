//! The branch that is checked out, and below it all others to switch to.

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{Branch, BranchRequest, Branches, Changes};
use wasm_bindgen_futures::spawn_local;

use super::{Doing, Review, folder_on_screen, is_running, url};
use crate::api::{self, REQUEST_TIMEOUT_MS};
use crate::format::age_words;
use crate::icons::{Glyph, Icon};
use crate::state::{Cockpit, Remote, use_cockpit};
use crate::tools::spelled_out;

/// What a branch may be called: git takes no spaces.
fn as_name(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join("-")
}

/// Those with these letters, and of the remote only those that are not here as well.
fn matching(list: &[Branch], text: &str) -> (Vec<Branch>, Vec<Branch>) {
    let needle = as_name(text).to_lowercase();
    let is_here = |name: &str| list.iter().any(|b| b.remote.is_none() && b.name == name);
    let found = list
        .iter()
        .filter(|b| b.name.to_lowercase().contains(&needle));
    let found = found.filter(|b| b.remote.is_none() || !is_here(&b.name));
    found.cloned().partition(|b| b.remote.is_none())
}

fn request(review: Review, name: String, remote: Option<String>) -> BranchRequest {
    BranchRequest {
        branch: untrack(|| review.read(|changes| changes.branch.clone())),
        name,
        remote,
    }
}

/// The branch, which opens the [`Chooser`], and how far it is from its upstream.
#[component]
pub fn BranchButton(
    review: Review,
    #[prop(into)] place: Signal<String>,
    is_open: RwSignal<bool>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let branch = Memo::new(move |_| review.read(|changes| changes.branch.clone()));
    // It was switched, here or elsewhere, or this is another folder.
    let folder = Memo::new(move |_| folder_on_screen(cockpit));
    Effect::new(move || {
        // Tracking alone would never compute them, and so never hear of anything.
        branch.with(|_| ());
        folder.with(|_| ());
        is_open.set(false);
    });
    let distance = Memo::new(move |_| {
        review.read(|changes| {
            let push = &changes.push;
            let there = push.upstream.clone()?;
            let part = |count: u32, sign: &str| match count {
                0 => String::new(),
                _ => format!("{sign}{count}"),
            };
            let words = [part(push.ahead, "\u{2191}"), part(push.behind, "\u{2193}")];
            let title = format!(
                "{} to push to {there}, {} to pull, as of the last fetch",
                push.ahead, push.behind
            );
            (push.ahead + push.behind > 0).then(|| (words.join(" ").trim().to_owned(), title))
        })
    });
    view! {
        <button
            type="button"
            class="branch-button"
            title=place
            aria-expanded=move || is_open.get().to_string()
            on:click=move |_| is_open.update(|open| *open = !*open)
        >
            <Icon glyph=Glyph::Branch />
            <span>{place}</span>
            <Icon glyph=Glyph::Chevron />
        </button>
        {move || distance.get().map(|(words, title)| view! {
            <span class="git-distance" role="img" title=title.clone() aria-label=title>{words}</span>
        })}
    }
}

/// The new commits of the upstream.
pub fn pull(review: Review, cockpit: Cockpit) {
    if !untrack(|| review.is_ready(cockpit)) {
        return;
    }
    let (there, before) =
        untrack(|| review.read(|changes| (changes.push.upstream.clone(), changes.head.clone())));
    let there = there.unwrap_or_else(|| "the remote".into());
    let wanted = request(review, String::new(), None);
    review.act(cockpit, Doing::Pull, wanted, move |_, changes: Changes| {
        let words = if changes.head == before {
            format!("Nothing new in {there}")
        } else {
            format!("Pulled from {there}")
        };
        (words, changes)
    });
}

pub fn fetch(review: Review, cockpit: Cockpit) {
    if !untrack(|| review.is_ready(cockpit)) {
        return;
    }
    let wanted = request(review, String::new(), None);
    review.act(cockpit, Doing::Fetch, wanted, |_, changes: Changes| {
        ("Fetched what the remote has".into(), changes)
    });
}

#[component]
pub fn Chooser(review: Review, is_open: RwSignal<bool>) -> impl IntoView {
    let cockpit = use_cockpit();
    let list = RwSignal::new(Remote::<Branches>::default());
    let text = RwSignal::new(String::new());
    let refs = Memo::new(move |_| review.read(|changes| changes.refs.clone()));
    Effect::new(move || {
        refs.with(|_| ());
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        spawn_local(async move {
            let settings = cockpit.settings.try_get_value().unwrap_or_default();
            let path = url(&folder, "branches");
            let result = api::exchange(&settings, "GET", &path, None, REQUEST_TIMEOUT_MS).await;
            // Gone, with this chooser.
            let _ = list.try_update(|list| match result {
                Ok(branches) => {
                    list.value = Some(branches);
                    list.error = None;
                }
                Err(failure) => {
                    cockpit.check(&failure);
                    list.error = Some(failure.message());
                }
            });
        });
    });
    let found = Memo::new(move |_| {
        list.with(|list| {
            let list = list.value.as_ref().map(|branches| &branches.list[..]);
            text.with(|text| matching(list.unwrap_or_default(), text))
        })
    });
    let current = Memo::new(move |_| review.read(|changes| changes.branch.clone()));
    let new_name = Memo::new(move |_| {
        let name = text.with(|text| as_name(text));
        let is_known = list.with(|list| {
            let mut list = list.value.iter().flat_map(|branches| &branches.list);
            list.any(|branch| branch.name == name)
        });
        (!name.is_empty() && !is_known).then_some(name)
    });
    let has_remote = Memo::new(move |_| review.read(|changes| changes.push.remote.is_some()));

    let switch = move |branch: &Branch| {
        if !untrack(|| review.is_ready(cockpit)) {
            return;
        }
        let wanted = request(review, branch.name.clone(), branch.remote.clone());
        let name = spelled_out(&branch.name);
        review.act(
            cockpit,
            Doing::Switch,
            wanted,
            move |_, changes: Changes| (format!("Switched to {name}"), changes),
        );
    };
    let create = move || {
        let Some(name) = new_name.get_untracked() else {
            return;
        };
        if !untrack(|| review.is_ready(cockpit)) {
            return;
        }
        let words = format!("Created {}", spelled_out(&name));
        let wanted = request(review, name, None);
        review.act(
            cockpit,
            Doing::Create,
            wanted,
            move |_, changes: Changes| (words, changes),
        );
    };
    let on_key = move |event: ev::KeyboardEvent| match event.key().as_str() {
        "Escape" => {
            event.prevent_default();
            event.stop_propagation();
            is_open.set(false);
        }
        // Only if there is no doubt about what is meant.
        "Enter" if !event.is_composing() => {
            event.prevent_default();
            let (here, there) = found.get_untracked();
            match (&here[..], &there[..]) {
                ([], []) => create(),
                ([one], []) | ([], [one])
                    if new_name.with_untracked(Option::is_none)
                        && !one.elsewhere
                        && current.get_untracked().as_ref() != Some(&one.name) =>
                {
                    switch(one);
                }
                _ => {}
            }
        }
        _ => {}
    };
    let field = NodeRef::<html::Input>::new();
    Effect::new(move || {
        if let Some(field) = field.get() {
            // iPadOS reads this when the field gets the focus.
            let _ = field.set_attribute("autocorrect", "off");
            let _ = field.focus();
        }
    });
    let row = move |branch: Branch| {
        let is_current = branch.remote.is_none() && current.get().as_ref() == Some(&branch.name);
        let name = spelled_out(&branch.name);
        let time = branch.time_ms;
        let (title, elsewhere) = (spelled_out(&branch.subject), branch.elsewhere);
        view! {
            <li>
                <button
                    type="button"
                    title=title
                    aria-current=is_current.then_some("true")
                    disabled=move || is_current || elsewhere || !review.is_ready(cockpit)
                    on:click=move |_| switch(&branch)
                >
                    <span class="branch-mark">{is_current.then(|| view! { <Icon glyph=Glyph::Check /> })}</span>
                    <span class="branch-name">{name}</span>
                    <span class="muted">
                        {move || if elsewhere { "in another folder".to_owned() } else { age_words(cockpit.now.get(), time) }}
                    </span>
                </button>
            </li>
        }
    };
    view! {
        <section class="branches" aria-label="Branches">
            <div class="filter">
                <Icon glyph=Glyph::Search />
                <input
                    node_ref=field
                    type="text"
                    placeholder="Find or create a branch"
                    aria-label="Find or create a branch"
                    autocomplete="off"
                    autocapitalize="off"
                    spellcheck="false"
                    prop:value=text
                    on:input=move |event| text.set(event_target_value(&event))
                    on:keydown=on_key
                />
            </div>
            <Show when=move || is_running(cockpit)>
                <p class="changes-warning"><Icon glyph=Glyph::Alert />"Claude is at work in this folder, and switching changes the files under it."</p>
            </Show>
            <div class="branch-list">
                {move || list.with(|list| list.error.clone()).map(|error| view! { <p class="error-box" role="alert"><span>{error}</span></p> })}
                {move || new_name.get().map(|name| view! {
                    <button type="button" class="branch-new" disabled=move || !review.is_ready(cockpit) on:click=move |_| create()>
                        <Icon glyph=Glyph::Plus />
                        <span class="branch-name">"Create "<b>{spelled_out(&name)}</b></span>
                    </button>
                })}
                <ul>{move || found.get().0.into_iter().map(row).collect_view()}</ul>
                <Show when=move || has_remote.get()>
                    <div class="branch-group">
                        <h3>"Only on the remote"</h3>
                        <button
                            type="button"
                            class="icon-button"
                            aria-label="Look for new branches"
                            title="Look for new branches"
                            disabled=move || !review.is_ready(cockpit)
                            on:click=move |_| fetch(review, cockpit)
                        >
                            <Icon glyph=Glyph::Restart />
                        </button>
                    </div>
                    <ul>{move || found.get().1.into_iter().map(row).collect_view()}</ul>
                </Show>
            </div>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds() {
        let of = |name: &str, remote: Option<&str>| Branch {
            name: name.into(),
            remote: remote.map(str::to_owned),
            time_ms: 0,
            subject: String::new(),
            elsewhere: false,
        };
        let list = [
            of("main", None),
            of("Fix/login", None),
            of("main", Some("origin")),
            of("fix/logo", Some("origin")),
        ];
        let names = |text: &str| {
            let names = |list: Vec<Branch>| list.into_iter().map(|b| b.name).collect::<Vec<_>>();
            let (here, there) = matching(&list, text);
            (names(here), names(there)).to_owned()
        };
        assert_eq!(names("").0, ["main", "Fix/login"]);
        assert_eq!(names("").1, ["fix/logo"]);
        assert_eq!(names(" fix/LOG ").0, ["Fix/login"]);
        assert_eq!(as_name("  new  login page "), "new-login-page");
    }
}
