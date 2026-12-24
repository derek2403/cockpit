//! The chat on screen in the top bar: folder, session picker and new chat.

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{HtmlElement, Node};

use crate::changes::ChangesButton;
use crate::composer::drafts;
use crate::dom::listen;
use crate::format::{age, plural};
use crate::icons::{Glyph, Icon};
use crate::mascot::{Flag, Mascot};
use crate::opener::label;
use crate::state::{unsent, use_cockpit};
use protocol::RunFlag;

const UNTITLED: &str = "New chat";

#[component]
pub fn ChatBar() -> impl IntoView {
    let cockpit = use_cockpit();
    let open = RwSignal::new(false);
    let root = NodeRef::<html::Div>::new();
    let trigger = NodeRef::<html::Button>::new();
    let panel = NodeRef::<html::Div>::new();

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
        let Ok(items) = panel.query_selector_all("button") else {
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
    let list = move || {
        let sessions = cockpit.sessions.get();
        let current = cockpit.route.with(|route| route.session.clone());
        if let (None, error) = (&sessions.value, &sessions.error) {
            let text = error
                .clone()
                .unwrap_or_else(|| "Loading chats\u{2026}".into());
            return view! { <p class="picker-note">{text}</p> }.into_any();
        }
        let list = sessions.value.unwrap_or_default();
        let unsent = unsent(&list, drafts::sessions(&folder()));
        if list.is_empty() && unsent.is_empty() {
            return view! { <p class="picker-note">"No earlier chats in this folder."</p> }
                .into_any();
        }
        let unsent = unsent.into_iter().map(|id| {
            let is_current = current.as_ref() == Some(&id);
            let text = drafts::get(&id);
            let title = text.trim().lines().next().unwrap_or("Image").to_owned();
            view! {
                <li>
                    <button
                        type="button"
                        class="session"
                        aria-current=is_current.then_some("true")
                        on:click=move |_| untrack(|| choose(id.clone()))
                    >
                        <span class="session-title">{title}</span>
                        <span class="session-meta"><span class="tag">"Not sent"</span></span>
                    </button>
                </li>
            }
        });
        let unsent = unsent.collect_view();
        let rows = list.into_iter().map(|session| {
            let is_current = current.as_ref() == Some(&session.session_id);
            let id = session.session_id.clone();
            view! {
                <li>
                    <button
                        type="button"
                        class="session"
                        aria-current=is_current.then_some("true")
                        on:click=move |_| untrack(|| choose(id.clone()))
                    >
                        <span class="session-title">{session.title}</span>
                        <span class="session-meta">
                            {session.waiting.then(|| view! {
                                <span class="needs-answer">"Waits for your answer"</span>
                            })}
                            {(session.running && !session.waiting).then(|| view! {
                                <span class="tag is-marked"><Mascot />"Working"</span>
                            })}
                            {session.flag.filter(|_| !session.running).map(|flag| view! {
                                <span class="tag is-marked"><Flag flag=flag />{if flag == RunFlag::Finished { "Finished" } else { "Failed" }}</span>
                            })}
                            {session.open_elsewhere.then(|| view! { <span class="tag">"Open elsewhere"</span> })}
                            <span>{move || age(cockpit.now.get(), session.updated_at_ms)}</span>
                            <span>{plural(session.message_count, "message")}</span>
                        </span>
                    </button>
                </li>
            }
        });
        view! { <ul>{unsent}{rows.collect_view()}</ul> }.into_any()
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
                    if !open.get_untracked() {
                        cockpit.refresh_sessions();
                    }
                    open.update(|open| *open = !*open);
                }
            >
                <span class="visually-hidden">"Chat: "</span>
                <span class="picker-title">{title}</span>
                <Show when=others_wait>
                    <span class="visually-hidden">"Another chat here waits for your answer"</span>
                </Show>
                <Icon glyph=Glyph::Chevron />
            </button>
            <ChangesButton />
            <span class="spacer"></span>
            <button type="button" class="button new-chat" title="New chat" on:click=move |_| cockpit.new_chat()>
                <Icon glyph=Glyph::Plus /><span>"New chat"</span>
            </button>
            <Show when=move || open.get()>
                <div class="picker" node_ref=panel role="group" aria-label="Chats in this folder">{list}</div>
            </Show>
        </div>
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
