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
                <Logo />
                <h1 class="wordmark">"cockpit"</h1>
                {move || match paired.peer.get() {
                    Some(peer) => view! { <HostBadge peer=peer standby=false offline=offline /> }.into_any(),
                    None => view! {
                        <p class=move || connection().0 role="status" title=move || connection().1>
                            <i aria-hidden="true"></i><span class="conn-text">{move || connection().1}</span>
                        </p>
                    }.into_any(),
                }}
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

#[component]
pub(crate) fn HostBadge(peer: Peer, standby: bool, offline: Signal<bool>) -> impl IntoView {
    let here = crate::host::current().title;
    let other = labels(peer.kind);
    let status = move || {
        if offline.get() {
            "offline"
        } else if standby {
            "on standby"
        } else {
            "active"
        }
    };
    view! {
        <div class="host-badge" class:is-offline=offline class:is-standby=standby>
            <span role="status">{move || format!("{here} {}", status())}</span>
            <a href=peer.url target="_blank" rel="noopener noreferrer" aria-label=format!("Open {}", other.name)>
                {other.title}<span aria-hidden="true">"↗"</span>
            </a>
        </div>
    }
}
