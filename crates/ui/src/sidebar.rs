//! The folder list.

use leptos::prelude::*;
use protocol::FolderInfo;

use crate::chime;
use crate::format::{age, age_words, plural};
use crate::icons::{Glyph, Icon};
use crate::state::{Remote, use_deck};

#[component]
pub fn Sidebar(#[prop(into)] on_settings: Callback<()>) -> impl IntoView {
    let deck = use_deck();
    let filter = RwSignal::new(String::new());
    let names = Memo::new(move |_| {
        let needle = filter.with(|f| f.trim().to_lowercase());
        deck.folders.with(|folders| {
            let folders = folders.value.as_deref().unwrap_or_default();
            let matching = folders
                .iter()
                .filter(|f| f.name.to_lowercase().contains(&needle));
            matching.map(|f| f.name.clone()).collect::<Vec<_>>()
        })
    });
    let message = move || {
        deck.folders.with(|folders| match folders {
            Remote {
                value: None,
                error: None,
            } => Some("Loading folders\u{2026}".to_owned()),
            Remote {
                value: None,
                error: Some(error),
            } => Some(error.clone()),
            Remote {
                value: Some(list), ..
            } if list.is_empty() => Some("No project folders found.".into()),
            _ if names.with(Vec::is_empty) => Some("No folder matches.".into()),
            _ => None,
        })
    };

    view! {
        <nav class="sidebar" id="sidebar" aria-label="Folders">
            <div class="filter">
                <Icon glyph=Glyph::Search />
                <input
                    type="search"
                    placeholder="Filter folders"
                    aria-label="Filter folders"
                    autocomplete="off"
                    autocapitalize="off"
                    spellcheck="false"
                    prop:value=filter
                    on:input=move |event| filter.set(event_target_value(&event))
                />
            </div>
            <ul class="folders">
                <For each=move || names.get() key=String::clone let:name>
                    <FolderRow name=name />
                </For>
            </ul>
            {move || message().map(|text| view! { <p class="sidebar-note">{text}</p> })}
            <div class="sidebar-foot">
                <button
                    type="button"
                    class="foot-button"
                    aria-label="Sound when Claude finishes"
                    title=move || format!("Sound when Claude finishes: {}", if deck.chime.get() { "on" } else { "off" })
                    aria-pressed=move || deck.chime.get().to_string()
                    on:click=move |_| chime::toggle(deck)
                >
                    {move || view! { <Icon glyph=if deck.chime.get() { Glyph::Bell } else { Glyph::BellOff } /> }}
                    <span>{move || if deck.chime.get() { "Sound on" } else { "Sound off" }}</span>
                </button>
                <button type="button" class="foot-button" aria-label="Connection settings" title="Connection settings" on:click=move |_| on_settings.run(())>
                    <Icon glyph=Glyph::Settings />
                    <span>"Connection"</span>
                </button>
            </div>
        </nav>
    }
}

#[component]
fn FolderRow(name: String) -> impl IntoView {
    let deck = use_deck();
    let info: Memo<Option<FolderInfo>> = Memo::new({
        let name = name.clone();
        move |_| {
            deck.folders
                .with(|f| f.value.as_ref()?.iter().find(|f| f.name == name).cloned())
        }
    });
    let selected = {
        let name = name.clone();
        Memo::new(move |_| {
            deck.route
                .with(|route| route.folder.as_ref() == Some(&name))
        })
    };
    let running = move || info.with(|f| f.as_ref().is_some_and(|f| f.running));
    let branch = move || info.with(|f| f.as_ref()?.git_branch.clone());
    let count = move || info.with(|f| f.as_ref().map_or(0, |f| f.session_count));
    let last = move || info.with(|f| f.as_ref()?.last_activity_ms);
    let open = {
        let name = name.clone();
        move |_| deck.open_folder(name.clone())
    };

    view! {
        <li>
            <button type="button" class="folder" aria-current=move || selected.get().then_some("true") on:click=open>
                <span class="folder-name">{name}</span>
                <Show when=running>
                    <i class="dot is-running" title="Claude is running here"></i>
                    <span class="visually-hidden">"running"</span>
                </Show>
                <span class="folder-age" title=move || last().map(|at| format!("Last used {}", age_words(deck.now.get(), at)))>
                    {move || last().map(|at| age(deck.now.get(), at))}
                </span>
                <span class="folder-meta">
                    {move || branch().map(|branch| view! { <span class="branch">{branch}</span> })}
                    <span class="folder-count">
                        {move || match count() { 0 => "no chats".into(), n => plural(n, "chat") }}
                    </span>
                </span>
            </button>
        </li>
    }
}
