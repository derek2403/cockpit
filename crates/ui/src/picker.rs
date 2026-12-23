//! The bar above the chat: folder, session picker and new chat.

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{HtmlElement, Node};

use crate::composer::drafts;
use crate::dom::{copy_text, listen, sleep};
use crate::format::{age, plural};
use crate::icons::{Glyph, Icon};
use crate::state::{unsent, use_deck};

const UNTITLED: &str = "New chat";

/// Continues a chat in a terminal. The CLI leaves chats started here out of its own
/// list, so the id is needed.
fn cli_command(folder_path: &str, session: &str) -> String {
    let path = folder_path.replace('\'', r"'\''");
    format!("cd '{path}' && claude --resume {session}")
}

/// Shown once the chat exists on disk; before that there is nothing to resume.
#[component]
fn CopyCommand() -> impl IntoView {
    let deck = use_deck();
    let copied = RwSignal::new(None::<bool>);
    let command = Memo::new(move |_| {
        let route = deck.route.get();
        let session = route.session?;
        let saved = deck.sessions.with(|sessions| {
            let list = sessions.value.as_ref()?;
            list.iter().any(|s| s.session_id == session).then_some(())
        });
        saved?;
        Some(cli_command(&deck.folder_path(&route.folder?)?, &session))
    });
    let label = move || match copied.get() {
        None => "Copy CLI command",
        Some(true) => "Copied",
        Some(false) => "Copy failed",
    };
    let copy = move |_| {
        let Some(command) = command.get_untracked() else {
            return;
        };
        copy_text(command, move |done| {
            copied.try_set(Some(done));
            wasm_bindgen_futures::spawn_local(async move {
                sleep(1_500).await;
                copied.try_set(None);
            });
        });
    };
    view! {
        <Show when=move || command.with(Option::is_some)>
            <button
                type="button"
                class="button copy-command"
                title="Copy the command that continues this chat in a terminal"
                on:click=copy
            >
                {move || view! {
                    <Icon glyph=if copied.get() == Some(true) { Glyph::Check } else { Glyph::Copy } />
                }}
                <span aria-live="polite">{label}</span>
            </button>
        </Show>
    }
}

#[component]
pub fn ChatBar() -> impl IntoView {
    let deck = use_deck();
    let open = RwSignal::new(false);
    let root = NodeRef::<html::Div>::new();
    let trigger = NodeRef::<html::Button>::new();
    let panel = NodeRef::<html::Div>::new();

    let folder = move || {
        deck.route
            .with(|route| route.folder.clone())
            .unwrap_or_default()
    };
    let title = Memo::new(move |_| {
        let session = deck.route.with(|route| route.session.clone());
        deck.sessions.with(|sessions| {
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
        deck.title.set(if folder.is_empty() {
            "Claude Deck".to_owned()
        } else {
            format!("{} \u{b7} {folder}", title.get())
        });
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

    let choose = move |session: String| {
        deck.navigate(folder(), Some(session), false);
        close(true);
    };
    let list = move || {
        let sessions = deck.sessions.get();
        let current = deck.route.with(|route| route.session.clone());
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
            let title = text.trim().lines().next().unwrap_or_default().to_owned();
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
                            {session.running.then(|| view! {
                                <span class="tag is-running"><i class="running-dot"></i>"Running"</span>
                            })}
                            {session.open_elsewhere.then(|| view! { <span class="tag">"Open elsewhere"</span> })}
                            <span>{move || age(deck.now.get(), session.updated_at_ms)}</span>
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
            <span class="chatbar-folder">{folder}</span>
            <button
                type="button"
                class="picker-button"
                node_ref=trigger
                aria-haspopup="true"
                aria-expanded=move || open.get().to_string()
                on:click=move |_| {
                    if !open.get_untracked() {
                        deck.refresh_sessions();
                    }
                    open.update(|open| *open = !*open);
                }
            >
                <span class="visually-hidden">"Chat: "</span>
                <span class="picker-title">{title}</span>
                <Icon glyph=Glyph::Chevron />
            </button>
            <span class="spacer"></span>
            <CopyCommand />
            <button type="button" class="button new-chat" title="New chat" on:click=move |_| deck.new_chat()>
                <Icon glyph=Glyph::Plus /><span>"New chat"</span>
            </button>
            <Show when=move || open.get()>
                <div class="picker" node_ref=panel role="group" aria-label="Chats in this folder">{list}</div>
            </Show>
        </div>
        <Show when=move || deck.sessions.with(|s| s.value.is_some() && s.error.is_some())>
            <p class="bar-error" role="alert">{move || deck.sessions.with(|s| s.error.clone())}</p>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_survives_the_shell() {
        assert_eq!(
            cli_command("/a/it's $HOME", "7f-1"),
            r"cd '/a/it'\''s $HOME' && claude --resume 7f-1"
        );
    }
}
