//! What Claude waits for: a card above the prompt box with the whole of what it wants to
//! do, and the answer. Nothing is allowed unless its own button is pressed.

use std::collections::{BTreeMap, BTreeSet};

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{About, Answer, Asker, Choice, Elsewhere, Question, Window};
use wasm_bindgen_futures::spawn_local;
use web_sys::Element;

use crate::blocks::{root_path, whole};
use crate::chat::{Chat, on_copy_click};
use crate::dom::{now_ms, on_resize, sleep};
use crate::format::plural;
use crate::icons::{Glyph, Icon};
use crate::markdown;
use crate::tools::{ASK_AGENT, extras, spelled_out, summarize};

/// A card can come up right under a finger or the pointer, also in place of the one that
/// has just been answered. Until then its buttons do nothing.
const ARM_MS: u32 = 700;

/// The oldest open question. The others follow once it is answered.
#[component]
pub fn Questions(chat: Chat, #[prop(optional)] child: Option<String>) -> impl IntoView {
    let front = Memo::new(move |_| {
        // A history refresh can set the same agent again. Keep any answers in progress.
        let id = chat.questions.with(|open| {
            open.iter()
                .find(|q| {
                    child.as_ref().is_none_or(|key| {
                        q.agent.as_ref().and_then(|agent| agent.key.as_ref()) == Some(key)
                    })
                })
                .map(|q| q.id.clone())
        })?;
        Some((id, chat.codex.get()))
    });
    let card = move || {
        let (id, codex) = front.get()?;
        let question = chat.questions.with_untracked(|open| {
            let question = open.iter().find(|question| question.id == id);
            question.cloned()
        })?;
        Some(view! { <Card chat=chat question=question codex=codex /> })
    };
    view! { {card} }
}

/// The words around a question.
struct Words {
    title: String,
    allow: &'static str,
    deny: &'static str,
    /// Once something has been written into the field.
    deny_with: &'static str,
    /// What the field is for; none without one.
    field: Option<&'static str>,
}

fn words(about: &About, codex: bool) -> Words {
    match about {
        About::Tool { name, input, .. } => {
            let title = match name.as_str() {
                "Bash" => "Allow this command?".to_owned(),
                "Edit" | "MultiEdit" | "Write" | "NotebookEdit" | "FileChange" => {
                    "Allow this change?".to_owned()
                }
                _ => {
                    let label = summarize(name, input, "").label;
                    format!("Allow {}?", spelled_out(&label))
                }
            };
            Words {
                title,
                allow: match name.as_str() {
                    "Bash" => "Run command",
                    "Edit" | "MultiEdit" | "Write" | "NotebookEdit" | "FileChange" => {
                        "Apply change"
                    }
                    _ => "Allow",
                },
                deny: "Deny",
                deny_with: if codex {
                    "Deny"
                } else {
                    "Deny and tell Claude"
                },
                field: (!codex).then_some("Tell Claude what to do instead"),
            }
        }
        About::Plan { .. } => Words {
            title: "Go ahead with this plan?".to_owned(),
            allow: "Approve plan",
            deny: "Keep planning",
            deny_with: "Send changes",
            field: Some("What should change?"),
        },
        About::Choices { questions } if questions.first().is_some_and(|q| q.mcp) => Words {
            title: "MCP form".into(),
            allow: "Send to server",
            deny: "Decline",
            deny_with: "Decline",
            field: None,
        },
        About::Choices { .. } => Words {
            title: if codex {
                "Codex wants to know"
            } else {
                "Claude wants to know"
            }
            .to_owned(),
            allow: "Send answers",
            deny: "Skip",
            deny_with: "Skip",
            field: None,
        },
    }
}

/// Which agent a call would send to work. It may be named by the id of its chat.
fn asked_agent(about: &About, name_of: impl Fn(&str) -> Option<String>) -> Option<String> {
    let About::Tool { name, input, .. } = about else {
        return None;
    };
    let agent = input.get("agent").filter(|_| name == ASK_AGENT)?.as_str()?;
    Some(name_of(agent).unwrap_or_else(|| agent.to_owned()))
}

fn asker(agent: &Asker) -> String {
    let kind = agent.agent_type.as_deref().map(|kind| format!(" ({kind})"));
    let kind = kind.unwrap_or_default();
    match agent.title.trim() {
        "" => format!("From a subagent{kind}"),
        title => format!(
            "From the subagent \u{201c}{}\u{201d}{kind}",
            spelled_out(title)
        ),
    }
}

/// Where else the question can be answered, and what happens without an answer.
fn whereabouts(elsewhere: &Elsewhere) -> String {
    let place = match elsewhere.place {
        Window::Editor => "editor",
        Window::Terminal => "terminal",
    };
    if elsewhere.asks_too {
        return format!("Also open in the {place}. The first answer counts.");
    }
    let limit = match elsewhere.limit_secs {
        secs if secs < 120 => plural(secs as u32, "second"),
        secs => plural((secs / 60) as u32, "minute"),
    };
    match elsewhere.place {
        Window::Editor => {
            format!("The editor does not ask. Without an answer in {limit}, the answer is no.")
        }
        Window::Terminal => format!("Without an answer in {limit}, the terminal asks."),
    }
}

/// What is chosen for one of Claude's questions, or written instead.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Pick {
    options: BTreeSet<usize>,
    own: String,
}

impl Pick {
    fn choose(&mut self, option: usize, multi: bool) {
        let was_chosen = self.options.remove(&option);
        if !multi {
            self.options.clear();
            self.own.clear();
        }
        if !was_chosen {
            self.options.insert(option);
        }
    }

    fn write(&mut self, text: String, multi: bool) {
        if !multi && !text.trim().is_empty() {
            self.options.clear();
        }
        self.own = text;
    }

    fn answer(&self, choice: &Choice) -> Option<String> {
        let chosen = self.options.iter().filter_map(|&at| choice.options.get(at));
        let own = Some(self.own.trim()).filter(|own| !own.is_empty());
        let all: Vec<&str> = chosen.map(|o| o.label.as_str()).chain(own).collect();
        if choice.optional && all.is_empty() {
            return Some(String::new());
        }
        (!all.is_empty()).then(|| {
            if choice.mcp && choice.multi_select {
                serde_json::to_string(&all).expect("plain text")
            } else {
                all.join(", ")
            }
        })
    }
}

/// The answers to all questions, or none while one is missing.
fn answers(choices: &[Choice], picks: &[Pick]) -> Option<BTreeMap<String, String>> {
    let pairs = choices.iter().zip(picks);
    pairs
        .map(|(choice, pick)| Some((choice.question.clone(), pick.answer(choice)?)))
        .collect()
}

/// Presses leave the focus, and with it the keyboard of an iPad, where it is.
fn keep_focus(event: ev::MouseEvent) {
    event.prevent_default();
}

/// Grows with its text; the stylesheet sets the limit.
fn fit(field: &web_sys::HtmlTextAreaElement) {
    let style = web_sys::HtmlElement::style(field);
    let _ = style.set_property("height", "auto");
    let _ = style.set_property("height", &format!("{}px", field.scroll_height()));
}

#[component]
fn Card(chat: Chat, question: Question, codex: bool) -> impl IntoView {
    let Question {
        save_rule,
        id,
        agent,
        elsewhere,
        about,
        ..
    } = question;
    let Words {
        title,
        allow,
        deny,
        deny_with,
        field,
    } = words(&about, codex);
    let cockpit = crate::state::use_cockpit();
    let title = untrack(|| asked_agent(&about, |id| Some(cockpit.brain.member(id)?.name)))
        .map_or(title, |agent| {
            format!("Send this to {}?", spelled_out(&agent))
        });
    let id = StoredValue::new(id);
    let choices = StoredValue::new(match &about {
        About::Choices { questions } => questions.clone(),
        _ => Vec::new(),
    });
    let picks = RwSignal::new(vec![Pick::default(); choices.with_value(Vec::len)]);
    let instead = RwSignal::new(String::new());
    let armed = RwSignal::new(false);
    spawn_local(async move {
        sleep(ARM_MS).await;
        armed.try_set(true);
    });
    let sent = RwSignal::new(false);
    let failed = RwSignal::new(None::<String>);
    Effect::new(move || {
        // It may not have arrived. If it did, the question goes away by itself.
        if !chat.connected.get() {
            sent.set(false);
        }
        let refused = chat
            .refused
            .get()
            .filter(|(of, _)| id.with_value(|id| id == of));
        if let Some((_, reason)) = refused {
            sent.set(false);
            failed.set(Some(reason));
        }
    });

    let ready = move || armed.get() && chat.connected.get() && !sent.get();
    let send = move |answer: Answer| {
        if !untrack(ready) {
            return;
        }
        failed.set(None);
        if chat.answer(id.get_value(), answer) {
            sent.set(true);
        } else {
            failed.set(Some(format!(
                "Not connected to {}.",
                crate::host::current().name
            )));
        }
    };
    let is_answered = move || choices.with_value(|c| picks.with(|p| answers(c, p).is_some()));
    let has_text = move || instead.with(|text| !text.trim().is_empty());
    let on_allow = move |_| {
        let answers = choices.with_value(|c| picks.with_untracked(|p| answers(c, p)));
        if let Some(answers) = answers {
            send(Answer::Allow { answers });
        }
    };
    let refuse = move || {
        let message = instead.get_untracked().trim().to_owned();
        send(Answer::Deny {
            message: (!message.is_empty()).then_some(message),
        });
    };
    let on_keydown = move |event: ev::KeyboardEvent| {
        // 229 is how Safari reports the Enter that ends an IME composition.
        let composing = event.is_composing() || event.key_code() == 229;
        if event.key() == "Enter" && !event.shift_key() && !composing {
            event.prevent_default();
            // Whoever writes here has decided against it.
            if untrack(has_text) {
                refuse();
            }
        }
    };
    // Whoever leaves the prompt box by accident, say with the Shift Tab of the terminal, and
    // writes on, must not allow anything with a space or Enter.
    let focused_at = StoredValue::new(0);
    let strayed = StoredValue::new(false);
    let on_allow_keydown = move |event: ev::KeyboardEvent| {
        let key = event.key();
        if key == "Enter" || key == " " {
            let is_new = now_ms().saturating_sub(focused_at.get_value()) < u64::from(ARM_MS);
            if is_new || strayed.get_value() || event.repeat() {
                event.prevent_default();
            }
        } else if key.chars().count() == 1 {
            strayed.set_value(true);
        }
    };
    let count = move || {
        let open = chat.questions.with(Vec::len);
        (open > 1).then(|| format!("{} more after this", open - 1))
    };
    let scroll_note = StoredValue::new({
        let lines = match &about {
            About::Tool { input, .. } => input.get("command").and_then(|c| c.as_str()),
            _ => None,
        };
        match lines.map_or(0, |command| command.lines().count()) {
            0 | 1 => "Scroll to see all of it".to_owned(),
            lines => format!("Scroll to see all {}", plural(lines as u32, "line")),
        }
    });
    let body = NodeRef::<html::Div>::new();
    let goes_on = RwSignal::new(false);
    Effect::new(move || {
        if let Some(body) = body.get() {
            let children = body.children();
            let children = (0..children.length()).filter_map(|at| children.item(at));
            let parts: Vec<Element> = std::iter::once(body.into()).chain(children).collect();
            let measure = {
                let parts = parts.clone();
                move || {
                    let overflows =
                        |part: &Element| part.scroll_height() > part.client_height() + 1;
                    let now = parts.iter().any(overflows);
                    if goes_on
                        .try_get_untracked()
                        .is_some_and(|known| known != now)
                    {
                        goes_on.set(now);
                    }
                }
            };
            measure();
            on_resize(&parts.iter().collect::<Vec<_>>(), measure);
        }
    });
    let tool = matches!(about, About::Tool { .. });
    let is_choice = matches!(about, About::Choices { .. });
    let exiting_plan = !codex
        && elsewhere.is_none()
        && (matches!(about, About::Plan { .. })
            || matches!(&about, About::Tool { name, .. } if name == "ExitPlanMode"));
    let plan_only = move || exiting_plan && cockpit.plan_only();
    let heading = Memo::new(move |_| {
        if plan_only() {
            "This agent only plans".to_owned()
        } else {
            title.clone()
        }
    });

    view! {
        <section class="ask" role="group" aria-label=heading>
            <div class="ask-head">
                <h2 class="ask-title" role="status">{heading}</h2>
                {tool.then(||view!{<span class="ask-from">{move ||cockpit.route.with(|r|r.folder.clone())}</span>})}
                {agent.as_ref().map(|agent| view! { <span class="ask-from">{asker(agent)}</span> })}
                {move || count().map(|text| view! { <span class="ask-count">{text}</span> })}
            </div>
            {elsewhere.as_ref().map(|elsewhere| view! { <p class="ask-where">{whereabouts(elsewhere)}</p> })}
            <div class="ask-body" node_ref=body on:click=on_copy_click>
                {match about {
                    About::Tool { name, input, is_cut, description, reason } => view! {
                        {reason.map(|reason| view! {
                            <p class="ask-reason">
                                <Icon glyph=Glyph::Alert />
                                <span>{spelled_out(&reason)}</span>
                            </p>
                        })}
                        <Tool name=name input=input is_cut=is_cut description=description />
                    }.into_any(),
                    About::Plan { plan, others } => view! {
                        {(!others.is_empty()).then(|| view! {
                            <p class="ask-said">"A yes also accepts:"</p>
                            <Extras fields=others.into_iter().collect() />
                        })}
                        <div class="ask-plan markdown" tabindex="0" inner_html=markdown::to_html(&spelled_out(&plan))></div>
                    }.into_any(),
                    About::Choices { questions } => {
                        let questions = questions.into_iter().enumerate();
                        questions
                            .map(|(at, choice)| view! { <ChoiceView choice=choice at=at picks=picks /> })
                            .collect_view()
                            .into_any()
                    }
                }}
                {save_rule.map(|rule|view!{
                    <Show when=move || !plan_only()><section class="ask-persistent">
                        <p class="ask-said">{spelled_out(&rule)}</p>
                        <button type="button" class="button" disabled=move || !ready() || has_text()
                            on:mousedown=keep_focus
                            on:focus=move |_|{focused_at.set_value(now_ms());strayed.set_value(false);}
                            on:keydown=on_allow_keydown
                            on:click=move |_|send(Answer::AllowAlways)>"Always allow this"</button>
                    </section></Show>
                })}
            </div>
            // Outside of what scrolls, so that it is always in view.
            <Show when=move || goes_on.get()>
                <p class="ask-more">{scroll_note.get_value()}</p>
            </Show>
            {move || failed.get().map(|reason| view! {
                <div class="error-box" role="alert"><span>{reason}<Show when=move || !chat.connected.get()><crate::host::PeerLink /></Show></span></div>
            })}
            <div class="ask-foot">
                {field.map(|label| view! {
                    <textarea
                        class="ask-field"
                        rows="1"
                        aria-label=label
                        placeholder=label
                        enterkeyhint="send"
                        prop:value=instead
                        readonly=sent
                        on:input=move |event| {
                            fit(&event_target(&event));
                            instead.set(event_target_value(&event));
                        }
                        on:keydown=on_keydown
                    ></textarea>
                })}
                <div class="ask-buttons">
                    <Show when=move || !plan_only()>
                    // Shown on the right, but first here, so that Shift Tab out of the prompt
                    // box ends on the no.
                    <button
                        type="button"
                        class="button" class:is-primary=!tool
                        // What is written would be lost.
                        disabled=move || !ready() || has_text() || !is_answered()
                        title=move || {
                            if has_text() {
                                "Clear the text first: it is only sent with a no"
                            } else if is_choice && !is_answered() {
                                "Answer every question first"
                            } else {
                                ""
                            }
                        }
                        on:mousedown=keep_focus
                        on:focus=move |_| {
                            focused_at.set_value(now_ms());
                            strayed.set_value(false);
                        }
                        on:keydown=on_allow_keydown
                        on:click=on_allow
                    >
                        {move || if sent.get() { "Sending\u{2026}" } else { allow }}
                    </button>
                    </Show>
                    <button
                        type="button"
                        class="button"
                        disabled=move || !ready()
                        on:mousedown=keep_focus
                        on:click=move |_| refuse()
                    >
                        {move || if has_text() { deny_with } else { deny }}
                    </button>
                </div>
            </div>
        </section>
    }
}

/// All of what a call would do.
#[component]
fn Tool(
    name: String,
    input: serde_json::Value,
    is_cut: bool,
    description: Option<String>,
) -> impl IntoView {
    let is_change = matches!(name.as_str(), "Edit" | "MultiEdit" | "Write");
    let path = is_change.then(|| {
        let path = summarize(&name, &input, &root_path()).detail;
        view! { <p class="ask-path">{spelled_out(&path)}</p> }
    });
    let class = if is_change || name == "FileChange" {
        "ask-code diff"
    } else {
        "ask-code"
    };
    view! {
        // First, so that nobody has to scroll to find out.
        {is_cut.then(|| view! {
            <p class="ask-reason">
                <Icon glyph=Glyph::Alert />
                <span>"This is too long to be shown here as a whole. What you allow is more than what you see."</span>
            </p>
        })}
        {path}
        <pre class=class tabindex="0" aria-label="Requested action"><code>{whole(&name, &input)}</code></pre>
        <Extras fields=extras(&name, &input) />
        {description.map(|text| view! { <p class="ask-said">"Claude says: " {spelled_out(&text)}</p> })}
    }
}

/// What comes with a call or a plan, by name.
#[component]
fn Extras(fields: Vec<(String, String)>) -> impl IntoView {
    let fields = fields.into_iter().map(|(key, value)| {
        view! { <p class="ask-extra"><b>{spelled_out(&key)}</b> " " {spelled_out(&value)}</p> }
    });
    fields.collect_view()
}

#[component]
fn ChoiceView(choice: Choice, at: usize, picks: RwSignal<Vec<Pick>>) -> impl IntoView {
    let multi = choice.multi_select;
    let header = (choice.mcp && !choice.header.is_empty()).then(|| spelled_out(&choice.header));
    let optional = choice.optional;
    let fixed = choice.fixed;
    let placeholder = if choice.mcp {
        "Your answer"
    } else {
        "Or write your own answer"
    };
    let update = move |change: &dyn Fn(&mut Pick)| {
        picks.update(|picks| picks.get_mut(at).into_iter().for_each(change));
    };
    let options = choice.options.into_iter().enumerate().map(|(option, about)| {
        let is_chosen = move || picks.with(|p| p[at].options.contains(&option));
        view! {
            <button
                type="button"
                class="ask-option"
                role=if multi { "checkbox" } else { "radio" }
                aria-checked=move || is_chosen().to_string()
                on:mousedown=keep_focus
                on:click=move |_| update(&|pick| pick.choose(option, multi))
            >
                <i class="ask-mark" class:is-round=!multi aria-hidden="true">
                    {move || (multi && is_chosen()).then(|| view! { <Icon glyph=Glyph::Check /> })}
                </i>
                <span class="ask-label">{spelled_out(&about.label)}</span>
                <span class="ask-about">{spelled_out(&about.description)}</span>
                {about.preview.map(|preview| view! { <span class="ask-preview">{spelled_out(&preview)}</span> })}
            </button>
        }
    });
    let label = format!("Another answer to: {}", choice.question);
    view! {
        <div class="ask-choice" role=if multi { "group" } else { "radiogroup" } aria-label=choice.question.clone()>
            {header.map(|text|view!{<p class="ask-preview mcp-intro">{text}</p>})}
            <p class="ask-question">
                {spelled_out(&choice.question)}
                {optional.then(||view!{<span class="muted">" (optional)"</span>})}
                {multi.then(|| view! { <span class="muted">" Choose any number."</span> })}
            </p>
            {options.collect_view()}
            <textarea
                class="ask-field"
                rows="1"
                aria-label=label
                hidden=fixed disabled=fixed placeholder=placeholder
                prop:value=move || picks.with(|p| p[at].own.clone())
                on:input=move |event| {
                    fit(&event_target(&event));
                    let text = event_target_value(&event);
                    update(&|pick| pick.write(text.clone(), multi));
                }
            ></textarea>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn choice(question: &str, multi: bool) -> Choice {
        serde_json::from_value(json!({"question": question, "multi_select": multi,
            "options": [{"label": "A"}, {"label": "B"}, {"label": "C"}]}))
        .unwrap()
    }

    #[test]
    fn picks() {
        let (one, many) = (choice("One?", false), choice("Many?", true));
        let mut pick = Pick::default();
        assert_eq!(pick.answer(&one), None);
        pick.choose(1, false);
        pick.choose(2, false);
        assert_eq!(pick.answer(&one).as_deref(), Some("C"));
        pick.write(" ".into(), false);
        assert_eq!(pick.answer(&one).as_deref(), Some("C"));
        pick.write(" none of them ".into(), false);
        assert_eq!(pick.answer(&one).as_deref(), Some("none of them"));
        pick.choose(0, false);
        assert_eq!(pick.answer(&one).as_deref(), Some("A"));
        pick.choose(0, false);
        assert_eq!(pick.answer(&one), None);

        let mut several = Pick::default();
        several.choose(2, true);
        several.choose(0, true);
        several.write("D".into(), true);
        assert_eq!(several.answer(&many).as_deref(), Some("A, C, D"));
        several.choose(2, true);
        assert_eq!(several.answer(&many).as_deref(), Some("A, D"));

        let choices = [one, many];
        assert_eq!(answers(&choices, &[pick.clone(), several.clone()]), None);
        pick.choose(1, false);
        let all = answers(&choices, &[pick, several]).unwrap();
        assert_eq!((all["One?"].as_str(), all["Many?"].as_str()), ("B", "A, D"));
        // A permission has no questions, so there is nothing to miss.
        assert_eq!(answers(&[], &[]), Some(BTreeMap::new()));
    }

    #[test]
    fn where_else_it_is_asked() {
        let of = |place, asks_too, limit_secs| {
            whereabouts(&Elsewhere {
                place,
                asks_too,
                limit_secs,
            })
        };
        assert_eq!(
            of(Window::Editor, true, 43_200),
            "Also open in the editor. The first answer counts."
        );
        assert_eq!(
            of(Window::Editor, false, 600),
            "The editor does not ask. Without an answer in 10 minutes, the answer is no."
        );
        assert_eq!(
            of(Window::Terminal, false, 20),
            "Without an answer in 20 seconds, the terminal asks."
        );
    }

    #[test]
    fn which_agent_is_asked() {
        let call = |name: &str, agent| About::Tool {
            name: name.into(),
            input: serde_json::json!({"agent": agent, "message": "hi"}),
            is_cut: false,
            description: None,
            reason: None,
        };
        let name_of = |id: &str| (id == "id").then(|| "UI".to_owned());
        let of = |about| asked_agent(&about, name_of);
        assert_eq!(of(call(ASK_AGENT, "id")).as_deref(), Some("UI"));
        assert_eq!(of(call(ASK_AGENT, "Tests")).as_deref(), Some("Tests"));
        assert_eq!(of(call("Bash", "id")), None);
    }

    #[test]
    fn who_asks() {
        let mut agent = Asker {
            key: None,
            title: String::new(),
            agent_type: None,
        };
        assert_eq!(asker(&agent), "From a subagent");
        agent.title = "Tidy up".into();
        agent.agent_type = Some("Explore".into());
        assert_eq!(
            asker(&agent),
            "From the subagent \u{201c}Tidy up\u{201d} (Explore)"
        );
    }
}
