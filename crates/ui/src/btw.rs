//! `/btw`: side questions about the chat, also while Claude works. They have a section of
//! their own beside the chat, and neither they nor their answers enter it.

use std::collections::HashMap;

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{SideExchange, SideQuestion as Question};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{AbortController, HtmlElement};

use crate::api::{self, Failure};
use crate::chat::on_copy_click;
use crate::copy::CopyButton;
use crate::dom::{on_resize, sleep};
use crate::icons::{Glyph, Icon};
use crate::markdown;
use crate::panel::use_side;
use crate::state::{Cockpit, Connection};

const COMMAND: &str = "/btw";
/// The daemon gives up earlier and says so.
const TIMEOUT_MS: u32 = 135_000;
/// The daemon has a limit for their size.
const MAX_EARLIER: usize = 20;
/// Closer to the end than this counts as there.
const NEAR_END: i32 = 40;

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

#[derive(Debug, Clone, PartialEq)]
enum Stage {
    Waiting,
    Answered(String),
    Failed(String),
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
struct Turn {
    id: u32,
    question: String,
    stage: Stage,
}

/// The side questions of one chat.
#[derive(Debug, Clone, Default)]
struct Thread {
    turns: Vec<Turn>,
    draft: String,
}

impl Thread {
    fn is_waiting(&self) -> bool {
        self.turns.iter().any(|turn| turn.stage == Stage::Waiting)
    }

    /// What a follow-up can refer to.
    fn earlier(&self) -> Vec<SideExchange> {
        let answered = self.turns.iter().filter_map(|turn| match &turn.stage {
            Stage::Answered(answer) => Some(SideExchange {
                question: turn.question.clone(),
                answer: answer.clone(),
            }),
            _ => None,
        });
        let answered: Vec<_> = answered.collect();
        answered[answered.len().saturating_sub(MAX_EARLIER)..].to_vec()
    }

    /// Late news about a question that was stopped or cleared is dropped.
    fn settle(&mut self, id: u32, stage: Stage) {
        let turn = self.turns.iter_mut().find(|turn| turn.id == id);
        if let Some(turn) = turn.filter(|turn| turn.stage == Stage::Waiting) {
            turn.stage = stage;
        }
    }

    fn add_to_draft(&mut self, text: &str) {
        if !self.draft.trim().is_empty() && !text.is_empty() {
            self.draft += "\n\n";
        }
        self.draft += text;
    }
}

/// Folder and session.
type Place = (String, String);

/// The side questions of all chats, as long as the page lives.
#[derive(Clone, Copy)]
pub struct Btw {
    cockpit: Cockpit,
    /// The chat whose section is open, also while another one is on screen.
    open: RwSignal<Option<Place>>,
    threads: RwSignal<HashMap<Place, Thread>>,
    requests: StoredValue<HashMap<Place, AbortController>, LocalStorage>,
    last_id: StoredValue<u32>,
    root: NodeRef<html::Aside>,
    field: NodeRef<html::Textarea>,
}

impl Btw {
    pub fn new(cockpit: Cockpit) -> Self {
        let btw = Self {
            cockpit,
            open: RwSignal::new(None),
            threads: RwSignal::default(),
            requests: StoredValue::new_local(HashMap::new()),
            last_id: StoredValue::new(0),
            root: NodeRef::new(),
            field: NodeRef::new(),
        };
        on_cleanup(move || {
            let requests = btw.requests.try_update_value(std::mem::take);
            for request in requests.unwrap_or_default().into_values() {
                request.abort();
            }
        });
        btw
    }

    /// The chat on screen.
    fn place(self) -> Option<Place> {
        self.cockpit
            .route
            .with(|route| Some((route.folder.clone()?, route.session.clone()?)))
    }

    pub fn is_open(self) -> bool {
        self.open.with(Option::is_some) && self.open.get() == self.place()
    }

    /// Forgets that it was open for a chat that is no longer on screen.
    pub fn leave(self) {
        if self.open.with(Option::is_some) && !self.is_open() {
            self.open.set(None);
        }
    }

    /// Opens the section with the cursor in its box.
    pub fn open(self) {
        let Some(place) = untrack(|| self.place()) else {
            return;
        };
        self.open.set(Some(place));
        // At once, as iPadOS brings up its keyboard only during the tap.
        if let Some(root) = self.root.get_untracked() {
            let _ = root.class_list().add_1("is-open");
        }
        if let Some(field) = self.field.get_untracked() {
            let _ = field.focus();
        }
    }

    /// Opens the section and asks. What cannot be asked now waits in its box.
    pub fn open_with(self, question: &str) {
        self.open();
        if question.is_empty() {
            return;
        }
        if untrack(|| self.can_ask()) {
            self.ask(question.to_owned());
        } else {
            self.write(|thread| thread.add_to_draft(question));
        }
    }

    /// Focuses `back`, unless the focus is somewhere else already.
    pub fn close(self, back: Option<HtmlElement>) {
        self.open.set(None);
        if let Some(back) = back {
            // Check at the time of the focus change. The user may already have
            // started typing in the composer, where a blur closes the slash menu.
            request_animation_frame(move || {
                if self.open.try_get_untracked() == Some(None)
                    && document().active_element().is_none_or(|focused| {
                        focused.matches("body") == Ok(true)
                            || matches!(focused.closest(".btw"), Ok(Some(_)))
                    })
                {
                    let _ = back.focus();
                }
            });
        }
    }

    fn read<T: Default>(self, f: impl FnOnce(&Thread) -> T) -> T {
        let place = self.place();
        self.threads
            .with(|threads| place.and_then(|place| threads.get(&place)).map(f))
            .unwrap_or_default()
    }

    fn write(self, f: impl FnOnce(&mut Thread)) {
        if let Some(place) = untrack(|| self.place()) {
            self.threads
                .update(|threads| f(threads.entry(place).or_default()));
        }
    }

    fn can_ask(self) -> bool {
        self.cockpit.connection.get() == Connection::Online && !self.read(Thread::is_waiting)
    }

    fn ask(self, question: String) {
        let (Some(place), Ok(controller)) = (untrack(|| self.place()), AbortController::new())
        else {
            return;
        };
        let signal = controller.signal();
        self.requests.update_value(|requests| {
            requests.insert(place.clone(), controller.clone());
        });
        self.last_id.update_value(|id| *id += 1);
        let id = self.last_id.get_value();
        let earlier = untrack(|| self.read(Thread::earlier));
        self.write(|thread| {
            thread.turns.push(Turn {
                id,
                question: question.clone(),
                stage: Stage::Waiting,
            });
        });
        let settings = self.cockpit.settings.get_value();
        spawn_local(async move {
            let (folder, session) = place.clone();
            let question = Question {
                folder,
                question,
                earlier,
            };
            let answer = api::side_question(&settings, &session, &question, &signal).await;
            let stage = match answer {
                Ok(answer) => Stage::Answered(answer.text),
                Err(Failure::NotFound) => {
                    Stage::Failed("cockpit on this Mac is too old for side questions.".into())
                }
                Err(failure) => Stage::Failed(failure.message()),
            };
            let _ = self.threads.try_update(|threads| {
                if let Some(thread) = threads.get_mut(&place) {
                    thread.settle(id, stage);
                }
            });
        });
        spawn_local(async move {
            sleep(TIMEOUT_MS).await;
            controller.abort();
        });
    }

    fn ask_again(self, id: u32) {
        let question = untrack(|| {
            self.read(|thread| {
                let turn = thread.turns.iter().find(|turn| turn.id == id);
                turn.map(|turn| turn.question.clone())
            })
        });
        if let Some(question) = question.filter(|_| untrack(|| self.can_ask())) {
            self.write(|thread| thread.turns.retain(|turn| turn.id != id));
            self.ask(question);
        }
    }

    /// The daemon stops working on a question whose request ends.
    fn abort(self) {
        let place = untrack(|| self.place());
        let request = self
            .requests
            .try_update_value(|requests| requests.remove(&place?))
            .flatten();
        if let Some(request) = request {
            request.abort();
        }
    }

    fn stop(self) {
        self.write(|thread| {
            for turn in &mut thread.turns {
                if turn.stage == Stage::Waiting {
                    turn.stage = Stage::Stopped;
                }
            }
        });
        self.abort();
    }

    fn clear(self) {
        self.write(|thread| thread.turns.clear());
        self.abort();
        if let Some(field) = self.field.get_untracked() {
            let _ = field.focus();
        }
    }
}

/// The section with the side questions of the chat on screen.
#[component]
pub fn SideQuestions() -> impl IntoView {
    let side = use_side();
    let btw = side.btw;
    let field = btw.field;
    let scroller = NodeRef::<html::Div>::new();
    let is_open = Memo::new(move |_| btw.is_open());
    let has_turns = Memo::new(move |_| btw.read(|thread| !thread.turns.is_empty()));
    let is_empty = move || !has_turns.get();
    let is_waiting = Memo::new(move |_| btw.read(Thread::is_waiting));
    let draft = Memo::new(move |_| btw.read(|thread| thread.draft.clone()));
    let can_ask = move || btw.can_ask() && draft.with(|draft| !draft.trim().is_empty());

    let at_end = StoredValue::new(true);
    let on_scroll = move |_| {
        if let Some(scroller) = scroller.get_untracked() {
            let end = scroller.scroll_height() - scroller.client_height();
            at_end.set_value(scroller.scroll_top() >= end - NEAR_END);
        }
    };
    // The last question while the section is open, and whether it still waits.
    let latest = Memo::new(move |_| {
        let last = btw.read(|thread| {
            let last = thread.turns.last();
            last.map(|turn| (turn.id, turn.stage == Stage::Waiting))
        });
        last.filter(|_| is_open.get())
    });
    Effect::new(move |before: Option<Option<u32>>| {
        let id = latest.get().map(|last| last.0);
        // A long answer starts at its question, a short one ends at the box.
        if id.is_some() && (before != Some(id) || at_end.get_value()) {
            request_animation_frame(move || {
                let last = scroller.get_untracked().and_then(|scroller| {
                    let last = scroller.query_selector(".btw-turn:last-child").ok()??;
                    Some((scroller, last.dyn_into::<HtmlElement>().ok()?))
                });
                if let Some((scroller, last)) = last {
                    scroller.set_scroll_top(last.offset_top() - 12);
                }
            });
        }
        id
    });
    Effect::new(move || {
        if let Some(scroller) = scroller.get() {
            let element = scroller.clone();
            on_resize(&[&scroller], move || {
                if at_end.get_value() {
                    element.set_scroll_top(element.scroll_height());
                }
            });
        }
    });
    Effect::new(move || {
        is_open.track();
        let text = draft.get();
        request_animation_frame(move || {
            let Some(field) = field.get_untracked() else {
                return;
            };
            if field.value() != text && draft.with_untracked(|draft| *draft == text) {
                field.set_value(&text);
            }
            let style = web_sys::HtmlElement::style(&field);
            let _ = style.set_property("height", "auto");
            let _ = style.set_property("height", &format!("{}px", field.scroll_height()));
        });
    });

    let submit = move || {
        if untrack(can_ask) {
            let question = draft.with_untracked(|draft| draft.trim().to_owned());
            btw.write(|thread| thread.draft.clear());
            btw.ask(question);
        }
    };
    let on_field_key = move |event: ev::KeyboardEvent| {
        // 229 is how Safari reports the Enter that ends an IME composition.
        let composing = event.is_composing() || event.key_code() == 229;
        if event.key() == "Enter" && !event.shift_key() && !composing {
            event.prevent_default();
            submit();
        }
    };
    let on_key = move |event: ev::KeyboardEvent| {
        let composing = event.is_composing() || event.key_code() == 229;
        if event.key() == "Escape" && !composing {
            event.prevent_default();
            event.stop_propagation();
            side.close();
        }
    };
    let on_close = move |event: ev::MouseEvent| {
        if event.detail() == 0 {
            side.close();
        } else {
            side.dismiss();
        }
    };

    view! {
        <aside class="btw" aria-labelledby="btw-title" node_ref=btw.root class:is-open=is_open on:keydown=on_key>
            <div class="btw-head">
                <h2 id="btw-title">"Side question"</h2>
                <button type="button" class="icon-button" aria-label="Clear the side questions" title="Clear" disabled=is_empty on:click=move |_| btw.clear()>
                    <Icon glyph=Glyph::Trash />
                </button>
                <button type="button" class="icon-button" aria-label="Close the side questions" title="Close (Esc)" on:click=on_close>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <div class="btw-body" node_ref=scroller tabindex="0" role="region" aria-label="Side questions and answers" on:scroll=on_scroll>
                <Show when=is_empty>
                    <p class="btw-empty">"Ask about this chat while work continues. Side questions and answers stay out of the chat."</p>
                </Show>
                <div class="btw-thread" role="log" on:click=on_copy_click>
                    <For each=move || btw.read(|thread| thread.turns.clone()) key=|turn| (turn.id, turn.stage == Stage::Waiting, turn.stage == Stage::Stopped) let:turn>
                        <TurnView btw=btw turn=turn />
                    </For>
                </div>
            </div>
            <form class="btw-foot" aria-label="Side question" on:submit=move |event| { event.prevent_default(); submit() }>
                <div class="btw-box">
                    <textarea
                        node_ref=field
                        rows="1"
                        aria-label="Side question"
                        placeholder="Ask a side question"
                        enterkeyhint="send"
                        prop:value=draft
                        on:input=move |event| {
                            let text = event_target_value(&event);
                            btw.write(|thread| thread.draft = text);
                        }
                        on:keydown=on_field_key
                    ></textarea>
                    <Show
                        when=move || is_waiting.get()
                        fallback=move || view! {
                            <button type="submit" class="send" aria-label="Ask" title="Ask" disabled=move || !can_ask()>
                                <Icon glyph=Glyph::Send />
                            </button>
                        }
                    >
                        <button type="button" class="send is-stop" aria-label="Stop the answer" title="Stop" on:click=move |_| btw.stop()>
                            <Icon glyph=Glyph::Stop />
                        </button>
                    </Show>
                </div>
            </form>
        </aside>
    }
}

#[component]
fn TurnView(btw: Btw, turn: Turn) -> impl IntoView {
    let Turn {
        id,
        question,
        stage,
    } = turn;
    let again = move || {
        view! {
            <button type="button" class="button is-small" disabled=move || !btw.can_ask() on:click=move |_| btw.ask_again(id)>
                "Ask again"
            </button>
        }
    };
    let answer = match stage {
        Stage::Waiting => view! {
            <p class="btw-waiting">
                <i class="dot is-running" aria-hidden="true"></i>
                "Answering\u{2026}"
            </p>
        }
        .into_any(),
        Stage::Answered(text) => view! {
            <div class="markdown" inner_html=markdown::to_html(&text)></div>
            <CopyButton text=text label="Copy the answer" />
        }
        .into_any(),
        Stage::Failed(reason) => view! {
            <div class="error-box"><span>{reason}</span></div>
            {again()}
        }
        .into_any(),
        Stage::Stopped => view! {
            <p class="muted">"Stopped"</p>
            {again()}
        }
        .into_any(),
    };
    view! {
        <div class="btw-turn">
            <p class="btw-question"><span class="visually-hidden">"You asked: "</span>{question}</p>
            {answer}
        </div>
    }
}

pub fn button() -> Option<HtmlElement> {
    let button = document().query_selector(".btw-button").ok()??;
    button.dyn_into().ok()
}

/// What gets the focus after the section was closed with the keyboard.
pub fn way_back(field: Option<HtmlElement>) -> Option<HtmlElement> {
    field
        .filter(|field| field.matches(":enabled") == Ok(true))
        .or_else(button)
}

/// Opens the section.
#[component]
pub fn BtwButton(on_click: impl Fn() + 'static) -> impl IntoView {
    view! {
        <button
            type="button"
            class="btw-button"
            title="Ask a side question while work continues. It stays out of the chat."
            on:click=move |_| on_click()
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
    }

    #[test]
    fn threads() {
        let turn = |id, stage| Turn {
            id,
            question: format!("q{id}"),
            stage,
        };
        let mut thread = Thread {
            turns: vec![
                turn(1, Stage::Answered("a1".into())),
                turn(2, Stage::Failed("no".into())),
                turn(3, Stage::Stopped),
                turn(4, Stage::Waiting),
            ],
            draft: String::new(),
        };
        assert!(thread.is_waiting());
        // Too late, and for a question that was cleared.
        thread.settle(3, Stage::Answered("a3".into()));
        thread.settle(9, Stage::Answered("a9".into()));
        assert_eq!(thread.earlier().len(), 1);
        thread.settle(4, Stage::Answered("a4".into()));
        assert!(!thread.is_waiting());
        let answers: Vec<_> = thread.earlier().into_iter().map(|e| e.answer).collect();
        assert_eq!(answers, ["a1", "a4"]);
        thread.turns = (0..30)
            .map(|id| turn(id, Stage::Answered(String::new())))
            .collect();
        assert_eq!(thread.earlier().len(), MAX_EARLIER);
        assert_eq!(thread.earlier()[0].question, "q10");

        thread.add_to_draft("a");
        thread.add_to_draft("");
        thread.add_to_draft("b");
        assert_eq!(thread.draft, "a\n\nb");
    }
}
