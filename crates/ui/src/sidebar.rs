//! The page of the left panel with the open folders and their chats.

use leptos::prelude::*;
use protocol::{Agent, FolderInfo, SessionSummary};

use crate::agent::{AgentMark, agent_name};
use crate::format::{age, age_words, plural};
use crate::icons::{Glyph, Icon};
use crate::mascot::RunMark;
use crate::opener::{self, Standing, label, standing};
use crate::state::{Remote, use_cockpit};

#[component]
pub fn ChatsPage() -> impl IntoView {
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
            <button type="button" class="foot-button clone-button" on:click=move |_| cockpit.opener.cloning.set(true)>
                <Icon glyph=Glyph::Download />
                <span>"Clone repository\u{2026}"</span>
            </button>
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
    let pinned = Memo::new(move |_| info.with(|f| f.as_ref().is_some_and(|f| f.pinned)));
    let pin = {
        let name = name.clone();
        move |_| opener::pin(cockpit, name.clone(), !pinned.get_untracked())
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
                    {move || pinned.get().then(|| view! { <Icon glyph=Glyph::Pin /> })}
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
                class="icon-button folder-pin"
                aria-label=move || format!("Keep {} on top", shown.get())
                title=move || if pinned.get() { "Unpin" } else { "Pin: keeps the folder at the top of this list" }
                aria-pressed=move || pinned.get().to_string()
                on:click=pin
            >
                <Icon glyph=Glyph::Pin />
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
            <Show when=move || selected.get() && !missing()>
                <Chats />
            </Show>
        </li>
    }
}

/// So many are listed at first.
const FEW_CHATS: usize = 6;

/// The ids to list: the most recent ones, and the one on screen wherever it is.
fn listed(chats: &[SessionSummary], current: Option<&str>, all: bool) -> Vec<String> {
    let is_listed =
        |at: usize, id: &str| all || at < FEW_CHATS || current.is_some_and(|current| current == id);
    let ids = chats.iter().map(|chat| chat.session_id.as_str());
    let ids = ids.enumerate().filter(|(at, id)| is_listed(*at, id));
    ids.map(|(_, id)| id.to_owned()).collect()
}

/// The chats of the folder on screen, below it. Renaming and deleting is in the top bar.
#[component]
fn Chats() -> impl IntoView {
    let cockpit = use_cockpit();
    let all = RwSignal::new(false);
    let current = Memo::new(move |_| cockpit.route.with(|route| route.session.clone()));
    let ids = Memo::new(move |_| {
        cockpit.sessions.with(|sessions| {
            let chats = sessions.value.as_deref().unwrap_or_default();
            current.with(|current| listed(chats, current.as_deref(), all.get()))
        })
    });
    let count = Memo::new(move |_| {
        cockpit
            .sessions
            .with(|sessions| sessions.value.as_ref().map_or(0, Vec::len))
    });
    // It is in the list from its first prompt on.
    let is_new = Memo::new(move |_| {
        let is_loaded = cockpit.sessions.with(|sessions| sessions.value.is_some());
        is_loaded
            && current.with(|current| {
                current
                    .as_ref()
                    .is_some_and(|current| ids.with(|ids| !ids.contains(current)))
            })
    });
    let start = move |agent: Agent| {
        view! {
            <button
                type="button"
                title=format!("New chat with {}", agent_name(agent))
                aria-label=format!("New chat with {}", agent_name(agent))
                on:click=move |_| {
                    cockpit.sidebar_open.set(false);
                    cockpit.new_chat(agent);
                }
            >
                <Icon glyph=Glyph::Plus />
                <AgentMark agent=agent />
                <span>{agent_name(agent)}</span>
            </button>
        }
    };
    view! {
        <div class="chats">
            <div class="chat-new" role="group" aria-label="New chat">
                {start(Agent::Claude)}
                <Show when=move || cockpit.has_codex()>{start(Agent::Codex)}</Show>
            </div>
            <ul>
                <Show when=move || is_new.get()>
                    <li>
                        <button type="button" class="chat-row" aria-current="true" on:click=move |_| cockpit.sidebar_open.set(false)>
                            <span class="chat-row-title">"New chat"</span>
                        </button>
                    </li>
                </Show>
                <For each=move || ids.get() key=String::clone let:id>
                    <ChatRow id=id current=current />
                </For>
            </ul>
            <Show when=move || { count.get() > FEW_CHATS }>
                <button type="button" class="chat-row is-more" aria-expanded=move || all.get().to_string() on:click=move |_| all.update(|all| *all = !*all)>
                    {move || if all.get() { "Show fewer".to_owned() } else { format!("Show all {}", count.get()) }}
                </button>
            </Show>
        </div>
    }
}

#[component]
fn ChatRow(id: String, current: Memo<Option<String>>) -> impl IntoView {
    let cockpit = use_cockpit();
    let id = StoredValue::new(id);
    let chat = Memo::new(move |_| {
        cockpit.sessions.with(|sessions| {
            let mut chats = sessions.value.iter().flatten();
            id.with_value(|id| chats.find(|chat| chat.session_id == *id).cloned())
        })
    });
    let get = move |f: fn(&SessionSummary) -> bool| chat.with(|chat| chat.as_ref().is_some_and(f));
    let agent = Memo::new(move |_| chat.with(|chat| chat.as_ref().map(|chat| chat.agent)));
    let title = move || chat.with(|chat| chat.as_ref().map(|chat| chat.title.clone()));
    let is_current =
        move || current.with(|current| id.with_value(|id| current.as_ref() == Some(id)));
    let open = move |_| {
        cockpit.sidebar_open.set(false);
        if let Some(folder) = cockpit.route.with_untracked(|route| route.folder.clone()) {
            cockpit.navigate(folder, Some(id.get_value()), false);
        }
    };
    view! {
        <li>
            <button type="button" class="chat-row" title=title aria-current=move || is_current().then_some("true") on:click=open>
                {move || agent.get().map(|agent| view! {
                    <AgentMark agent=agent />
                    <span class="visually-hidden">{agent_name(agent)}": "</span>
                })}
                <span class="chat-row-title">{title}</span>
                <Show when=move || get(|chat| chat.waiting)>
                    <span class="needs-answer" title="Waits for your answer">"Answer"</span>
                </Show>
                <RunMark
                    running=Signal::derive(move || get(|chat| chat.running && !chat.waiting))
                    flag=Signal::derive(move || chat.with(|chat| chat.as_ref().filter(|chat| !chat.waiting)?.flag))
                />
                <span class="chat-row-end">
                    {move || chat.with(|chat| chat.as_ref().map(|chat| if chat.open_elsewhere {
                        "Open elsewhere".to_owned()
                    } else {
                        age(cockpit.now.get(), chat.updated_at_ms)
                    }))}
                </span>
            </button>
        </li>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chat_on_screen_is_always_listed() {
        let chat = |id: usize| SessionSummary {
            agent: Agent::Claude,
            session_id: id.to_string(),
            title: String::new(),
            updated_at_ms: 0,
            message_count: 1,
            running: false,
            waiting: false,
            open_elsewhere: false,
            flag: None,
        };
        let chats: Vec<_> = (0..9).map(chat).collect();
        assert_eq!(listed(&chats, None, false).len(), FEW_CHATS);
        assert_eq!(listed(&chats, Some("2"), false).len(), FEW_CHATS);
        let with_old = listed(&chats, Some("8"), false);
        assert_eq!(with_old.last().map(String::as_str), Some("8"));
        assert_eq!(with_old.len(), FEW_CHATS + 1);
        assert_eq!(listed(&chats, None, true).len(), 9);
    }
}
