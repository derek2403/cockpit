//! The top bar: the chat on screen and what opens beside the chat.

use leptos::prelude::*;

use crate::files::FilesButton;
use crate::host::{Pairing, Peer, labels};
use crate::icons::{Glyph, Icon, Logo};
use crate::mac::MacButton;
use crate::opener::{Standing, standing};
use crate::palette::PaletteButton;
use crate::picker::ChatBar;
use crate::state::{Connection, Drawer, use_cockpit};
use crate::theme::ThemeButton;
use crate::update::UpdateButton;

#[component]
pub fn Header() -> impl IntoView {
    let cockpit = use_cockpit();
    let paired = expect_context::<Pairing>();
    let offline = paired.offline();
    let connection = move || match cockpit.connection.get() {
        Connection::Online => (
            "connection is-online",
            format!("{} online", crate::host::current().title),
        ),
        Connection::Connecting => ("connection", "Connecting".into()),
        Connection::Offline => (
            "connection is-offline",
            format!("{} offline", crate::host::current().title),
        ),
    };
    let has_folder = Memo::new(move |_| {
        cockpit.route.with(|route| route.folder.is_some()) && standing(cockpit) == Standing::Open
    });

    view! {
        <header class="topbar">
            <button
                type="button"
                class="icon-button menu-button"
                class:has-question=move || cockpit.waits_elsewhere()
                aria-label=move || if cockpit.waits_elsewhere() { "Folders, one waits for your answer" } else { "Folders" }
                aria-expanded=move || cockpit.sidebar_open.get().to_string()
                aria-controls="sidebar"
                on:click=move |_| cockpit.sidebar_open.update(|open| *open = !*open)
            >
                <Icon glyph=Glyph::Menu />
            </button>
            <div class="brand">
                {move || match paired.peer.get() {
                    Some(peer) => view! { <Swap peer=peer standby=false offline=offline /> }.into_any(),
                    None => view! { <Logo /> }.into_any(),
                }}
                <h1 class="wordmark">"cockpit"</h1>
                <Show when=move || paired.peer.with(Option::is_none)>
                    <p class=move || connection().0 role="status" title=move || connection().1>
                        <i aria-hidden="true"></i><span class="conn-text">{move || connection().1}</span>
                    </p>
                </Show>
            </div>
            <Show when=move || has_folder.get() fallback=|| view! { <span class="spacer"></span> }>
                <Show when=move || cockpit.planning() fallback=||view!{ <ChatBar /> }>
                    <div class="plan-crumb">
                        <span>{move || cockpit.route.with(|r|r.folder.clone())}</span>
                        <Icon glyph=Glyph::Chevron />
                        <Icon glyph=Glyph::Brain />"Brain"
                    </div>
                </Show>
            </Show>
            {crate::host::is_mac().then(|| view! { <UpdateButton /> })}
            <PaletteButton />
            <FilesButton />
            <button
                type="button"
                class="icon-button"
                aria-label="Terminal"
                title="Terminal (Ctrl `)"
                aria-pressed=move || (cockpit.drawer.get() == Drawer::Open).to_string()
                class:has-shell=move || cockpit.drawer.get() == Drawer::Minimised
                on:click=move |_| cockpit.toggle_drawer()
            >
                <Icon glyph=Glyph::Terminal />
            </button>
            <MacButton />
            <ThemeButton />
        </header>
    }
}

/// The logo of paired hosts. Its dot shows which one this is, and pressing it
/// opens the other. This only changes the page: work moves with Take over.
#[component]
pub(crate) fn Swap(peer: Peer, standby: bool, offline: Signal<bool>) -> impl IntoView {
    let here = crate::host::current().title;
    let other = labels(peer.kind).name;
    let status = move || {
        if offline.get() {
            format!("{here} offline")
        } else if standby {
            format!("{here} on standby")
        } else {
            format!("{here} active")
        }
    };
    let device = if crate::host::is_mac() {
        "M5 3.8h6a1 1 0 0 1 1 1v4.7H4V4.8a1 1 0 0 1 1-1ZM5.4 5.2v2.9h5.2V5.2ZM2.8 10.4h10.4v.5a1 1 0 0 1-1 1H3.8a1 1 0 0 1-1-1Z"
    } else {
        "M4.7 3.7h6.6a.9.9 0 0 1 .9.9v1.8a.9.9 0 0 1-.9.9H4.7a.9.9 0 0 1-.9-.9V4.6a.9.9 0 0 1 .9-.9ZM9.2 4.9v1.2h1.6V4.9ZM4.7 8.7h6.6a.9.9 0 0 1 .9.9v1.8a.9.9 0 0 1-.9.9H4.7a.9.9 0 0 1-.9-.9V9.6a.9.9 0 0 1 .9-.9ZM9.2 9.9v1.2h1.6V9.9Z"
    };
    view! {
        <a
            class="swap"
            class:is-offline=offline
            class:is-standby=standby
            href=peer.url
            rel="noreferrer"
            aria-label=format!("Swap to {other}")
            title=move || format!("{}. Press to swap to {other}.", status())
        >
            <span class="swap-mark">
                <Logo />
                <svg class="swap-dot" viewBox="0 0 16 16" aria-hidden="true" focusable="false">
                    <path fill-rule="evenodd" d=device />
                </svg>
            </span>
        </a>
        <span class="visually-hidden" role="status">{status}</span>
    }
}
