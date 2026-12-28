//! What is needed now and then, behind one button.

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::HtmlElement;

use crate::icons::{Glyph, Icon};
use crate::state::use_cockpit;

pub struct Choice {
    pub name: String,
    pub is_possible: bool,
    pub act: Callback<()>,
}

/// A dialog that is elsewhere on the page, for a line of the menu to open.
#[derive(Clone, Copy, Default)]
pub struct Door {
    pub is_possible: RwSignal<bool>,
    open: RwSignal<Option<Callback<()>>>,
}

impl Door {
    /// Says how the dialog opens, and when it can.
    pub fn leads_to(
        self,
        is_possible: impl Fn() -> bool + Send + Sync + 'static,
        open: Callback<()>,
    ) {
        self.open.set(Some(open));
        let is_possible = Memo::new(move |_| is_possible());
        Effect::new(move || self.is_possible.set(is_possible.get()));
        on_cleanup(move || {
            self.is_possible.try_set(false);
        });
    }

    pub fn show(self) {
        if self.is_possible.get_untracked()
            && let Some(open) = self.open.get_untracked()
        {
            open.run(());
        }
    }

    pub fn choice(self, name: &str) -> Choice {
        Choice {
            name: name.to_owned(),
            is_possible: self.is_possible.get(),
            act: Callback::new(move |()| self.show()),
        }
    }
}

#[component]
pub fn Menu(
    title: &'static str,
    glyph: Glyph,
    class: &'static str,
    #[prop(into, optional)] disabled: Signal<bool>,
    /// In groups, with a line between them.
    choices: Callback<(), Vec<Vec<Choice>>>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let is_open = RwSignal::new(false);
    let button = NodeRef::<html::Button>::new();
    let list = NodeRef::<html::Div>::new();
    let close = move || {
        is_open.set(false);
        if let Some(button) = button.get_untracked() {
            let _ = button.focus();
        }
    };
    Effect::new(move || {
        if let Some(list) = list.get() {
            let _ = list.focus();
        }
    });
    // On a phone the panel goes with the page.
    Effect::new(move || {
        cockpit.sidebar_open.track();
        is_open.set(false);
    });
    let on_key = move |event: ev::KeyboardEvent| {
        let step: i64 = match event.key().as_str() {
            "Escape" | "Tab" => {
                event.prevent_default();
                event.stop_propagation();
                close();
                return;
            }
            "ArrowDown" => 1,
            "ArrowUp" => -1,
            _ => return,
        };
        event.prevent_default();
        event.stop_propagation();
        let rows = list.get_untracked();
        let Some(rows) = rows.and_then(|l| l.query_selector_all("button:enabled").ok()) else {
            return;
        };
        let count = i64::from(rows.length());
        if count == 0 {
            return;
        }
        let focused = document().active_element();
        let at = (0..count).find(|&i| rows.item(i as u32).as_ref() == focused.as_deref());
        let next = match at {
            Some(at) => (at + step).rem_euclid(count),
            None if step > 0 => 0,
            None => count - 1,
        };
        let next = rows.item(next as u32);
        if let Some(row) = next.and_then(|row| row.dyn_into::<HtmlElement>().ok()) {
            let _ = row.focus();
        }
    };
    let row = move |choice: Choice| {
        let act = choice.act;
        view! {
            <button type="button" role="menuitem" disabled=!choice.is_possible on:click=move |_| { close(); act.run(()) }>
                {choice.name}
            </button>
        }
    };
    let rows = move || {
        let groups = choices.run(()).into_iter();
        let groups = groups.filter(|group| !group.is_empty());
        groups
            .map(|group| {
                let rows = group.into_iter().map(row).collect_view();
                view! { <div role="group">{rows}</div> }
            })
            .collect_view()
    };
    view! {
        <div class="git-menu">
            <button
                type="button"
                class=class
                node_ref=button
                aria-label=title
                title=title
                aria-haspopup="menu"
                aria-expanded=move || is_open.get().to_string()
                disabled=disabled
                on:click=move |_| is_open.set(true)
            >
                <Icon glyph=glyph />
            </button>
            <Show when=move || is_open.get()>
                <div class="git-veil" on:click=move |_| close()></div>
                <div class="git-choices" role="menu" aria-label=title tabindex="-1" node_ref=list on:keydown=on_key>{rows}</div>
            </Show>
        </div>
    }
}
