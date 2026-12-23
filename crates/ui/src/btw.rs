//! `/btw`: a side question about the chat, also while Claude works. The answer shows above
//! the prompt box until it is closed, and neither it nor the question enters the chat.

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::SideQuestion as Question;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{AbortController, Element};

use crate::api::{self, Failure};
use crate::chat::on_copy_click;
use crate::copy::CopyButton;
use crate::dom::{listen, sleep};
use crate::icons::{Glyph, Icon};
use crate::markdown;
use crate::state::{Cockpit, use_cockpit};

const COMMAND: &str = "/btw";
/// The daemon gives up earlier and says so.
const TIMEOUT_MS: u32 = 135_000;

/// The question in a draft like `/btw why?`, which is empty right after the command.
/// `None` for any other draft.
pub fn question(draft: &str) -> Option<&str> {
    let draft = draft.trim();
    // An iPad may write it in capitals.
    let command = draft.get(..COMMAND.len())?;
    let rest = &draft[COMMAND.len()..];
    let is_command = command.eq_ignore_ascii_case(COMMAND)
        && (rest.is_empty() || rest.starts_with(char::is_whitespace));
    is_command.then(|| rest.trim_start())
}

/// Turns a draft into a side question.
fn as_question(draft: &str) -> String {
    match question(draft) {
        Some("") => format!("{COMMAND} "),
        Some(_) => draft.to_owned(),
        None => format!("{COMMAND} {}", draft.trim_start()),
    }
}

#[derive(Clone, PartialEq)]
enum Stage {
    Waiting,
    Answered(String),
    Failed(String),
}

/// The side question of the chat on screen.
#[derive(Clone, Copy)]
pub struct Btw {
    cockpit: Cockpit,
    /// Folder and session.
    place: StoredValue<(String, String)>,
    asked: RwSignal<Option<String>>,
    stage: RwSignal<Stage>,
    request: StoredValue<Option<AbortController>, LocalStorage>,
    /// Changes with every question and when one is closed; late answers are dropped.
    turn: StoredValue<u32>,
}

impl Btw {
    pub fn new(folder: &str, session: &str) -> Self {
        let btw = Self {
            cockpit: use_cockpit(),
            place: StoredValue::new((folder.to_owned(), session.to_owned())),
            asked: RwSignal::new(None),
            stage: RwSignal::new(Stage::Waiting),
            request: StoredValue::new_local(None),
            turn: StoredValue::new(0),
        };
        on_cleanup(move || btw.stop());
        btw
    }

    /// Replaces an earlier question. The daemon stops working on one that is given up.
    pub fn ask(self, question: String) {
        self.stop();
        let Ok(controller) = AbortController::new() else {
            return;
        };
        let signal = controller.signal();
        self.request.set_value(Some(controller.clone()));
        self.asked.set(Some(question.clone()));
        self.stage.set(Stage::Waiting);
        let turn = self.turn.get_value();
        let settings = self.cockpit.settings.get_value();
        let (folder, session) = self.place.get_value();
        spawn_local(async move {
            let question = Question { folder, question };
            let answer = api::side_question(&settings, &session, &question, &signal).await;
            if self.turn.try_get_value() == Some(turn) {
                self.stage.set(match answer {
                    Ok(answer) => Stage::Answered(answer.text),
                    Err(Failure::NotFound) => Stage::Failed(
                        "The daemon on this Mac is too old for side questions.".into(),
                    ),
                    Err(failure) => Stage::Failed(failure.message()),
                });
            }
        });
        spawn_local(async move {
            sleep(TIMEOUT_MS).await;
            controller.abort();
        });
    }

    fn stop(self) {
        let _ = self.turn.try_update_value(|turn| *turn += 1);
        let request = self.request.try_update_value(Option::take).flatten();
        if let Some(request) = request {
            request.abort();
        }
    }

    fn close(self) {
        self.stop();
        self.asked.set(None);
    }
}

/// The question and its answer, right above the prompt box. Goes inside of that box and
/// lies over the chat, so that nothing on the page moves.
#[component]
pub fn SideQuestion(btw: Btw, field: NodeRef<html::Textarea>) -> impl IntoView {
    view! {
        <Show when=move || btw.asked.with(Option::is_some)>
            <Panel btw=btw field=field />
        </Show>
    }
}

#[component]
fn Panel(btw: Btw, field: NodeRef<html::Textarea>) -> impl IntoView {
    // Only for the keyboard: on an iPad the focus would bring up the one on the screen.
    let close_by_key = move || {
        btw.close();
        if let Some(field) = field.get_untracked() {
            let _ = field.focus();
        }
    };
    listen(&document(), "keydown", move |event| {
        let event: web_sys::KeyboardEvent = event.unchecked_into();
        let target = event.target().and_then(|t| t.dyn_into::<Element>().ok());
        // Not that of a dialog, the terminal or the side panel.
        let is_ours = target.is_some_and(|target| {
            target.matches("body") == Ok(true) || matches!(target.closest(".composer"), Ok(Some(_)))
        });
        if event.key() == "Escape" && is_ours && !event.is_composing() {
            event.prevent_default();
            event.stop_propagation();
            close_by_key();
        }
    });
    let on_close = move |event: ev::MouseEvent| {
        if event.detail() == 0 {
            close_by_key();
        } else {
            btw.close();
        }
    };
    let ask_again = move |_| {
        if let Some(question) = btw.asked.get_untracked() {
            btw.ask(question);
        }
    };

    view! {
        <section class="btw" aria-label="Side question">
            // The buttons leave the focus, and with it the keyboard of an iPad, where it is.
            <div class="btw-head" on:mousedown=|event| event.prevent_default()>
                <span class="btw-label">"Side question, not part of the chat"</span>
                {move || match btw.stage.get() {
                    Stage::Answered(text) => Some(view! { <CopyButton text=text label="Copy the answer" /> }),
                    _ => None,
                }}
                <button type="button" class="icon-button" aria-label="Close the side question" title="Close (Esc)" on:click=on_close>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <div class="btw-body" tabindex="0" role="region" aria-label="Question and answer">
                <p class="btw-question">{move || btw.asked.get()}</p>
                <div aria-live="polite" on:click=on_copy_click>
                    {move || match btw.stage.get() {
                        Stage::Waiting => view! {
                            <p class="btw-waiting">
                                <i class="dot is-running" aria-hidden="true"></i>
                                "Claude is answering\u{2026}"
                            </p>
                        }
                        .into_any(),
                        Stage::Answered(text) => view! {
                            <div class="markdown" inner_html=markdown::to_html(&text)></div>
                        }
                        .into_any(),
                        Stage::Failed(reason) => view! {
                            <div class="error-box"><span>{reason}</span></div>
                            <button type="button" class="button is-small" on:mousedown=|event| event.prevent_default() on:click=ask_again>
                                "Ask again"
                            </button>
                        }
                        .into_any(),
                    }}
                </div>
            </div>
        </section>
    }
}

/// Puts `/btw` in front of the draft. `on_text` receives the new text of `field`.
#[component]
pub fn BtwButton(
    field: NodeRef<html::Textarea>,
    #[prop(into)] on_text: Callback<String>,
    disabled: Signal<bool>,
) -> impl IntoView {
    let on_click = move |_| {
        let Some(field) = field.get_untracked() else {
            return;
        };
        let text = as_question(&field.value());
        let end = text.encode_utf16().count() as u32;
        // It cannot be typed in while the chat is open elsewhere, but this may be asked.
        field.set_disabled(false);
        field.set_value(&text);
        on_text.run(text);
        let _ = field.focus();
        let _ = field.set_selection_range(end, end);
    };
    view! {
        <button
            type="button"
            class="btw-button"
            title="Ask a side question about this chat, also while Claude works. It stays out of the chat."
            disabled=disabled
            on:click=on_click
        >
            "btw"
            <span class="visually-hidden">": ask a side question"</span>
        </button>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_questions() {
        for (draft, expected) in [
            ("/btw why?", Some("why?")),
            ("  /BTW\nwhy\nnot ", Some("why\nnot")),
            ("/btw", Some("")),
            ("/btw ", Some("")),
            ("/btwice", None),
            ("so /btw why", None),
            ("btw why", None),
            ("/bt\u{e9}", None),
            ("", None),
        ] {
            assert_eq!(question(draft), expected, "{draft:?}");
        }
        for (draft, expected) in [
            ("", "/btw "),
            ("/btw", "/btw "),
            ("why", "/btw why"),
            ("/btw why ", "/btw why "),
        ] {
            assert_eq!(as_question(draft), expected);
        }
    }
}
