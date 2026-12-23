//! Sections of the side panel that fold up to one line, which then says what is in them.

use leptos::html;
use leptos::prelude::*;

use crate::dom::storage;
use crate::icons::{Glyph, Icon};

const CLOSED_KEY: &str = "cockpit.panel-closed";

/// Which sections are closed on this device.
#[derive(Clone, Copy)]
pub struct Folds(RwSignal<Vec<String>>);

impl Folds {
    pub fn load() -> Self {
        let stored = storage::get(CLOSED_KEY).unwrap_or_default();
        Self(RwSignal::new(parse(&stored)))
    }

    fn is_open(self, id: &str) -> bool {
        self.0.with(|closed| closed.iter().all(|other| other != id))
    }

    pub fn set_open(self, id: &str, open: bool) {
        self.0.update(|closed| {
            closed.retain(|other| other != id);
            if !open {
                closed.push(id.to_owned());
            }
        });
        storage::set(CLOSED_KEY, &self.0.get_untracked().join(","));
    }
}

fn parse(stored: &str) -> Vec<String> {
    let ids = stored.split(',').filter(|id| !id.is_empty());
    ids.map(str::to_owned).collect()
}

#[component]
pub fn Fold(
    id: &'static str,
    title: &'static str,
    /// The content in a few words, shown while it is closed.
    #[prop(into)]
    value: Signal<String>,
    /// Shown in the same place while it is open.
    #[prop(into, optional)]
    note: Signal<String>,
    #[prop(optional)] node_ref: NodeRef<html::Section>,
    children: Children,
) -> impl IntoView {
    let folds = expect_context::<Folds>();
    let open = Memo::new(move |_| folds.is_open(id));
    let aside = move || if open.get() { note.get() } else { value.get() };
    let body = format!("fold-{id}");
    view! {
        <section class="group fold" class:is-closed=move || !open.get() aria-label=title node_ref=node_ref>
            <h3>
                <button
                    type="button"
                    class="fold-head"
                    aria-expanded=move || open.get().to_string()
                    aria-controls=body.clone()
                    on:click=move |_| folds.set_open(id, !open.get_untracked())
                >
                    <Icon glyph=Glyph::Chevron />
                    <span>{title}</span>
                    <span class="fold-value" title=aside>{aside}</span>
                </button>
            </h3>
            // Only hidden, so that it is as it was when it opens again.
            <div class="fold-body" id=body.clone() hidden=move || !open.get()>{children()}</div>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_sections() {
        assert!(parse("").is_empty());
        assert_eq!(parse("model,,limits"), ["model", "limits"]);
    }
}
