//! Collect notes across files, scoped to the chat in which the diff was opened.
use super::{Opened, Phase, Review, is_trusted, use_cockpit};
use crate::panel::use_side;
use leptos::{ev, prelude::*};
use wasm_bindgen::JsCast;

fn location(opened: &Opened, number: u32, removed: bool) -> String {
    let mut place = format!("{}:{number}", opened.path);
    if removed {
        place.push_str(" (removed)");
    }
    if let Some(commit) = &opened.commit {
        place.push_str(&format!(" at {commit}"));
    }
    place
}

pub(super) fn select(
    event: ev::MouseEvent,
    opened: StoredValue<Opened>,
    selection: RwSignal<Option<String>>,
) {
    if selection.with_untracked(Option::is_some) {
        return;
    }
    if let Some(target) = event
        .target()
        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        && let Ok(Some(line)) = target.closest(".diff .line")
        && let Some(number) = line
            .first_element_child()
            .and_then(|i| i.text_content())
            .and_then(|s| s.parse().ok())
    {
        let removed = line.class_list().contains("is-removed");
        selection.set(Some(location(&opened.get_value(), number, removed)));
    }
}

fn message(notes: &[String]) -> String {
    format!(
        "Please address these review comments:\n\n{}",
        notes.join("\n\n")
    )
}

#[component]
pub(super) fn Notes(review: Review, selection: RwSignal<Option<String>>) -> impl IntoView {
    let cockpit = use_cockpit();
    let side = use_side();
    let notes = review.comments;
    let text = RwSignal::new(String::new());
    let pending = RwSignal::new(None::<u32>);
    let current = move || {
        let id = cockpit.route.with(|r| r.session.clone())?;
        side.chat.get().filter(|chat| chat.is_session(&id))
    };
    let cancel = move |_| {
        selection.set(None);
        text.set(String::new());
    };
    let add = move |_| {
        let Some(place) = selection.get_untracked() else {
            return;
        };
        let body = text.get_untracked();
        if body.trim().is_empty() {
            return;
        }
        notes.update(|all| all.push(format!("- {place} — {}", body.trim())));
        selection.set(None);
        text.set(String::new());
    };
    Effect::new(move || {
        let Some(sent) = pending.get() else { return };
        let Some(chat) = current() else { return };
        if chat.accepted.get() + chat.delivered.get() != sent {
            pending.set(None);
            notes.update(Vec::clear);
            review.close();
        } else if !chat.sending.get() {
            pending.set(None);
        }
    });
    let disabled = move || {
        !review.is_ready(cockpit)
            || !is_trusted(cockpit)
            || pending.get().is_some()
            || current().is_none_or(|chat| {
                chat.phase.get() != Phase::Ready
                    || chat.sending.get()
                    || (chat.elsewhere.get() && !chat.running.get())
            })
    };
    let send = move |_| {
        if untrack(disabled) {
            return;
        }
        let Some(chat) = untrack(current) else { return };
        let body = notes.with_untracked(|items| message(items));
        pending.set(Some(
            chat.accepted.get_untracked() + chat.delivered.get_untracked(),
        ));
        chat.keep_draft.set_value(true);
        if chat.running.get_untracked() {
            chat.message(body, vec![], None)
        } else {
            chat.send(body, vec![])
        }
    };
    view! {
        <Show when=move ||current().is_some()>
            <div class="diff-notes">
                <Show when=move || selection.with(Option::is_some)>
                    <strong>{move ||selection.get().unwrap_or_default()}</strong>
                    <textarea rows="2" aria-label="Line comment" placeholder="Leave a comment" prop:value=text
                        on:input=move |e|text.set(event_target_value(&e))/>
                    <div><button type="button" class="button" on:click=cancel>"Cancel"</button>
                    <button type="button" class="button is-primary" on:click=add disabled=move ||text.with(|s|s.trim().is_empty())>"Add comment"</button></div>
                </Show>
                <Show when=move || selection.with(Option::is_none)>
                    <span class="muted">"Tap a line to comment"</span>
                    <Show when=move ||!notes.with(Vec::is_empty)>
                        <ul>{move ||notes.get().into_iter().enumerate().map(|(i,n)|view!{
                            <li><span>{n}</span><button type="button" class="button is-quiet" disabled=move ||pending.get().is_some()
                            on:click=move |_|notes.update(|list|{list.remove(i);})>"Remove"</button></li>
                        }).collect_view()}</ul>
                        <div><button type="button" class="button is-primary" disabled=disabled on:click=send>
                            {move ||format!("Send {}",crate::format::plural(notes.with(Vec::len) as u32,"comment"))}
                        </button></div>
                        {move || current().and_then(|chat|chat.rejected.get()).map(|e|view!{<p role="alert">{e}</p>})}
                    </Show>
                </Show>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn send_all_comments_as_one_prompt_with_old_and_new_line_numbers() {
        let mut file = Opened {
            path: "dir/a".into(),
            commit: None,
        };
        let first = location(&file, 8, false);
        file.commit = Some("abc123".into());
        let old = location(&file, 3, true);
        assert_eq!(
            message(&[format!("- {first} — one"), format!("- {old} — two")]),
            "Please address these review comments:\n\n- dir/a:8 — one\n\n- dir/a:3 (removed) at abc123 — two"
        );
    }
}
