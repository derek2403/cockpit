//! The top bar: the chat on screen, compact limits and what opens beside the chat.

use leptos::prelude::*;

use crate::files::FilesButton;
use crate::icons::{Glyph, Icon, Logo};
use crate::mac::MacButton;
use crate::opener::{Standing, standing};
use crate::panel::{CompactLimits, use_side};
use crate::picker::ChatBar;
use crate::state::{Connection, Drawer, use_cockpit};
use crate::theme::ThemeButton;

#[component]
pub fn Header() -> impl IntoView {
    let cockpit = use_cockpit();
    let side = use_side();
    let connection = move || match cockpit.connection.get() {
        Connection::Online => ("connection is-online", "Mac online"),
        Connection::Connecting => ("connection", "Connecting"),
        Connection::Offline => ("connection is-offline", "Mac offline"),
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
                <p class=move || connection().0 role="status" title=move || connection().1>
                    <i aria-hidden="true"></i><span class="conn-text">{move || connection().1}</span>
                </p>
            </div>
            <Show when=move || has_folder.get() fallback=|| view! { <span class="spacer"></span> }>
                <ChatBar />
            </Show>
            <Show when=move || !side.is_open()>
                <CompactLimits />
            </Show>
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
            <button
                type="button"
                class="icon-button"
                aria-label="Session panel"
                title="Model, context, limits and subagents"
                aria-expanded=move || side.is_open().to_string()
                aria-controls="side"
                on:click=move |_| side.toggle()
            >
                <Icon glyph=Glyph::Panel />
            </button>
            <MacButton />
            <ThemeButton />
        </header>
    }
}
