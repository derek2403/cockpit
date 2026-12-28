//! The chat on screen in the top bar: folder, session picker and new chat.

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{HtmlElement, Node};

use crate::agent::{AgentMark, agent_name};
use crate::composer::drafts;
use crate::dom::listen;
use crate::format::{age, plural};
use crate::icons::{Glyph, Icon};
use crate::mascot::{Flag, Mascot};
use crate::opener::label;
use crate::panel::use_side;
use crate::state::{unsent, use_cockpit};
use protocol::{Agent, ChatMark, RunFlag};

/// What is asked over the row of a chat.
#[derive(Clone, PartialEq)]
pub enum Ask {
    /// Whether to delete it.
    Delete(String),
    /// For its new name.
    Rename(String),
}

const UNTITLED: &str = "New chat";

#[component]
pub fn ChatBar() -> impl IntoView {
    let cockpit = use_cockpit();
    let open = RwSignal::new(false);
    let choosing = RwSignal::new(false);
    let root = NodeRef::<html::Div>::new();
    let trigger = NodeRef::<html::Button>::new();
    let panel = NodeRef::<html::Div>::new();
    let asking = RwSignal::new(None::<Ask>);
    // Kept here, as the rows are made anew whenever something happens in a chat.
    let new_name = RwSignal::new(String::new());

    let folder = move || {
        cockpit
            .route
            .with(|route| route.folder.clone())
            .unwrap_or_default()
    };
    let shown_folder = move || {
        let name = folder();
        cockpit.folders.with(|folders| {
            let list = folders.value.as_deref().unwrap_or_default();
            let info = list.iter().find(|f| f.name == name);
            info.map_or(name.clone(), |info| label(list, info))
        })
    };
    let title = Memo::new(move |_| {
        let session = cockpit.route.with(|route| route.session.clone());
        cockpit.sessions.with(|sessions| {
            let Some(list) = &sessions.value else {
                return "\u{2026}".to_owned();
            };
            let current = list
                .iter()
                .find(|s| Some(&s.session_id) == session.as_ref());
            current.map_or(UNTITLED.to_owned(), |s| s.title.clone())
        })
    });
    let side = use_side();
    let agent = Memo::new(move |_| {
        let session = cockpit.route.with(|route| route.session.clone())?;
        cockpit.sessions.with(|sessions| {
            let mut list = sessions.value.iter().flatten();
            list.find(|s| s.session_id == session).map(|s| s.agent)
        })
    });
    let agent = Memo::new(move |_| agent.get().or_else(|| side.agent()));
    // The question which agent to start opens below the button that asks it.
    let starter = NodeRef::<html::Button>::new();
    let below = move || {
        let left = starter.get().map_or(0, |button| button.offset_left());
        format!("--below: {left}px")
    };
    Effect::new(move || {
        let folder = folder();
        cockpit.title.set(if folder.is_empty() {
            "cockpit".to_owned()
        } else {
            format!("{} \u{b7} {folder}", title.get())
        });
    });

    on_cleanup(move || {
        cockpit.title.try_set("cockpit".to_owned());
    });

    let close = move |refocus: bool| {
        open.set(false);
        if refocus && let Some(trigger) = trigger.get_untracked() {
            let _ = trigger.focus();
        }
    };
    listen(&document(), "pointerdown", move |event| {
        let target = event
            .target()
            .and_then(|target| target.dyn_into::<Node>().ok());
        if open.get_untracked()
            && root
                .get_untracked()
                .is_some_and(|root| !root.contains(target.as_ref()))
        {
            open.set(false);
        }
    });
    Effect::new(move || {
        // Start at the current session, or at the first one.
        if let Some(panel) = panel.get() {
            let find = |selector| panel.query_selector(selector).ok().flatten();
            let item = find("[aria-current]").or_else(|| find("button"));
            if let Some(item) = item.and_then(|item| item.dyn_into::<HtmlElement>().ok()) {
                let _ = item.focus();
            }
        }
    });
    let on_keydown = move |event: ev::KeyboardEvent| {
        let step = match event.key().as_str() {
            "Escape" if open.get_untracked() => {
                event.stop_propagation();
                if asking.with_untracked(Option::is_some) {
                    return asking.set(None);
                }
                return close(true);
            }
            "ArrowDown" => 1,
            "ArrowUp" => -1,
            _ => return,
        };
        let Some(panel) = panel.get_untracked() else {
            return;
        };
        event.prevent_default();
        let Ok(items) = panel.query_selector_all(".session, .session-ask button") else {
            return;
        };
        let focused = document().active_element();
        let count = items.length() as i32;
        let at = (0..count).find(|&i| items.item(i as u32).as_ref() == focused.as_deref());
        let next = (at.unwrap_or(-1) + step).clamp(0, count - 1);
        if let Some(item) = items
            .item(next as u32)
            .and_then(|n| n.dyn_into::<HtmlElement>().ok())
        {
            let _ = item.focus();
        }
    };

    let others_wait = move || {
        let current = cockpit.route.with(|route| route.session.clone());
        cockpit.sessions.with(|sessions| {
            let mut list = sessions.value.iter().flatten();
            list.any(|s| s.waiting && Some(&s.session_id) != current.as_ref())
        })
    };

    let choose = move |session: String| {
        cockpit.navigate(folder(), Some(session), false);
        close(true);
    };
    let row = move |id: String,
                    title: String,
                    meta: AnyView,
                    busy: Option<String>,
                    is_sent: bool,
                    codex: bool| {
        let asked = Memo::new({
            let (delete, rename) = (Ask::Delete(id.clone()), Ask::Rename(id.clone()));
            move |_| {
                asking.with(|asked| asked.clone().filter(|ask| *ask == delete || *ask == rename))
            }
        });
        let is_current = cockpit
            .route
            .with(|route| route.session.as_ref() == Some(&id));
        let id = StoredValue::new(id);
        let label = format!("Delete {title}");
        let rename_label = format!("Rename {title}");
        let name = StoredValue::new(title.clone());
        view! {
            <li class="session-row">
                <button
                    type="button"
                    class="session"
                    aria-current=is_current.then_some("true")
                    on:click=move |_| untrack(|| choose(id.get_value()))
                >
                    <span class="session-title">
                        {is_sent.then(|| {
                            let agent = if codex { Agent::Codex } else { Agent::Claude };
                            view! { <AgentMark agent=agent /><span class="visually-hidden">{agent_name(agent)}": "</span> }
                        })}
                        {is_sent.then(|| view! { <crate::library::Pinned session=id.get_value() /> })}
                        {title}
                    </span>
                    <span class="session-meta">{meta}</span>
                </button>
                {is_sent.then(|| view! {
                    <crate::library::Tools session=id.get_value() />
                    <button
                        type="button"
                        class="icon-button session-rename"
                        aria-label=rename_label
                        title="Rename this chat"
                        on:click=move |_| {
                            new_name.set(name.get_value());
                            asking.set(Some(Ask::Rename(id.get_value())));
                        }
                    >
                        <Icon glyph=Glyph::Pencil />
                    </button>
                })}
                <button
                    type="button"
                    class="icon-button session-delete"
                    aria-label=label
                    disabled=busy.is_some()
                    title=busy.unwrap_or_else(|| "Delete this chat".into())
                    on:click=move |_| asking.set(Some(Ask::Delete(id.get_value())))
                >
                    <Icon glyph=Glyph::Trash />
                </button>
                {move || asked.get().map(|ask| match ask {
                    Ask::Delete(session) => view! {
                        <DeleteChat codex=codex folder=untrack(folder) session=session title=name.get_value() asking=asking />
                    }.into_any(),
                    Ask::Rename(session) => view! {
                        <RenameChat session=session title=name.get_value() text=new_name asking=asking />
                    }.into_any(),
                })}
            </li>
        }
    };
    let list = move || {
        if choosing.get() {
            let last = cockpit.last_agent();
            let agents = [Agent::Claude, Agent::Codex];
            let buttons = agents.into_iter().map(|agent| view! {
                <li class="session-row">
                    <button type="button" class="session" aria-current=(last == agent).then_some("true")
                        on:click=move |_| {
                            close(false);
                            cockpit.new_chat(agent);
                        }>
                        <span class="session-title"><AgentMark agent=agent />"New chat with " {agent_name(agent)}</span>
                        {(last == agent).then(|| view! { <span class="session-meta">"Last choice"</span> })}
                    </button>
                </li>
            });
            return view! { <ul>{buttons.collect_view()}</ul> }.into_any();
        }
        let sessions = cockpit.sessions.get();
        if let (None, error) = (&sessions.value, &sessions.error) {
            let text = error
                .clone()
                .unwrap_or_else(|| "Loading chats\u{2026}".into());
            return view! { <p class="picker-note">{text}</p> }.into_any();
        }
        let mut list = sessions.value.unwrap_or_default();
        let unsent = unsent(&list, drafts::sessions(&folder()));
        // Those of a Brain task are listed there, but the one on screen is here too.
        let current = cockpit.route.with(|route| route.session.clone());
        list.retain(|s| !s.in_task || Some(&s.session_id) == current.as_ref());
        if list.is_empty() && unsent.is_empty() {
            return view! { <p class="picker-note">"No earlier chats in this folder."</p> }
                .into_any();
        }
        let unsent = unsent.into_iter().map(|id| {
            let text = drafts::get(&id);
            let title = text.trim().lines().next().unwrap_or("Image").to_owned();
            let meta = view! { <span class="tag">"Not sent"</span> };
            row(id, title, meta.into_any(), None, false, false)
        });
        let unsent = unsent.collect_view();
        let rows = list.into_iter().map(|session| {
            let codex = session.agent == Agent::Codex;
            let busy = if codex && session.running {
                Some("Codex is working in this chat.".into())
            } else if session.running {
                Some("Claude is working in this chat. Stop it first.".into())
            } else {
                session.open_elsewhere.then(|| format!("This chat is open elsewhere on {}. Close it there first.", crate::host::current().name))
            };
            let meta = view! {
                            {session.waiting.then(|| view! {
                                <span class="needs-answer">"Waits for your answer"</span>
                            })}
                            {(session.running && !session.waiting).then(|| view! {
                                <span class="tag is-marked"><Mascot agent=session.agent />"Working"</span>
                            })}
                            {session.flag.filter(|_| !session.running).map(|flag| view! {
                                <span class="tag is-marked"><Flag flag=flag />{if flag == RunFlag::Finished { "Finished" } else { "Failed" }}</span>
                            })}
                            {session.open_elsewhere.then(|| view! { <span class="tag">"Open elsewhere"</span> })}
                            <span>{move || age(cockpit.now.get(), session.updated_at_ms)}</span>
                            {(!codex).then(||view!{<span>{plural(session.message_count, "message")}</span>})}
            };
            row(
                session.session_id,
                session.title,
                meta.into_any(),
                busy,
                true,codex,
            )
        });
        view! { <ul>{unsent}{rows.collect_view()}</ul> }.into_any()
    };

    let new_chat = move |_| {
        if !untrack(|| cockpit.has_codex()) {
            cockpit.new_chat(Agent::Claude);
            return;
        }
        let show = !open.get_untracked() || !choosing.get_untracked();
        asking.set(None);
        choosing.set(true);
        open.set(show);
    };

    view! {
        <div class="chatbar" node_ref=root on:keydown=on_keydown>
            <span class="chatbar-folder">{shown_folder}</span>
            <span class="chatbar-slash" aria-hidden="true">"/"</span>
            <button
                type="button"
                class="picker-button"
                class:has-question=others_wait
                node_ref=trigger
                aria-haspopup="true"
                aria-expanded=move || open.get().to_string()
                on:click=move |_| {
                    if choosing.get_untracked() {
                        choosing.set(false);
                        open.set(false);
                    }
                    if !open.get_untracked() {
                        cockpit.refresh_sessions();
                        asking.set(None);
                    }
                    open.update(|open| *open = !*open);
                }
            >
                <span class="visually-hidden">"Chat: "</span>
                {move || agent.get().map(|agent| view! { <AgentMark agent=agent /> })}
                <span class="picker-title">{title}</span>
                <Show when=others_wait>
                    <span class="visually-hidden">"Another chat here waits for your answer"</span>
                </Show>
                <Icon glyph=Glyph::Chevron />
            </button>
            <button type="button" class="button new-chat" title="New chat" node_ref=starter on:click=new_chat>
                <Icon glyph=Glyph::Plus /><span>"New chat"</span>
            </button>
            <span class="spacer"></span>
            <Show when=move || open.get()>
                <div class="picker" class:is-choosing=choosing style=below node_ref=panel role="group" aria-label=move || if choosing.get() { "New chat" } else { "Chats in this folder" }>{list}</div>
            </Show>
        </div>
    }
}

/// Over the row of the chat in the list.
#[component]
pub fn DeleteChat(
    codex: bool,
    folder: String,
    session: String,
    title: String,
    asking: RwSignal<Option<Ask>>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let archived = StoredValue::new(session.clone());
    // Not the other one: a key pressed once too often deletes nothing.
    let cancel = NodeRef::<html::Button>::new();
    Effect::new(move || {
        if let Some(cancel) = cancel.get() {
            let _ = cancel.focus();
        }
    });
    let delete = move |_| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        let (folder, session) = (folder.clone(), session.clone());
        spawn_local(async move {
            match cockpit.delete_chat(folder, session).await {
                Ok(()) => {
                    asking.try_set(None);
                }
                Err(reason) => {
                    error.try_set(Some(reason));
                    busy.try_set(false);
                }
            }
        });
    };
    let archive = move |_| {
        busy.set(true);
        let session = archived.get_value();
        spawn_local(async move {
            match crate::library::mark_chat(cockpit, session, ChatMark::Archive).await {
                Ok(()) => drop(asking.try_set(None)),
                Err(failure) => {
                    error.try_set(Some(failure.message()));
                    busy.try_set(false);
                }
            }
        });
    };
    view! {
        <div class="session-ask" role="group" aria-label="Delete this chat?">
            <span class:is-error=move || error.with(Option::is_some) role="status">
                {move || match error.get() {
                    Some(error) => error.into_any(),
                    None => view! { <b>"Delete \u{201c}"{title.clone()}"\u{201d}?"</b><small>{if codex { "Codex archives it. You can restore it in Codex.".to_owned() } else { format!("It goes to the Trash of {}.", crate::host::current().name) }}</small> }.into_any(),
                }}
            </span>
            <button type="button" class="button is-small is-delete" disabled=busy on:click=delete>"Delete"</button>
            <button type="button" class="button is-small" title="Hide it here. Search chats, Archived brings it back." disabled=busy on:click=archive>"Archive"</button>
            <button type="button" class="button is-small" node_ref=cancel on:click=move |_| asking.set(None)>"Cancel"</button>
        </div>
    }
}

/// Over the row of the chat in the list. `text` is what was typed so far.
#[component]
pub fn RenameChat(
    session: String,
    title: String,
    text: RwSignal<String>,
    asking: RwSignal<Option<Ask>>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let field = NodeRef::<html::Input>::new();
    let is_new = text.with_untracked(|text| *text == title);
    Effect::new(move || {
        if let Some(field) = field.get() {
            // Before the focus, as that is when iPadOS reads it.
            let _ = field.set_attribute("autocorrect", "off");
            let _ = field.focus();
            if is_new {
                field.select();
            } else {
                let _ = field.set_selection_range(u32::MAX, u32::MAX);
            }
        }
    });
    let save = move |event: ev::SubmitEvent| {
        event.prevent_default();
        let typed =
            text.with_untracked(|text| text.split_whitespace().collect::<Vec<_>>().join(" "));
        if busy.get_untracked() || typed.is_empty() {
            return;
        }
        if typed == title {
            return asking.set(None);
        }
        busy.set(true);
        let session = session.clone();
        spawn_local(async move {
            match cockpit.rename_chat(session.clone(), typed).await {
                Ok(()) => {
                    // Another chat may be asked about by now.
                    let done = Some(Ask::Rename(session));
                    if asking.try_with_untracked(|ask| *ask == done) == Some(true) {
                        asking.set(None);
                    }
                }
                Err(reason) => {
                    error.try_set(Some(reason));
                    busy.try_set(false);
                }
            }
        });
    };
    view! {
        <form class="session-ask" aria-label="Rename this chat" on:submit=save>
            <input
                type="text"
                node_ref=field
                aria-label="New name"
                aria-invalid=move || error.with(Option::is_some).to_string()
                title=move || error.get()
                autocomplete="off"
                autocapitalize="off"
                spellcheck="false"
                enterkeyhint="done"
                maxlength="100"
                // Not as a property, which would come later and move the cursor.
                value=text.get_untracked()
                on:input=move |event| {
                    error.set(None);
                    text.set(event_target_value(&event));
                }
            />
            {move || error.get().map(|error| view! { <span class="is-error" role="alert">{error}</span> })}
            <button type="submit" class="button is-small is-primary" disabled=move || busy.get() || text.with(|text| text.trim().is_empty())>"Save"</button>
            <button type="button" class="button is-small" on:click=move |_| asking.set(None)>"Cancel"</button>
        </form>
    }
}

/// Above the chat, when its list is out of date.
#[component]
pub fn SessionsError() -> impl IntoView {
    let cockpit = use_cockpit();
    view! {
        <Show when=move || cockpit.sessions.with(|s| s.value.is_some() && s.error.is_some())>
            <p class="bar-error" role="alert">{move || cockpit.sessions.with(|s| s.error.clone())}</p>
        </Show>
    }
}
