//! The logo of paired hosts, and the list of both that it opens.
use leptos::{ev, html, prelude::*};
use protocol::HostKind;
use wasm_bindgen::JsCast;
use web_sys::{HtmlElement, Node};

use super::{Peer, current, is_mac, labels};
use crate::{
    dom::listen,
    icons::{Glyph, Icon, Logo},
};

/// The dot on the logo shows which host this is. Choosing the other in the list
/// only changes the page: work moves with Take over.
#[component]
pub(crate) fn Swap(peer: Peer, standby: bool, offline: Signal<bool>) -> impl IntoView {
    let open = RwSignal::new(false);
    let root = NodeRef::<html::Div>::new();
    let button = NodeRef::<html::Button>::new();
    let list = NodeRef::<html::Div>::new();
    let here = current().title;
    let status = move || {
        if offline.get() {
            "Offline"
        } else if standby {
            "On standby"
        } else {
            "Active"
        }
    };
    // Without an answer from this host nothing is known about the other.
    let other_status = move || {
        if offline.get() {
            ""
        } else if standby {
            "Active"
        } else {
            "On standby"
        }
    };
    let close = move || {
        open.set(false);
        if let Some(button) = button.get_untracked() {
            let _ = button.focus();
        }
    };
    listen(&document(), "pointerdown", move |event| {
        let target = event.target().and_then(|t| t.dyn_into::<Node>().ok());
        let root = root.get_untracked();
        if open.get_untracked() && root.is_some_and(|root| !root.contains(target.as_ref())) {
            open.set(false);
        }
    });
    let focus = move |other: bool| {
        let row = if other { "a" } else { "button" };
        let row = list
            .get_untracked()
            .and_then(|list| list.query_selector(row).ok().flatten());
        if let Some(row) = row.and_then(|row| row.dyn_into::<HtmlElement>().ok()) {
            let _ = row.focus();
        }
    };
    Effect::new(move || {
        if list.get().is_some() {
            focus(true);
        }
    });
    let on_key = move |event: ev::KeyboardEvent| {
        match event.key().as_str() {
            "Escape" | "Tab" => close(),
            // Two rows: a step either way leads to the other one.
            "ArrowDown" | "ArrowUp" => {
                let focused = document().active_element();
                focus(focused.is_some_and(|row| row.tag_name() == "BUTTON"));
            }
            _ => return,
        }
        event.prevent_default();
        event.stop_propagation();
    };
    let device = if is_mac() {
        "M5 3.8h6a1 1 0 0 1 1 1v4.7H4V4.8a1 1 0 0 1 1-1ZM5.4 5.2v2.9h5.2V5.2ZM2.8 10.4h10.4v.5a1 1 0 0 1-1 1H3.8a1 1 0 0 1-1-1Z"
    } else {
        "M4.7 3.7h6.6a.9.9 0 0 1 .9.9v1.8a.9.9 0 0 1-.9.9H4.7a.9.9 0 0 1-.9-.9V4.6a.9.9 0 0 1 .9-.9ZM9.2 4.9v1.2h1.6V4.9ZM4.7 8.7h6.6a.9.9 0 0 1 .9.9v1.8a.9.9 0 0 1-.9.9H4.7a.9.9 0 0 1-.9-.9V9.6a.9.9 0 0 1 .9-.9ZM9.2 9.9v1.2h1.6V9.9Z"
    };
    let rows = move || {
        let url = peer.url.clone();
        let this = view! {
            <button type="button" role="menuitem" class="swap-row" aria-current="true" on:click=move |_| close()>
                <Icon glyph=glyph(super::KIND.get()) />
                <span>{here}</span>
                <small>{status}</small>
            </button>
        }
        .into_any();
        let other = view! {
            <a role="menuitem" class="swap-row" href=url rel="noreferrer" on:click=move |_| open.set(false)>
                <Icon glyph=glyph(peer.kind) />
                <span>{labels(peer.kind).title}</span>
                <small>{other_status}</small>
            </a>
        }
        .into_any();
        // The Mac comes first on both pages.
        if is_mac() {
            [this, other]
        } else {
            [other, this]
        }
    };
    view! {
        <div class="swap" node_ref=root>
            <button
                type="button"
                class="swap-button"
                class:is-offline=offline
                class:is-standby=standby
                node_ref=button
                aria-label=move || format!("{here}, {}. Swap device", status())
                title=move || format!("{here}, {}", status().to_lowercase())
                aria-haspopup="menu"
                aria-expanded=move || open.get().to_string()
                on:click=move |_| open.update(|open| *open = !*open)
            >
                <span class="swap-mark">
                    <Logo />
                    <svg class="swap-dot" viewBox="0 0 16 16" aria-hidden="true" focusable="false">
                        <path fill-rule="evenodd" d=device />
                    </svg>
                </span>
            </button>
            <Show when=move || open.get()>
                <div class="swap-list" role="menu" aria-label="Swap device" node_ref=list on:keydown=on_key>
                    {rows.clone()}
                </div>
            </Show>
        </div>
        <span class="visually-hidden" role="status">{move || format!("{here} {}", status().to_lowercase())}</span>
    }
}

fn glyph(kind: HostKind) -> Glyph {
    match kind {
        HostKind::Mac => Glyph::Laptop,
        HostKind::Server => Glyph::Server,
    }
}
