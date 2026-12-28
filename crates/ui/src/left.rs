//! The panel on the left: a strip of icons, and the page that the chosen one stands for.
//! Only that page is there, so the others cost nothing.

use leptos::prelude::*;

use crate::changes::GitPage;
use crate::chime;
use crate::dom::{media, storage};
use crate::explorer::ExplorerPage;
use crate::icons::{Glyph, Icon};
use crate::previews::PreviewsButton;
use crate::schedule::ScheduleButton;
use crate::sidebar::ChatsPage;
use crate::state::{Cockpit, use_cockpit};
use crate::theme::ThemeButton;

const PAGE_KEY: &str = "cockpit.left";
/// The panel lies over the page there. As in app.rs and app.css.
const NARROW: &str = "(max-width: 800px)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Page {
    #[default]
    Chats,
    Explorer,
    Git,
    Run,
    Brain,
}

impl Page {
    pub fn remembered() -> Self {
        match storage::get(PAGE_KEY).as_deref() {
            Some("explorer") => Self::Explorer,
            Some("git") => Self::Git,
            Some("run") => Self::Run,
            Some("brain") => Self::Brain,
            _ => Self::Chats,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Chats => "",
            Self::Explorer => "explorer",
            Self::Git => "git",
            Self::Run => "run",
            Self::Brain => "brain",
        }
    }
}

/// Brings a page up, also where the panel is out of sight.
pub fn show(cockpit: Cockpit, page: Page) {
    storage::set(PAGE_KEY, page.key());
    cockpit.left.set(page);
    cockpit.brain.planning.set(page == Page::Brain);
    if page == Page::Brain {
        cockpit.changes.close();
        cockpit.file_open.set(false);
        cockpit.panel_open.set(false);
    }
    if media(NARROW) {
        cockpit.sidebar_open.set(true);
    }
}

#[component]
pub fn LeftPanel(#[prop(into)] on_settings: Callback<()>) -> impl IntoView {
    let cockpit = use_cockpit();
    let page = cockpit.left;
    // What the page with the chats would show, while another one is there.
    let has_news = Memo::new(move |_| {
        page.get() != Page::Chats
            && cockpit.folders.with(|folders| {
                let mut list = folders.value.iter().flatten();
                list.any(|folder| folder.waiting || folder.flag.is_some())
            })
    });
    let changed = Memo::new(move |_| cockpit.changes.count());
    let errors = Memo::new(move |_| cockpit.runs.errors());
    let tab = move |this: Page, glyph: Glyph, name: &'static str| {
        view! {
            <button
                type="button"
                class="rail-button"
                aria-label=name
                title=name
                aria-pressed=move || (page.get() == this).to_string()
                on:click=move |_| show(cockpit, this)
            >
                <Icon glyph=glyph />
                {(this == Page::Chats).then(|| view! {
                    <Show when=move || has_news.get()>
                        <i class="rail-dot" title="A chat has finished or waits for you"></i>
                    </Show>
                })}
                {(this == Page::Git).then_some(move || (changed.get() > 0).then(|| view! {
                    <span class="rail-count">{match changed.get() { n if n > 99 => "99+".to_owned(), n => n.to_string() }}</span>
                }))}
                {(this == Page::Run).then_some(move || (errors.get() > 0).then(|| view! {
                    <span class="rail-count is-errors" title="Errors">{match errors.get() { n if n > 99 => "99+".to_owned(), n => n.to_string() }}</span>
                }))}
            </button>
        }
    };
    view! {
        <nav class="sidebar" id="sidebar" aria-label="Chats, files, changes and Brain">
            <div class="rail">
                {tab(Page::Chats, Glyph::Chats, "Chats")}
                {tab(Page::Explorer, Glyph::Files, "Explorer")}
                {tab(Page::Git, Glyph::Branch, "Source control")}
                {tab(Page::Run, Glyph::Play, "Run")}
                {tab(Page::Brain, Glyph::Brain, "Brain")}
                <span class="spacer"></span>
                <ScheduleButton />
                <PreviewsButton />
                <button
                    type="button"
                    class="rail-button"
                    aria-label="Sound when a chat finishes or asks"
                    title=move || format!("Sound when a chat finishes or asks: {}", if cockpit.chime.get() { "on" } else { "off" })
                    aria-pressed=move || cockpit.chime.get().to_string()
                    class:is-switch=true
                    on:click=move |_| chime::toggle(cockpit)
                >
                    {move || view! { <Icon glyph=if cockpit.chime.get() { Glyph::Bell } else { Glyph::BellOff } /> }}
                </button>
                <ThemeButton />
                <button type="button" class="rail-button" aria-label="Settings" title="Settings" on:click=move |_| on_settings.run(())>
                    <Icon glyph=Glyph::Settings />
                </button>
            </div>
            <div class="left-page">
                {move || match page.get() {
                    Page::Chats => view! { <ChatsPage /> }.into_any(),
                    Page::Explorer => view! { <ExplorerPage /> }.into_any(),
                    Page::Git => view! { <GitPage /> }.into_any(),
                    Page::Run => view! { <crate::run::RunPage /> }.into_any(),
                    Page::Brain => view! { <crate::brain::BrainPage /> }.into_any(),
                }}
            </div>
        </nav>
    }
}
