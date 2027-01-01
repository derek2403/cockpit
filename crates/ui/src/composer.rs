//! The prompt box.

use leptos::ev;
use leptos::prelude::*;
use protocol::{Agent, LiveMessage};

use crate::agent::{AgentMark, agent_name};
use crate::ask::Questions;
use crate::attachments::{self, AttachButton, AttachmentTray, Attachments};
use crate::btw;
use crate::chat::{Aim, Chat, Phase, Wanted};
use crate::dom::{media, now_ms};
use crate::format::{duration, plural};
use crate::icons::{Glyph, Icon};
use crate::mention::{MentionList, Mentions, utf16_len};
use crate::panel::{LimitIndicators, Setup, use_side};
use crate::quick::{QuickPrompts, ShowQuickPrompts, first_words};
use crate::state::use_cockpit;
use crate::voice::{self, DictateButton, VoiceRow};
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

    /// For a chat that is no more.
    pub fn forget(folder: &str, session: &str) {
        super::attachments::forget(session);
        set(folder, session, "");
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

/// Unread messages go before what has been written since.
fn put_back(unread: &[LiveMessage], draft: &str) -> String {
    let texts = unread.iter().map(|message| message.text.trim());
    let parts = texts.chain([draft]).filter(|text| !text.trim().is_empty());
    parts.collect::<Vec<_>>().join("\n\n")
}

/// Between two sends of the same quick prompt, or a double click would send one twice.
const QUICK_PAUSE_MS: u64 = 800;

/// What Claude has not read yet, and what can still be done about it.
#[component]
fn Waiting(chat: Chat) -> impl IntoView {
    let messages = chat.waiting;
    let row = move |message: LiveMessage| {
        let id = StoredValue::new(message.id.clone());
        let urgent = message.was.is_some();
        let state = if urgent { "Sending now" } else { "Waiting" };
        let to = message.to.as_ref().and(message.to_title.as_ref());
        let label = match to.filter(|title| !title.is_empty()) {
            Some(title) => format!("{state}, to {}: ", first_words(title, 30)),
            None => format!("{state}: "),
        };
        let count = message.images.len() as u32;
        let images = (count > 0)
            .then(|| view! { <span class="muted">" + " {plural(count, "image")}</span> });
        let text = message.text.clone();
        let title = text.clone();
        let rests = Memo::new(move |_| {
            let is_wanted = |id: &String| chat.wanted.with(|wanted| wanted.contains_key(id));
            !chat.connected.get() || id.with_value(is_wanted)
        });
        // What is being sent clears the box once it has arrived.
        let edit_rests = move || rests.get() || chat.sending.get();
        let change = move |wanted: Wanted| chat.change_waiting(id.get_value(), wanted);
        view! {
            <li class="waiting-row">
                <span class="waiting-text" title=title><span class="muted">{label}</span>{text}{images}</span>
                <Show when=move || chat.can_change.get()>
                    <button type="button" class="icon-button" aria-label="Remove this message" title="Remove" disabled=rests on:click=move |_| change(Wanted::Remove)>
                        <Icon glyph=Glyph::Trash />
                    </button>
                    {
                        let message = message.clone();
                        view! {
                            <button type="button" class="icon-button" aria-label="Edit this message" title="Edit" disabled=edit_rests on:click=move |_| change(Wanted::Edit(message.clone()))>
                                <Icon glyph=Glyph::Pencil />
                            </button>
                        }
                    }
                    <button type="button" class="icon-button" aria-label="Send this message now" title="Send now" disabled=move || urgent || rests.get() on:click=move |_| change(Wanted::SendNow)>
                        <Icon glyph=Glyph::Send />
                    </button>
                </Show>
            </li>
        }
    };
    view! {
        <Show when=move || messages.with(|messages| !messages.is_empty())>
            <ul class="waiting" aria-label="Waiting messages">
                <For each=move || messages.get() key=|message| message.id.clone() children=row />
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
    let draft = RwSignal::new(drafts::get(&session));
    let name = StoredValue::new(folder.clone());
    let images = Attachments::new(&folder, &session);
    let asks = Memo::new(move |_| draft.with(|draft| btw::question(draft).is_some()));
    let dictated = RwSignal::new(Vec::<String>::new());
    let place = StoredValue::new((folder, session));
    let field = chat.field;

    let write = move |text: String| {
        place.with_value(|(folder, session)| drafts::set(folder, session, &text));
        draft.set(text);
    };
    let setup = Setup::new(cockpit, chat.codex.into());
    let menu =
        crate::commands::Menu::new(chat, setup, name.get_value(), draft, Callback::new(write));
    let mentions =
        place.with_value(|(folder, _)| Mentions::new(field, Callback::new(write), folder));
    let spoken = cockpit.voice;
    place.with_value(|(_, session)| {
        let insert = Callback::new(move |text| dictated.update(|texts| texts.push(text)));
        spoken.attach(session, insert);
    });
    on_cleanup(move || {
        let waiting = dictated.try_update(std::mem::take).unwrap_or_default();
        place.with_value(|(folder, session)| spoken.detach(cockpit, folder, session, waiting));
    });
    let is_dictating = Memo::new(move |_| place.with_value(|(_, s)| spoken.is_busy(s)));
    let take_dictated = move |text: String| {
        let value = draft.get_untracked();
        let Some(field) = field.get_untracked() else {
            let (at, text) = voice::fitted(&value, u32::MAX, &text);
            return write([&value[..at], &text].concat());
        };
        // It may not show yet that the box was cleared.
        if field.value() != value {
            field.set_value(&value);
        }
        let is_focused = document().active_element().as_ref() == Some(&field);
        let end = place.with_value(|(_, session)| spoken.end_in(session, &value));
        let cursor = end.filter(|_| !is_focused).unwrap_or_else(|| {
            let cursor = field.selection_end().ok().flatten();
            cursor.unwrap_or(u32::MAX)
        });
        let (at, text) = voice::fitted(&value, cursor, &text);
        // On a touch screen the focus would bring up the keyboard.
        let may_focus = !media("(pointer: coarse)") && voice::has_no_other_focus();
        if (is_focused || may_focus) && mentions.insert(at, &text) {
            // The cursor is behind it now, and goes where the user moves it.
            return place.with_value(|(_, session)| spoken.forget_end(session));
        }
        write([&value[..at], &text, &value[at..]].concat());
        let end = utf16_len(&value[..at]) + utf16_len(&text);
        place.with_value(|(_, session)| spoken.ended(session, draft.get_untracked(), end));
    };
    // What is on its way is a quick prompt, so what is in the box stays there.
    let is_quick = chat.keep_draft;
    let last_quick = StoredValue::new((String::new(), 0_u64));
    // The text stays in the box until the daemon confirms the prompt, so a rejection
    // or a lost connection cannot lose it.
    Effect::new(move |seen: Option<u32>| {
        let sent = chat.accepted.get() + chat.delivered.get();
        if seen.is_some_and(|seen| seen != sent) {
            if !is_quick.get_value() {
                write(String::new());
                images.accepted();
            }
            chat.note.set(None);
        }
        let unread = chat.unread.get();
        if !unread.is_empty() {
            chat.unread.set(Vec::new());
            write(put_back(&unread, &draft.get_untracked()));
            images.put_back(unread.into_iter().flat_map(|m| m.images).collect());
            chat.note
                .set(Some("The run ended before this was read".into()));
        }
        // Not before the box has been cleared for what was sent.
        if !chat.sending.get() && dictated.with(|texts| !texts.is_empty()) {
            let texts = dictated.try_update(std::mem::take).unwrap_or_default();
            texts.into_iter().for_each(take_dictated);
        }
        sent
    });
    Effect::new(move || {
        let back = chat.to_edit.get();
        if back.is_empty() {
            return;
        }
        chat.to_edit.set(Vec::new());
        let to = back.iter().rev().find_map(|message| {
            let key = message.to.clone()?;
            let title = message.to_title.clone().unwrap_or_default();
            Some(Aim { key, title })
        });
        if let Some(to) = to.filter(|to| untrack(|| chat.reaches(&to.key))) {
            chat.aim.set(Some(to));
        }
        write(put_back(&back, &draft.get_untracked()));
        images.put_back(back.into_iter().flat_map(|m| m.images).collect());
        if let Some(field) = field.get_untracked() {
            let _ = field.focus();
        }
    });
    Effect::new(move || {
        let Some(command) = chat.insert.get() else {
            return;
        };
        chat.insert.set(None);
        write(format!("{command} {}", draft.get_untracked().trim_start()));
        if let Some(field) = field.get_untracked() {
            let _ = field.focus();
        }
    });
    Effect::new(move || {
        let note = name.with_value(|folder| {
            let runs = cockpit.runs;
            runs.take_note(folder, &draft.get_untracked())
        });
        let Some(text) = note else { return };
        write(text);
        if let Some(field) = field.get_untracked() {
            let _ = field.focus();
        }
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
            // Measuring at auto height can move a long draft back to the first line.
            let scroll = field.scroll_top();
            let end = field.selection_end().ok().flatten() == Some(field.text_length());
            let style = web_sys::HtmlElement::style(&field);
            let _ = style.set_property("height", "auto");
            let _ = style.set_property("height", &format!("{}px", field.scroll_height()));
            field.set_scroll_top(if end { field.scroll_height() } else { scroll });
        }
    });

    let connected = move || online.get() && chat.connected.get();
    let blocked = move || chat.elsewhere.get() && !chat.running.get();
    let is_free = move || {
        connected()
            && !blocked()
            && !chat.sending.get()
            && !chat.stopping.get()
            && !chat.is_fetching()
            && aimed_well()
            && chat.phase.get() != Phase::Loading
    };
    let can_send = move || is_free() && images.can_send(draft.with(|text| !text.trim().is_empty()));
    let deliver = move |text: String, images: Vec<String>, quick: bool| {
        is_quick.set_value(quick);
        if text.trim() == "/clear" && images.is_empty() {
            if !quick {
                write(String::new())
            }
            cockpit.new_chat(if chat.codex.get_untracked() {
                Agent::Codex
            } else {
                Agent::Claude
            });
            return;
        }
        if chat.running.get_untracked() {
            let to = chat.aim.get_untracked().map(|aim| aim.key);
            chat.message(text, images, to);
        } else {
            chat.send(text, images);
        }
    };
    // The rest of the text is still to come.
    let can_submit = move || !is_dictating.get() && (asks.get() || can_send());
    let submit = move || {
        if is_dictating.get_untracked() {
            place.with_value(|(_, session)| spoken.done(cockpit, session));
            return;
        }
        // First of all, so that a side question never goes into the chat.
        if untrack(|| asks.get()) {
            let question = draft.get_untracked();
            write(String::new());
            side.btw
                .open_with(btw::question(&question).unwrap_or_default());
            return;
        }
        if draft.with_untracked(|text| text.trim() == "/") {
            menu.reset();
            if let Some(field) = field.get_untracked() {
                let _ = field.focus();
            }
            return;
        }
        if let Some(section) = menu.setting() {
            if !untrack(|| setup.offers(section)) {
                chat.note.set(Some(
                    "This setting is not available for the current model.".into(),
                ));
                return;
            }
            images.hold();
            write(String::new());
            chat.note.set(None);
            side.show_section(section);
            return;
        }
        if untrack(can_send)
            && let Some(images) = images.take()
        {
            deliver(draft.get_untracked(), images, false);
        }
    };
    let send_quick = move |text: String| {
        if let Some(question) = btw::question(&text) {
            side.btw.open_with(question);
            return true;
        }
        // The second of two quick taps, even if the first has arrived by now.
        let is_again = last_quick.with_value(|(last, at)| {
            *last == text && now_ms().saturating_sub(*at) < QUICK_PAUSE_MS
        });
        if is_again || chat.sending.get_untracked() {
            return true;
        }
        let is_free = untrack(is_free);
        if is_free {
            last_quick.set_value((text.clone(), now_ms()));
            deliver(text, Vec::new(), true);
        }
        is_free
    };
    images.on_ready(move || {
        // Somebody who goes on dictating has not finished the message after all.
        if !is_dictating.get_untracked() {
            submit();
        }
    });
    let on_keydown = move |event: ev::KeyboardEvent| {
        // 229 is how Safari reports the Enter that ends an IME composition.
        let composing = event.is_composing() || event.key_code() == 229;
        if !composing && (menu.key(&event) || mentions.on_key(&event)) {
            return;
        }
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
            format!("Reconnecting to {}\u{2026}", crate::host::current().name)
        } else if chat.stopping.get() {
            "Stopping\u{2026}".into()
        } else if chat.questions.with(|open| !open.is_empty()) {
            "Waiting for your answer".into()
        } else if chat.running.get() {
            // The line at the end of the chat says what Claude does.
            String::new()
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

    let status = Memo::new(move |_| status());
    let tasks = Memo::new(move |_| chat.working.with(|tasks| headline(tasks)));
    let untrusted = Memo::new(move |_| {
        cockpit.folders.with(|folders| {
            let folder = folders.value.as_ref()?.iter();
            let folder = name.with_value(|name| folder.clone().find(|f| f.name == *name))?;
            Some(!folder.trusted)
        }) == Some(true)
    });
    let plans =
        Memo::new(move |_| cockpit.plans_first() || cockpit.choice.with(|choice| choice.plan));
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
    let refocus = Callback::new(move |()| {
        let may_focus = !media("(pointer: coarse)") && voice::has_no_other_focus();
        if let Some(field) = field.get_untracked().filter(|_| may_focus) {
            let _ = field.focus();
        }
    });
    let has_draft = move || draft.with(|text| !text.trim().is_empty()) || !images.is_empty();
    let no_images = Signal::derive(move || blocked() || untrusted.get());

    let agent = Memo::new(move |_| {
        if chat.codex.get() {
            Agent::Codex
        } else {
            Agent::Claude
        }
    });
    view! {
        <form class="composer" aria-label="Message" on:submit=move |event| { event.prevent_default(); submit() }>
            <div class="composer-extras">
                <Show when=move || chat.rejected.with(Option::is_some)>
                    <div class="error-box" role="alert">
                        <Icon glyph=Glyph::Alert />
                        <span>{move || chat.rejected.get()}
                            <Show when=move || !connected()><crate::host::PeerLink /></Show>
                        </span>
                        <button type="button" class="icon-button" aria-label="Dismiss" on:click=move |_| chat.rejected.set(None)>
                            <Icon glyph=Glyph::Close />
                        </button>
                    </div>
                </Show>
                // Always there, so that nothing moves when work starts and ends.
                <div class="activity">
                    <span class="time" role="status">{status}<crate::host::OfflineLink /></span>
                    <Show when=move || tasks.with(|text| !text.is_empty())>
                        <button type="button" class="more running-tasks" title="Show them in the panel" on:click=move |_| side.show_tasks()>
                            <span>{tasks}</span>
                            <Icon glyph=Glyph::Chevron />
                        </button>
                    </Show>
                </div>
                <Show when=blocked>
                    <p class="elsewhere" id="elsewhere">
                        {move || if chat.codex.get() { format!("This chat is open in Codex elsewhere on {}.", crate::host::current().name) } else { "This chat is open in another Claude Code window.".to_owned() }}
                        " Close it there to continue here, or start a new chat."
                    </p>
                </Show>
                <crate::schedule::ContinueAtReset chat=chat />
                <AttachmentTray images=images disabled=no_images />
                <Show when=move || !untrusted.get() fallback=move || view! {
                    // A session elsewhere can ask all the same.
                    <Questions chat=chat />
                    <TrustPanel folder=name codex=chat.codex />
                }>
                    <Waiting chat=chat />
                    <QuickPrompts
                        field=field
                        on_send=send_quick
                        on_text=write
                        disabled=Signal::derive(move || blocked() || chat.sending.get())
                    />
                    <Questions chat=chat />
                </Show>
            </div>
            <Show when=move || !untrusted.get()>
                <div class="composer-box" class:is-blocked=blocked class:is-plan=plans>
                    <MentionList mentions=mentions />
                    <crate::commands::CommandList menu=menu />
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
                    // iOS has its own way, but it is easily missed. Shown on phones only.
                    <div class="keyboard-down">
                        <button type="button" class="icon-button" aria-label="Close the keyboard" title="Close the keyboard" on:click=move |_| {
                            if let Some(field) = field.get_untracked() {
                                let _ = field.blur();
                            }
                        }>
                            <Icon glyph=Glyph::Chevron />
                        </button>
                    </div>
                    <textarea
                        node_ref=field
                        rows="1"
                        aria-label=move || format!("Message to {}", title().unwrap_or_else(|| if chat.codex.get() { "Codex".into() } else { "Claude".into() }))
                        aria-describedby=move || blocked().then_some("elsewhere")
                        placeholder=move || if let Some(title) = title() {
                            format!("Message {title}\u{2026}")
                        } else {
                            match (blocked(), chat.running.get(), plans.get()) {
                                (true, ..) if chat.codex.get() => "Open in Codex elsewhere",
                                (true, ..) => "Open in Claude Code elsewhere",
                                (_, true, _) if chat.codex.get() => "Message Codex while it works…",
                                (_, true, _) => "Message Claude while it works\u{2026}",
                                (.., true) => "Describe what to plan\u{2026}",
                                _ if chat.codex.get() => "Ask Codex…",
                                _ => "Ask Claude Code\u{2026}",
                            }.into()
                        }
                        enterkeyhint="send"
                        prop:value=draft
                        disabled=blocked
                        readonly=move || chat.sending.get()
                        aria-autocomplete="list"
                        aria-controls=move || menu.id().or_else(||mentions.list_id())
                        aria-activedescendant=move || menu.active().or_else(||mentions.active_id())
                        on:input=move |event| {
                            write(event_target_value(&event));
                            menu.reset();
                            mentions.on_input(&event);
                        }
                        on:keydown=on_keydown
                        on:keyup=move |_| mentions.moved()
                        on:focus=move |_| {
                            menu.reset();
                            place.with_value(|(_, session)| spoken.forget_end(session));
                        }
                        on:click=move |_| mentions.moved()
                        on:blur=move |_| { mentions.close(); menu.close(); }
                    ></textarea>
                    {place.with_value(|(folder, session)| view! {
                        <VoiceRow folder=folder.clone() session=session.clone() disabled=no_images on_close=refocus />
                    })}
                    <div class="composer-foot">
                        <AttachButton images=images disabled=no_images />
                        {place.with_value(|(folder, session)| view! {
                            <DictateButton folder=folder.clone() session=session.clone() disabled=no_images />
                        })}
                        <button
                            type="button"
                            class="run-options"
                            title="Model, effort, plan mode and limits"
                            aria-label=move || format!("Session settings: {}, {}, {}", agent_name(agent.get()), setup.model_now.get(), setup.effort_now.get())
                            aria-controls="side"
                            aria-expanded=move || side.is_open().to_string()
                            on:click=move |_| side.toggle()
                        >
                            <span class="run-icon"><Icon glyph=Glyph::Settings /></span>
                            {move || view! { <AgentMark agent=agent.get() /> }}
                            <span class="run-label">
                                <b>{move || agent_name(agent.get())}</b>
                                <span class="run-model">{setup.model_now}</span>
                                <Show when=move || setup.effort_now.with(|effort| effort != "Default")>
                                    <span class="run-effort">{setup.effort_now}</span>
                                </Show>
                            </span>
                            <Show when=move || setup.has_fast.get() && cockpit.choice.with(|o| o.fast)>
                                <span class="run-plan">"Fast"</span>
                            </Show>
                            {move || plans.get().then(|| view! { <span class="run-plan">"Plan mode"</span> })}
                            <span class="run-chevron"><Icon glyph=Glyph::Chevron /></span>
                        </button>
                        <span class="hint"><kbd>"Enter"</kbd> " sends, " <kbd>"Shift Enter"</kbd> " adds a line"</span>
                        <LimitIndicators />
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
fn TrustPanel(folder: StoredValue<String>, codex: RwSignal<bool>) -> impl IntoView {
    let cockpit = use_cockpit();
    view! {
        <div class="trust" role="group" aria-label="Trust this folder">
            <p>
                {move || if codex.get() { "Codex" } else { "Claude" }} " can run commands and this project's hooks here. "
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
            was: None,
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
