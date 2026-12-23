//! The prompt box.

use leptos::ev;
use leptos::prelude::*;
use protocol::LiveMessage;

use crate::attachments::{self, AttachButton, AttachmentTray, Attachments};
use crate::btw::{self, Btw, BtwButton, SideQuestion};
use crate::chat::{Chat, Phase};
use crate::dom::{now_ms, storage};
use crate::format::{duration, elapsed, plural};
use crate::icons::{Glyph, Icon};
use crate::keyrow::KeyRow;
use crate::panel::{next_run, use_side};
use crate::quick::{QuickPrompts, ShowQuickPrompts, first_words};
use crate::state::use_cockpit;
use crate::working::headline;

/// Drafts live in `localStorage`, one per session. A chat that has not been sent is not
/// on the Mac, so each folder also remembers which of its sessions have a draft.
pub mod drafts {
    use crate::dom::storage;

    fn text_key(session: &str) -> String {
        format!("cockpit.draft.{session}")
    }

    fn index_key(folder: &str) -> String {
        format!("cockpit.drafts.{folder}")
    }

    pub fn get(session: &str) -> String {
        storage::get(&text_key(session)).unwrap_or_default()
    }

    /// Sessions of the folder that have a draft, the latest one first.
    pub fn sessions(folder: &str) -> Vec<String> {
        let index = storage::get(&index_key(folder)).unwrap_or_default();
        let mut sessions = parse(&index);
        sessions.retain(|session| is_draft(session, &get(session)));
        sessions
    }

    pub fn set(folder: &str, session: &str, text: &str) {
        storage::set(&text_key(session), text);
        let key = index_key(folder);
        let index = storage::get(&key).unwrap_or_default();
        let updated = update(&index, session, is_draft(session, text));
        if updated != index {
            storage::set(&key, &updated);
        }
    }

    fn is_draft(session: &str, text: &str) -> bool {
        !text.trim().is_empty() || super::attachments::drafted(session)
    }

    pub(super) fn parse(index: &str) -> Vec<String> {
        index.lines().map(str::to_owned).collect()
    }

    pub(super) fn update(index: &str, session: &str, has_draft: bool) -> String {
        let others = index.lines().filter(|id| *id != session);
        let latest = has_draft.then_some(session);
        latest
            .into_iter()
            .chain(others)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// When the run on screen began. Kept in `localStorage`, as iPadOS often discards the page
/// during a long run; the daemon does not say how long one has been going.
fn run_clock(chat: Chat, session: &str) -> RwSignal<Option<u64>> {
    let key = format!("cockpit.run.{session}");
    let started = RwSignal::new(storage::get(&key).and_then(|at| at.parse().ok()));
    let store = move |at: Option<u64>| {
        storage::set(&key, &at.map(|at| at.to_string()).unwrap_or_default());
        started.set(at);
    };
    Effect::new(move |seen: Option<u32>| {
        let accepted = chat.accepted.get();
        let over = !chat.running.get() && chat.phase.get() == Phase::Ready && chat.connected.get();
        if seen.is_some_and(|seen| seen != accepted) {
            store(Some(now_ms()));
        } else if over && started.with_untracked(Option::is_some) {
            store(None);
        }
        accepted
    });
    started
}

/// Unread messages go before what has been written since.
fn put_back(unread: &[LiveMessage], draft: &str) -> String {
    let texts = unread.iter().map(|message| message.text.trim());
    let parts = texts.chain([draft]).filter(|text| !text.trim().is_empty());
    parts.collect::<Vec<_>>().join("\n\n")
}

/// What Claude has not read yet.
#[component]
fn Waiting(messages: RwSignal<Vec<LiveMessage>>) -> impl IntoView {
    let row = |message: LiveMessage| {
        let to = message.to.map(|_| message.to_title.unwrap_or_default());
        let label = match to.filter(|title| !title.is_empty()) {
            Some(title) => format!("Waiting, to {}: ", first_words(&title, 30)),
            None => "Waiting: ".to_owned(),
        };
        let count = message.images.len() as u32;
        let images = (count > 0)
            .then(|| view! { <span class="muted">" + " {plural(count, "image")}</span> });
        view! { <li title=message.text.clone()><span class="muted">{label}</span>{message.text.clone()}{images}</li> }
    };
    view! {
        <Show when=move || messages.with(|messages| !messages.is_empty())>
            <ul class="waiting" aria-label="Not read by Claude yet">
                {move || messages.get().into_iter().map(row).collect_view()}
            </ul>
        </Show>
    }
}

#[component]
pub fn Composer(
    chat: Chat,
    folder: String,
    session: String,
    online: Signal<bool>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let side = use_side();
    side.chat.set(Some(chat));
    on_cleanup(move || {
        // The next chat may be there already.
        let _ = side.chat.try_update(|shown| {
            if shown.is_some_and(|shown| shown.entries == chat.entries) {
                *shown = None;
            }
        });
    });
    let started = run_clock(chat, &session);
    let draft = RwSignal::new(drafts::get(&session));
    let name = StoredValue::new(folder.clone());
    let images = Attachments::new(&folder, &session);
    let btw = Btw::new(&folder, &session);
    let asks = Memo::new(move |_| draft.with(|draft| btw::question(draft).is_some()));
    let place = StoredValue::new((folder, session));
    let field = chat.field;

    let write = move |text: String| {
        place.with_value(|(folder, session)| drafts::set(folder, session, &text));
        draft.set(text);
    };
    // The text stays in the box until the daemon confirms the prompt, so a rejection
    // or a lost connection cannot lose it.
    Effect::new(move |seen: Option<u32>| {
        let sent = chat.accepted.get() + chat.delivered.get();
        if seen.is_some_and(|seen| seen != sent) {
            write(String::new());
            images.accepted();
            chat.note.set(None);
        }
        let unread = chat.unread.get();
        if !unread.is_empty() {
            chat.unread.set(Vec::new());
            write(put_back(&unread, &draft.get_untracked()));
            images.put_back(unread.into_iter().flat_map(|m| m.images).collect());
            chat.note
                .set(Some("Claude ended before reading this".into()));
        }
        sent
    });
    let aimed_well = move || {
        chat.aim
            .with(|aim| aim.as_ref().is_none_or(|aim| chat.reaches(&aim.key)))
    };
    Effect::new(move || {
        if !aimed_well()
            && let Some(aim) = chat.aim.try_update(Option::take).flatten()
        {
            images.hold();
            chat.note.set(Some(format!(
                "\u{201c}{}\u{201d} has ended. This goes to Claude now.",
                aim.title
            )));
        }
    });
    Effect::new(move || {
        let text = draft.get();
        if let Some(field) = field.get() {
            // `prop:value` may not have been applied yet, and the height depends on it.
            if field.value() != text {
                field.set_value(&text);
            }
            let style = web_sys::HtmlElement::style(&field);
            let _ = style.set_property("height", "auto");
            let _ = style.set_property("height", &format!("{}px", field.scroll_height()));
        }
    });

    let connected = move || online.get() && chat.connected.get();
    let blocked = move || chat.elsewhere.get() && !chat.running.get();
    let can_send = move || {
        connected()
            && !blocked()
            && !chat.sending.get()
            && !chat.stopping.get()
            && aimed_well()
            && chat.phase.get() != Phase::Loading
            && images.can_send(draft.with(|text| !text.trim().is_empty()))
    };
    let can_ask = move || {
        online.get() && draft.with(|draft| btw::question(draft).is_some_and(|q| !q.is_empty()))
    };
    let can_submit = move || {
        if asks.get() { can_ask() } else { can_send() }
    };
    let submit = move || {
        // First of all, so that a side question never goes into the chat.
        if untrack(|| asks.get()) {
            if untrack(can_ask) {
                let question =
                    draft.with_untracked(|draft| btw::question(draft).map(str::to_owned));
                btw.ask(question.unwrap_or_default());
                write(String::new());
            }
            return;
        }
        if untrack(can_send)
            && let Some(images) = images.take()
        {
            let text = draft.get_untracked();
            if chat.running.get_untracked() {
                let to = chat.aim.get_untracked().map(|aim| aim.key);
                chat.message(text, images, to);
            } else {
                chat.send(text, images);
            }
        }
    };
    images.on_ready(submit);
    let on_keydown = move |event: ev::KeyboardEvent| {
        // 229 is how Safari reports the Enter that ends an IME composition.
        let composing = event.is_composing() || event.key_code() == 229;
        if event.key() == "Enter" && !event.shift_key() && !composing {
            event.prevent_default();
            submit();
        }
    };
    let on_button = move |_| {
        if chat.running.get_untracked() {
            chat.stop()
        } else {
            submit()
        }
    };

    let status = move || {
        if !connected() {
            "Reconnecting to the Mac\u{2026}".to_owned()
        } else if chat.stopping.get() {
            "Stopping\u{2026}".into()
        } else if chat.running.get() {
            let time = started.get().map(|at| cockpit.now.get().saturating_sub(at));
            time.map_or("Working".into(), |time| {
                format!("Working, {}", elapsed(time))
            })
        } else if chat.sending.get() {
            "Sending\u{2026}".into()
        } else {
            match chat.finished.get() {
                Some(done) if done.aborted => "Stopped".into(),
                Some(done) if done.is_error => {
                    format!("Ended with an error after {}", duration(done.duration_ms))
                }
                Some(done) => format!("Finished in {}", duration(done.duration_ms)),
                None => String::new(),
            }
        }
    };

    // For screen readers, without the seconds that would be read out one by one.
    let announced = Memo::new(move |_| {
        let status = status();
        match status.split_once(", ") {
            Some((words, _)) => words.to_owned(),
            None => status,
        }
    });
    let tasks = Memo::new(move |_| chat.working.with(|tasks| headline(tasks)));
    let untrusted = Memo::new(move |_| {
        cockpit.folders.with(|folders| {
            let folder = folders.value.as_ref()?.iter();
            let folder = name.with_value(|name| folder.clone().find(|f| f.name == *name))?;
            Some(!folder.trusted)
        }) == Some(true)
    });
    let next = Memo::new(move |_| next_run(cockpit));
    let title = move || {
        chat.aim
            .with(|aim| Some(first_words(&aim.as_ref()?.title, 40)))
    };
    let back_to_claude = move |_| {
        chat.aim.set(None);
        chat.note.set(None);
        if let Some(field) = field.get_untracked() {
            let _ = field.focus();
        }
    };
    let has_draft = move || draft.with(|text| !text.trim().is_empty()) || !images.is_empty();
    let no_images = Signal::derive(move || blocked() || untrusted.get());

    // With nothing to suggest, iPadOS has no use for the panel that it floats over the bottom
    // of the page. An on-screen keyboard keeps its help.
    let key_row = expect_context::<KeyRow>();
    Effect::new(move || {
        let plain = key_row.has_hardware();
        let Some(field) = field.get() else { return };
        for (name, value) in [
            ("autocorrect", "off"),
            ("autocapitalize", "off"),
            ("spellcheck", "false"),
        ] {
            let _ = if plain {
                field.set_attribute(name, value)
            } else {
                field.remove_attribute(name)
            };
        }
    });

    view! {
        <form class="composer" aria-label="Message" on:submit=move |event| { event.prevent_default(); submit() }>
            <Show when=move || chat.rejected.with(Option::is_some)>
                <div class="error-box" role="alert">
                    <Icon glyph=Glyph::Alert />
                    <span>{move || chat.rejected.get()}</span>
                    <button type="button" class="icon-button" aria-label="Dismiss" on:click=move |_| chat.rejected.set(None)>
                        <Icon glyph=Glyph::Close />
                    </button>
                </div>
            </Show>
            // Always there, so that nothing moves when work starts and ends.
            <div class="activity">
                <Show when=move || chat.running.get() && connected()>
                    <i class="dot is-running" aria-hidden="true"></i>
                </Show>
                <span class="time" aria-hidden="true">{status}</span>
                <span class="visually-hidden" role="status">{announced}</span>
                <Show when=move || tasks.with(|text| !text.is_empty())>
                    <button type="button" class="more running-tasks" title="Show them in the panel" on:click=move |_| side.show_tasks()>
                        {tasks}
                        <Icon glyph=Glyph::Chevron />
                    </button>
                </Show>
            </div>
            <Show when=blocked>
                <p class="elsewhere" id="elsewhere">
                    "This session is open in another Claude Code window. Close it there to continue here, or start a new chat."
                </p>
            </Show>
            <AttachmentTray images=images disabled=no_images />
            <Show when=move || !untrusted.get() fallback=move || view! { <TrustPanel folder=name /> }>
                <QuickPrompts
                    field=field
                    on_text=write
                    disabled=Signal::derive(move || blocked() || chat.sending.get())
                />
                <Waiting messages=chat.waiting />
                <div class="composer-box" class:is-blocked=blocked class:is-plan=move || next.with(|next| next.2)>
                    <SideQuestion btw=btw field=field />
                    <div class="aim" role="status">
                        {move || {
                            let to = chat.aim.get().filter(|_| !asks.get()).map(|aim| view! {
                                <span title="Claude passes it on at its next step">"To " <b>{aim.title}</b></span>
                            }.into_any());
                            let to_subagent = to.is_some();
                            let line = to.or_else(|| chat.note.get().map(|note| view! { <span>{note}</span> }.into_any()));
                            let label = if to_subagent { "Write to Claude instead" } else { "Dismiss" };
                            line.map(|line| view! {
                                {line}
                                <button type="button" class="icon-button" aria-label=label title=label on:click=back_to_claude>
                                    <Icon glyph=Glyph::Close />
                                </button>
                            })
                        }}
                    </div>
                    <textarea
                        node_ref=field
                        rows="1"
                        aria-label=move || format!("Message to {}", title().unwrap_or("Claude".into()))
                        aria-describedby=move || blocked().then_some("elsewhere")
                        placeholder=move || if let Some(title) = title() {
                            format!("Message {title}\u{2026}")
                        } else {
                            match (blocked(), chat.running.get(), next.with(|next| next.2)) {
                                (true, ..) => "Open elsewhere",
                                (_, true, _) => "Message Claude while it works\u{2026}",
                                (.., true) => "Describe what to plan\u{2026}",
                                _ => "Ask Claude Code\u{2026}",
                            }.into()
                        }
                        enterkeyhint="send"
                        prop:value=draft
                        disabled=move || blocked() && !asks.get()
                        readonly=move || chat.sending.get()
                        on:input=move |event| write(event_target_value(&event))
                        on:keydown=on_keydown
                    ></textarea>
                    <div class="composer-foot">
                        <AttachButton images=images disabled=no_images />
                        <BtwButton field=field on_text=write disabled=chat.sending.into() />
                        <button
                            type="button"
                            class="run-options"
                            title="Model, effort and plan mode"
                            aria-controls="side"
                            aria-expanded=move || side.is_open().to_string()
                            on:click=move |_| side.toggle()
                        >
                            <Icon glyph=Glyph::Settings />
                            <span class="visually-hidden">"Model: "</span>
                            <span class="run-model">{move || next.with(|next| next.0.clone())}</span>
                            {move || next.with(|next| next.1.clone()).map(|effort| view! {
                                <span class="run-extra"><span class="visually-hidden">"Effort: "</span>{effort}</span>
                            })}
                            {move || next.with(|next| next.2).then(|| view! { <span class="run-plan">"Plan mode"</span> })}
                        </button>
                        <span class="hint"><kbd>"Enter"</kbd> " sends, " <kbd>"Shift Enter"</kbd> " adds a line"</span>
                        <ShowQuickPrompts />
                        // Before the other one, so that Stop stays where it is.
                        <Show when=move || chat.running.get() && has_draft()>
                            <button type="button" class="send is-message" aria-label="Send" title="Send" disabled=move || !can_submit() on:click=move |_| submit()>
                                <Icon glyph=Glyph::Send />
                            </button>
                        </Show>
                        <button
                            type="button"
                            class="send"
                            class:is-stop=chat.running
                            aria-label=move || if chat.running.get() { "Stop" } else { "Send" }
                            title=move || if chat.running.get() { "Stop" } else { "Send" }
                            disabled=move || if chat.running.get() {
                                chat.stopping.get() || !connected()
                            } else {
                                !can_submit()
                            }
                            on:click=on_button
                        >
                            {move || {
                                let glyph = if chat.running.get() { Glyph::Stop } else { Glyph::Send };
                                view! { <Icon glyph=glyph /> }
                            }}
                        </button>
                    </div>
                </div>
            </Show>
        </form>
    }
}

/// In place of the prompt box while the daemon refuses to run Claude in this folder.
#[component]
fn TrustPanel(folder: StoredValue<String>) -> impl IntoView {
    let cockpit = use_cockpit();
    view! {
        <div class="trust" role="group" aria-label="Trust this folder">
            <p>
                "Claude can run commands and this project's hooks here. "
                <b>"Trust this folder?"</b>
            </p>
            <button type="button" class="button is-primary" on:click=move |_| cockpit.trust_folder(folder.get_value())>
                "Trust " {folder.get_value()}
            </button>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::drafts::{parse, update};
    use super::*;

    #[test]
    fn unread_messages_come_back_before_the_draft() {
        let message = |text: &str| LiveMessage {
            id: text.into(),
            text: text.into(),
            images: vec![],
            to: None,
            to_title: None,
        };
        let unread = [message("a"), message(""), message("b\n")];
        assert_eq!(put_back(&unread, " c"), "a\n\nb\n\n c");
        assert_eq!(put_back(&unread[..1], ""), "a");
    }

    #[test]
    fn draft_index() {
        let index = update("", "a", true);
        assert_eq!(parse(&index), ["a"]);
        let index = update(&index, "b", true);
        assert_eq!(parse(&index), ["b", "a"]);
        assert_eq!(update(&index, "b", true), index);
        assert_eq!(parse(&update(&index, "a", true)), ["a", "b"]);
        assert_eq!(parse(&update(&index, "b", false)), ["a"]);
        assert_eq!(update("a", "a", false), "");
        assert_eq!(update("a", "x", false), "a");
        assert!(parse("").is_empty());
    }
}
