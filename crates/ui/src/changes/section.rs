//! A part of the page under a line that folds it up.

use leptos::prelude::*;

use super::Review;
use crate::dom::storage;
use crate::icons::{Glyph, Icon};

const KEY: &str = "cockpit.git-folded";

/// The parts that are folded up on this device.
pub fn remembered() -> Vec<String> {
    let stored = storage::get(KEY).unwrap_or_default();
    let ids = stored.split(',').filter(|id| !id.is_empty());
    ids.map(str::to_owned).collect()
}

#[component]
pub fn Section(
    review: Review,
    id: &'static str,
    title: &'static str,
    #[prop(into, optional)] count: Option<Signal<u32>>,
    /// The button at the end of the line.
    #[prop(into, optional)]
    action: ViewFn,
    children: ChildrenFn,
) -> impl IntoView {
    let folded = review.folded;
    let is_open = Memo::new(move |_| folded.with(|all| !all.iter().any(|one| one == id)));
    let toggle = move |_| {
        folded.update(|all| {
            let before = all.len();
            all.retain(|one| one != id);
            if all.len() == before {
                all.push(id.to_owned());
            }
        });
        storage::set(KEY, &folded.with_untracked(|all| all.join(",")));
    };
    view! {
        <section class=format!("git-section is-{id}") class:is-open=is_open aria-label=title>
            <div class="git-line">
                <h3>
                    <button type="button" aria-expanded=move || is_open.get().to_string() on:click=toggle>
                        <Icon glyph=Glyph::Chevron />
                        {title}
                    </button>
                </h3>
                {action.run()}
                {count.map(|count| view! { <span class="git-count">{count}</span> })}
            </div>
            <Show when=move || is_open.get()>{children()}</Show>
        </section>
    }
}
