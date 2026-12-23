//! The prompt box.

use leptos::ev;
use leptos::html;
use leptos::prelude::*;

use crate::chat::{Chat, Phase};
use crate::dom::storage;
use crate::format::duration;
use crate::icons::{Glyph, Icon};

#[component]
pub fn Composer(
    chat: Chat,
    session: String,
    elsewhere: Signal<bool>,
    online: Signal<bool>,
) -> impl IntoView {
    let key = StoredValue::new(format!("deck.draft.{session}"));
    let draft = RwSignal::new(storage::get(&key.get_value()).unwrap_or_default());
    let field = NodeRef::<html::Textarea>::new();

    let write = move |text: String| {
        storage::set(&key.get_value(), &text);
        draft.set(text);
    };
    // The text stays in the box until the daemon confirms the prompt, so a rejection
    // or a lost connection cannot lose it.
    Effect::new(move |seen: Option<u32>| {
        let accepted = chat.accepted.get();
        if seen.is_some_and(|seen| seen != accepted) {
            write(String::new());
        }
        accepted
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
    let blocked = move || elsewhere.get() && !chat.running.get();
    let can_send = move || {
        connected()
            && !blocked()
            && !chat.sending.get()
            && chat.phase.get() != Phase::Loading
            && draft.with(|text| !text.trim().is_empty())
    };
    let submit = move || {
        if !untrack(|| chat.running.get()) && untrack(can_send) {
            chat.send(draft.get_untracked());
        }
    };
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
            "Claude is working\u{2026}".into()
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
            <Show when=blocked>
                <p class="elsewhere" id="elsewhere">
                    "This session is open in another Claude Code window. Close it there to continue here, or start a new chat."
                </p>
            </Show>
            <div class="composer-box" class:is-blocked=blocked>
                <textarea
                    node_ref=field
                    rows="1"
                    aria-label="Message to Claude"
                    aria-describedby=move || blocked().then_some("elsewhere")
                    placeholder=move || if blocked() { "Open elsewhere" } else { "Ask Claude Code\u{2026}" }
                    enterkeyhint="send"
                    prop:value=draft
                    disabled=blocked
                    readonly=move || chat.sending.get()
                    on:input=move |event| write(event_target_value(&event))
                    on:keydown=on_keydown
                ></textarea>
                <button
                    type="button"
                    class="send"
                    class:is-stop=move || chat.running.get()
                    aria-label=move || if chat.running.get() { "Stop" } else { "Send" }
                    title=move || if chat.running.get() { "Stop" } else { "Send" }
                    disabled=move || if chat.running.get() { chat.stopping.get() || !connected() } else { !can_send() }
                    on:click=on_button
                >
                    {move || {
                        let glyph = if chat.running.get() { Glyph::Stop } else { Glyph::Send };
                        view! { <Icon glyph=glyph /> }
                    }}
                </button>
            </div>
            <div class="composer-foot">
                <span role="status">{status}</span>
                <span class="hint"><kbd>"Enter"</kbd> " sends, " <kbd>"Shift Enter"</kbd> " adds a line"</span>
            </div>
        </form>
    }
}
