//! The page of the left panel with the open folders and their chats.

use leptos::prelude::*;
use protocol::{Agent, BrainTask, FolderInfo, SessionSummary};

use crate::agent::{AgentMark, agent_name};
use crate::format::{age, age_words, plural};
use crate::icons::{Glyph, Icon};
use crate::mascot::RunMark;
use crate::opener::{self, Standing, label, standing};
use crate::panel::use_side;
use crate::picker::{Ask, DeleteChat, RenameChat};
use crate::state::{Remote, use_cockpit};

#[component]
pub fn ChatsPage() -> impl IntoView {
    let cockpit = use_cockpit();
    let library = crate::library::library();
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
    // A short list needs no filter, which looks much like the search below it.
    let is_long = Memo::new(move |_| {
        let count = cockpit
            .folders
            .with(|folders| folders.value.as_ref().map_or(0, Vec::len));
        count > 8 || filter.with(|text| !text.is_empty())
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
            <div class="filter" hidden=move || !is_long.get()>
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
            <crate::palette::PaletteRow />
            <button type="button" class="foot-button search-chats" hidden=move || is_empty.get() on:click=move |_| library.search(false)>
                <Icon glyph=Glyph::Search /><span>"Search chats"</span>
            </button>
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
            {move || message().map(|text| view! { <p class="sidebar-note">{text}
                <crate::host::OfflineLink />
            </p> })}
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
    let working = move || {
        info.with(|f| {
            let f = f.as_ref().filter(|f| !f.waiting);
            f.map(|f| f.working.clone()).unwrap_or_default()
        })
    };
    let branch = move || info.with(|f| f.as_ref()?.git_branch.clone());
    let count = move || info.with(|f| f.as_ref().map_or(0, |f| f.session_count));
    let last = move || info.with(|f| f.as_ref()?.last_activity_ms);
    let open = {
        let name = name.clone();
        move |_| {
            // In a drawer, the first tap lists the chats and the next one goes on to the page.
            let lists = cockpit.sidebar_open.get_untracked()
                && !selected.get_untracked()
                && untrack(count) > 0;
            cockpit.open_folder(name.clone());
            if lists {
                cockpit.sidebar_open.set(true);
            }
        }
    };

    view! {
        <li class="folder-row" class:is-missing=missing>
            <button type="button" class="folder" title=move || info.with(|f| f.as_ref().map(|f| f.path.clone())) aria-current=move || selected.get().then_some("true") on:click=open>
                <span class="folder-name">{shown}</span>
                <Show when=waiting>
                    <span class="needs-answer" title="A chat waits for your answer here">"Answer"</span>
                </Show>
                <RunMark working=Signal::derive(working) flag=Signal::derive(flag) />
                <span class="folder-age" title=move || last().map(|at| format!("Last used {}", age_words(cockpit.now.get(), at)))>
                    {move || pinned.get().then(|| view! { <Icon glyph=Glyph::Pin /> })}
                    {move || last().map(|at| age(cockpit.now.get(), at))}
                </span>
                <span class="folder-meta">
                    {move || branch().map(|branch| view! { <span class="branch">{branch}</span> })}
                    <span class="folder-count">
                        {move || if missing() { format!("not found on {}", crate::host::current().name) } else { match count() { 0 => "no chats".into(), n => plural(n, "chat") } }}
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
    let chats = chats.iter().filter(|chat| !chat.in_task);
    let ids = chats.map(|chat| chat.session_id.as_str());
    let ids = ids.enumerate().filter(|(at, id)| is_listed(*at, id));
    ids.map(|(_, id)| id.to_owned()).collect()
}

/// The chats of the folder on screen, below it.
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
        cockpit.sessions.with(|sessions| {
            let chats = sessions.value.iter().flatten();
            chats.filter(|chat| !chat.in_task).count()
        })
    });
    // One row for each task, in place of its members.
    let tasks = Memo::new(move |_| {
        let folder = cockpit.route.with(|route| route.folder.clone());
        let mut tasks = folder.map_or(Vec::new(), |folder| crate::brain::tasks(cockpit, &folder));
        tasks.retain(|task| !task.done);
        tasks
    });
    let side = use_side();
    let asking = RwSignal::new(None::<Ask>);
    let new_name = RwSignal::new(String::new());
    // It is in the list from its first prompt on.
    let is_new = Memo::new(move |_| {
        let is_loaded = cockpit.sessions.with(|sessions| sessions.value.is_some());
        is_loaded
            && current.with(|current| {
                current.as_ref().is_some_and(|current| {
                    ids.with(|ids| !ids.contains(current))
                        && cockpit.brain.member(current).is_none()
                })
            })
    });
    view! {
        <div class="chats">
            <ul>
                <For each=move || tasks.get() key=|task| (task.id.clone(), task.title.clone(), task.members.len()) let:task>
                    <TaskRow task=task current=current />
                </For>
                <Show when=move || is_new.get()>
                    <li>
                        <button type="button" class="chat-row" aria-current="true" on:click=move |_| cockpit.sidebar_open.set(false)>
                            {move || side.agent().map(|agent| view! { <AgentMark agent=agent /> })}
                            <span class="chat-row-title">"New chat"</span>
                        </button>
                    </li>
                </Show>
                <For each=move || ids.get() key=String::clone let:id>
                    <ChatRow id=id current=current asking=asking new_name=new_name />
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

/// A Brain task, which opens its planning chat. Its members have no rows of their own.
#[component]
fn TaskRow(task: BrainTask, current: Memo<Option<String>>) -> impl IntoView {
    let cockpit = use_cockpit();
    let members: Vec<String> = task.members.iter().map(|m| m.session_id.clone()).collect();
    let members = StoredValue::new(members);
    let is_member = move |id: &String| members.with_value(|members| members.contains(id));
    let chats = Memo::new(move |_| {
        cockpit.sessions.with(|sessions| {
            let chats = sessions.value.iter().flatten();
            let own = chats.filter(|chat| is_member(&chat.session_id));
            own.cloned().collect::<Vec<_>>()
        })
    });
    let waits = move || chats.with(|chats| chats.iter().any(|chat| chat.waiting));
    let working = move || {
        let mut agents: Vec<Agent> = Vec::new();
        chats.with(|chats| {
            for chat in chats.iter().filter(|chat| chat.running && !chat.waiting) {
                if !agents.contains(&chat.agent) {
                    agents.push(chat.agent);
                }
            }
        });
        agents
    };
    let flag = move || chats.with(|chats| chats.iter().find_map(|chat| chat.flag));
    let last = move || chats.with(|chats| chats.iter().map(|chat| chat.updated_at_ms).max());
    let is_current = move || current.with(|current| current.as_ref().is_some_and(is_member));
    let title = task.title.clone();
    let hint = format!("{title}, a Brain task. Opens its planning chat.");
    let open = move |_| crate::brain::open(cockpit, &task);
    view! {
        <li class="chat-item is-task">
            <button type="button" class="chat-row" title=hint aria-current=move || is_current().then_some("true") on:click=open>
                <Icon glyph=Glyph::Brain />
                <span class="chat-row-title">{title}</span>
                <Show when=waits>
                    <span class="needs-answer" title="One of its agents waits for your answer">"Answer"</span>
                </Show>
                <RunMark working=Signal::derive(working) flag=Signal::derive(move || flag().filter(|_| !waits())) />
                <span class="chat-row-end">{move || last().map(|at| age(cockpit.now.get(), at))}</span>
            </button>
        </li>
    }
}

#[component]
fn ChatRow(
    id: String,
    current: Memo<Option<String>>,
    /// Shared, so that only one row asks at a time.
    asking: RwSignal<Option<Ask>>,
    new_name: RwSignal<String>,
) -> impl IntoView {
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
    let asked = Memo::new(move |_| {
        let is_here = |ask: &Ask| {
            let (Ask::Delete(other) | Ask::Rename(other)) = ask;
            id.with_value(|id| id == other)
        };
        asking.with(|ask| ask.clone().filter(is_here))
    });
    let is_busy = move || get(|chat| chat.running || chat.open_elsewhere);
    let name = move || untrack(title).unwrap_or_default();
    let question = move || {
        asked.get().map(|ask| match ask {
            Ask::Delete(session) => {
                let folder = cockpit.route.with_untracked(|route| route.folder.clone());
                let codex = agent.get_untracked() == Some(Agent::Codex);
                view! {
                    <DeleteChat codex=codex folder=folder.unwrap_or_default() session=session title=name() asking=asking />
                }
                .into_any()
            }
            Ask::Rename(session) => view! {
                <RenameChat session=session title=name() text=new_name asking=asking />
            }
            .into_any(),
        })
    };
    let tools = RwSignal::new(false);
    let on_keydown = move |event: leptos::ev::KeyboardEvent| {
        if event.key() == "Escape" && tools.get_untracked() {
            event.stop_propagation();
            tools.set(false);
            return;
        }
        if event.key() == "Escape" && asked.with_untracked(Option::is_some) {
            event.stop_propagation();
            asking.set(None);
        }
    };
    view! {
        <li class="chat-item" class:is-current=is_current on:keydown=on_keydown>
            <button type="button" class="chat-row" title=title aria-current=move || is_current().then_some("true") on:click=open>
                {move || agent.get().map(|agent| view! {
                    <AgentMark agent=agent />
                    <span class="visually-hidden">{agent_name(agent)}": "</span>
                })}
                <Show when=move || get(|chat| chat.pinned)><Icon glyph=Glyph::Pin /></Show>
                <span class="chat-row-title">{title}</span>
                <Show when=move || get(|chat| chat.waiting)>
                    <span class="needs-answer" title="Waits for your answer">"Answer"</span>
                </Show>
                <RunMark
                    working=Signal::derive(move || {
                        let at_work = get(|chat| chat.running && !chat.waiting);
                        agent.get().filter(|_| at_work).into_iter().collect()
                    })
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
            <button class="icon-button chat-more" aria-label="Chat actions" aria-expanded=move ||tools.get().to_string()
                on:click=move |_|tools.update(|open|*open = !*open)><Icon glyph=Glyph::More/></button>
            <span class="chat-tools" class:expanded=tools on:click=move |_|tools.set(false)>
                <crate::library::Tools session=id.get_value() />
                <button
                    type="button"
                    class="icon-button"
                    aria-label=move || format!("Rename {}", title().unwrap_or_default())
                    title="Rename this chat"
                    on:click=move |_| {
                        new_name.set(name());
                        asking.set(Some(Ask::Rename(id.get_value())));
                    }
                >
                    <Icon glyph=Glyph::Pencil />
                </button>
                <button
                    type="button"
                    class="icon-button"
                    aria-label=move || format!("Delete {}", title().unwrap_or_default())
                    title=move || if is_busy() { "In use. Stop it or close it there first." } else { "Delete this chat" }
                    disabled=is_busy
                    on:click=move |_| asking.set(Some(Ask::Delete(id.get_value())))
                >
                    <Icon glyph=Glyph::Trash />
                </button>
            </span>
            {question}
        </li>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chat_on_screen_is_always_listed() {
        let chat = |id: usize| SessionSummary {
            pinned: false,
            in_task: false,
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
