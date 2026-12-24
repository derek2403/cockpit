//! The folder list.

use leptos::prelude::*;
use protocol::FolderInfo;

use crate::chime;
use crate::format::{age, age_words, plural};
use crate::icons::{Glyph, Icon};
use crate::mascot::RunMark;
use crate::opener::{self, Standing, label, standing};
use crate::previews::PreviewsButton;
use crate::state::{Remote, use_cockpit};

#[component]
pub fn Sidebar(#[prop(into)] on_settings: Callback<()>) -> impl IntoView {
    let cockpit = use_cockpit();
    let filter = RwSignal::new(String::new());
    let names = Memo::new(move |_| {
        let needle = filter.with(|f| f.trim().to_lowercase());
        cockpit.folders.with(|folders| {
            let folders = folders.value.as_deref().unwrap_or_default();
            let matching = folders
                .iter()
                .filter(|f| label(folders, f).to_lowercase().contains(&needle));
            matching.map(|f| f.name.clone()).collect::<Vec<_>>()
        })
    });
    let message = move || {
        cockpit.folders.with(|folders| match folders {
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
            } if list.is_empty() => None,
            _ if names.with(Vec::is_empty) => Some("No folder matches.".into()),
            _ => None,
        })
    };

    let is_empty = Memo::new(move |_| {
        cockpit
            .folders
            .with(|folders| folders.value.as_ref().is_some_and(Vec::is_empty))
    });
    // The page beside it, or the dialog, says so itself.
    let error = move || {
        let is_said = cockpit.opener.dialog.get() || standing(cockpit) != Standing::Open;
        cockpit.opener.error.get().filter(|_| !is_said)
    };

    view! {
        <nav class="sidebar" id="sidebar" aria-label="Folders">
            <Show when=move || is_empty.get()>
                <div class="sidebar-empty">
                    <strong>"No folder is open"</strong>
                    <p>"The folders you open are listed here, on all your devices."</p>
                    <button type="button" class="button" on:click=move |_| cockpit.opener.show()>"Open folder\u{2026}"</button>
                </div>
            </Show>
            <div class="filter" hidden=move || is_empty.get()>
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
            <button type="button" class="foot-button open-folder" hidden=move || is_empty.get() on:click=move |_| cockpit.opener.show()>
                <Icon glyph=Glyph::Plus />
                <span>"Open folder\u{2026}"</span>
            </button>
            {move || error().map(|text| view! { <p class="sidebar-error" role="alert">{text}</p> })}
            <ul class="folders">
                <For each=move || names.get() key=String::clone let:name>
                    <FolderRow name=name />
                </For>
            </ul>
            {move || message().map(|text| view! { <p class="sidebar-note">{text}</p> })}
            <PreviewsButton />
            <div class="sidebar-foot">
                <button
                    type="button"
                    class="foot-button"
                    aria-label="Sound when Claude finishes or asks"
                    title=move || format!("Sound when Claude finishes or asks: {}", if cockpit.chime.get() { "on" } else { "off" })
                    aria-pressed=move || cockpit.chime.get().to_string()
                    on:click=move |_| chime::toggle(cockpit)
                >
                    {move || view! { <Icon glyph=if cockpit.chime.get() { Glyph::Bell } else { Glyph::BellOff } /> }}
                    <span>{move || if cockpit.chime.get() { "Sound on" } else { "Sound off" }}</span>
                </button>
                <button type="button" class="foot-button" aria-label="Settings" title="Sound, appearance and connection" on:click=move |_| on_settings.run(())>
                    <Icon glyph=Glyph::Settings />
                    <span>"Settings"</span>
                </button>
            </div>
        </nav>
    }
}

#[component]
fn FolderRow(name: String) -> impl IntoView {
    let cockpit = use_cockpit();
    let info: Memo<Option<FolderInfo>> = Memo::new({
        let name = name.clone();
        move |_| {
            cockpit
                .folders
                .with(|f| f.value.as_ref()?.iter().find(|f| f.name == name).cloned())
        }
    });
    let selected = {
        let name = name.clone();
        Memo::new(move |_| {
            cockpit
                .route
                .with(|route| route.folder.as_ref() == Some(&name))
        })
    };
    let shown = {
        let name = name.clone();
        Memo::new(move |_| {
            cockpit.folders.with(|folders| {
                let list = folders.value.as_deref().unwrap_or_default();
                let info = list.iter().find(|f| f.name == name);
                info.map_or(name.clone(), |info| label(list, info))
            })
        })
    };
    let missing = move || info.with(|f| f.as_ref().is_some_and(|f| f.missing));
    // An earlier end is no news while Claude waits.
    let flag = move || info.with(|f| f.as_ref().filter(|f| !f.waiting)?.flag);
    let close = {
        let name = name.clone();
        move |_| opener::close(cockpit, name.clone())
    };
    let waiting = move || info.with(|f| f.as_ref().is_some_and(|f| f.waiting));
    let running = move || info.with(|f| f.as_ref().is_some_and(|f| f.running && !f.waiting));
    let branch = move || info.with(|f| f.as_ref()?.git_branch.clone());
    let count = move || info.with(|f| f.as_ref().map_or(0, |f| f.session_count));
    let last = move || info.with(|f| f.as_ref()?.last_activity_ms);
    let open = {
        let name = name.clone();
        move |_| cockpit.open_folder(name.clone())
    };

    view! {
        <li class="folder-row" class:is-missing=missing>
            <button type="button" class="folder" title=move || info.with(|f| f.as_ref().map(|f| f.path.clone())) aria-current=move || selected.get().then_some("true") on:click=open>
                <span class="folder-name">{shown}</span>
                <Show when=waiting>
                    <span class="needs-answer" title="Claude waits for your answer here">"Answer"</span>
                </Show>
                <RunMark running=Signal::derive(running) flag=Signal::derive(flag) />
                <span class="folder-age" title=move || last().map(|at| format!("Last used {}", age_words(cockpit.now.get(), at)))>
                    {move || last().map(|at| age(cockpit.now.get(), at))}
                </span>
                <span class="folder-meta">
                    {move || branch().map(|branch| view! { <span class="branch">{branch}</span> })}
                    <span class="folder-count">
                        {move || if missing() { "not found on the Mac".into() } else { match count() { 0 => "no chats".into(), n => plural(n, "chat") } }}
                    </span>
                </span>
            </button>
            <button
                type="button"
                class="icon-button folder-close"
                aria-label=move || format!("Close {}", shown.get())
                title="Close: takes the folder off this list and changes nothing in it"
                on:click=close
            >
                <Icon glyph=Glyph::Close />
            </button>
        </li>
    }
}
