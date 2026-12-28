//! The side panel: how prompts run, how full things are, and what is running.
//!
//! Beside the chat on wide screens, over it from the right on smaller ones, and from
//! below on phones. The stylesheet decides which.

use leptos::html;
use leptos::prelude::*;
use protocol::{Agent, CodexModel, ContextUsage, SessionSummary, UsageWindow};

use crate::agent::{AgentMark, agent_name};
use crate::btw::{self, Btw};
use crate::chat::{Aim, Chat, Phase};
use crate::copy::{Copier, CopyIcon};
use crate::dom::{listen, media};
use crate::fold::{Fold, Folds};
use crate::format::{self, Level, model_label, tokens};
use crate::icons::{Glyph, Icon};
use crate::state::{Cockpit, use_cockpit};
use crate::working::{Working, at_work};

/// Where the panel covers the chat instead of standing beside it.
const COVERS: &str = "(max-width: 1100px)";

/// What the panel shares with the prompt box.
#[derive(Clone, Copy)]
pub struct Side {
    cockpit: Cockpit,
    /// The chat on screen, set by its prompt box.
    pub chat: RwSignal<Option<Chat>>,
    /// The side questions, whose section takes the place of the panel.
    pub btw: Btw,
    covers: RwSignal<bool>,
    folds: Folds,
    /// Section requested by the activity row or a slash command.
    section_wanted: RwSignal<Option<&'static str>>,
    /// What gets the focus when a panel over the page closes.
    before: StoredValue<Option<web_sys::HtmlElement>, LocalStorage>,
}

impl Side {
    pub fn new(cockpit: Cockpit) -> Self {
        let side = Self {
            cockpit,
            chat: RwSignal::new(None),
            btw: Btw::new(cockpit),
            covers: RwSignal::new(media(COVERS)),
            folds: expect_context(),
            section_wanted: RwSignal::new(None),
            before: StoredValue::new_local(None),
        };
        // It must not suddenly cover the chat when the window gets smaller.
        let beside = StoredValue::new(false);
        if let Ok(Some(query)) = window().match_media(COVERS) {
            listen(&query, "change", move |_| {
                let covers = media(COVERS);
                side.covers.set(covers);
                if covers {
                    beside.set_value(cockpit.panel_open.get_untracked());
                    cockpit.panel_open.set(false);
                } else if beside.get_value() {
                    cockpit.panel_open.set(true);
                }
            });
        }
        // Nor on the way back to a chat.
        Effect::new(move || {
            cockpit.route.track();
            if side.covers.get_untracked() {
                untrack(|| side.btw.leave());
            }
        });
        side
    }

    pub fn is_open(self) -> bool {
        !self.cockpit.planning() && self.cockpit.panel_open.get() && !self.btw.is_open()
    }

    /// Whether it or the side questions lie over the page, which then cannot be used.
    pub fn is_covering(self) -> bool {
        (self.is_open() || self.btw.is_open()) && self.covers.get()
    }

    pub fn toggle(self) {
        self.cockpit.sidebar_open.set(false);
        let open = untrack(|| self.is_open());
        self.btw.close(None);
        self.cockpit.panel_open.set(!open);
    }

    /// Closes what is on screen: the side questions, or else the panel.
    pub fn close(self) {
        if untrack(|| self.btw.is_open()) {
            let field = self
                .chat
                .get_untracked()
                .and_then(|c| c.field.get_untracked());
            self.btw
                .close(btw::way_back(field.map(|field| (*field).clone())));
        } else {
            self.cockpit.panel_open.set(false);
        }
    }

    /// The same by mouse or finger.
    pub fn dismiss(self) {
        if untrack(|| self.btw.is_open()) {
            // Not to the prompt box: that would bring up the keyboard of an iPad.
            self.btw.close(btw::button());
        } else {
            self.close();
        }
    }

    pub fn show_tasks(self) {
        self.show_section("tasks");
    }

    pub fn show_section(self, id: &'static str) {
        self.btw.close(None);
        self.cockpit.sidebar_open.set(false);
        self.cockpit.panel_open.set(true);
        if !matches!(id, "fast" | "plan") {
            self.folds.set_open(id, true);
        }
        self.section_wanted.set(Some(id));
    }

    /// Or closes the panel, if they are on screen already.
    pub fn show_limits(self) {
        if !untrack(|| self.is_open()) {
            self.folds.set_open("limits", true);
        }
        self.toggle();
    }

    /// Turns the prompt box to a subagent, and puts the cursor there.
    pub fn write_to(self, aim: Aim) {
        let Some(chat) = self.chat.get_untracked() else {
            return;
        };
        chat.note.set(None);
        chat.aim.set(Some(aim));
        let Some(field) = chat.field.get_untracked() else {
            return;
        };
        if untrack(|| self.is_covering()) {
            self.before.set_value(Some((*field).clone()));
            self.close();
        } else {
            let _ = field.focus();
        }
    }

    /// Who answers in the chat on screen, also before its first prompt.
    pub fn agent(self) -> Option<Agent> {
        self.read(|chat| {
            let codex = chat.codex.try_get()?;
            let is_known = chat.phase.try_get()? == Phase::Ready;
            is_known.then_some(if codex { Agent::Codex } else { Agent::Claude })
        })
    }

    /// Reads from the chat on screen. It may be gone while its last effects still run.
    pub fn read<T>(self, f: impl FnOnce(Chat) -> Option<T>) -> Option<T> {
        self.chat.get().and_then(f)
    }
}

pub fn use_side() -> Side {
    expect_context()
}

fn summary(cockpit: Cockpit) -> Option<SessionSummary> {
    let session = cockpit.route.with(|route| route.session.clone())?;
    cockpit.sessions.with(|sessions| {
        let list = sessions.value.as_ref()?;
        list.iter().find(|s| s.session_id == session).cloned()
    })
}

fn effort_label(effort: &str) -> String {
    if effort == "xhigh" {
        return "Extra high".into();
    }
    let mut chars = effort.chars();
    let first = chars.next().map(|c| c.to_ascii_uppercase());
    first.into_iter().chain(chars).collect()
}

#[component]
pub fn SidePanel() -> impl IntoView {
    let cockpit = use_cockpit();
    let side = use_side();
    let root = NodeRef::<html::Aside>::new();
    let scroller = NodeRef::<html::Div>::new();
    let close = NodeRef::<html::Button>::new();

    // A panel over the page takes the focus, and gives it back.
    let before = side.before;
    Effect::new(move |was: Option<bool>| {
        use wasm_bindgen::JsCast;
        let covering = side.is_open() && side.is_covering();
        if covering && was != Some(true) {
            let focused = document().active_element();
            before.set_value(focused.and_then(|e| e.dyn_into().ok()));
            if let Some(close) = close.get_untracked() {
                let _ = close.focus();
            }
        } else if !covering && was == Some(true) {
            if let Some(element) = before.get_value() {
                let _ = element.focus();
            }
            before.set_value(None);
        }
        covering
    });
    Effect::new(move || {
        let Some(id) = side.section_wanted.get() else {
            return;
        };
        request_animation_frame(move || {
            let Some(scroller) = scroller.get_untracked() else {
                return;
            };
            if let Ok(Some(section)) = scroller.query_selector(&format!("#setting-{id}")) {
                let top = section.get_bounding_client_rect().top()
                    - scroller.get_bounding_client_rect().top();
                scroller.set_scroll_top(scroller.scroll_top() + top as i32 - 12);
            }
        });
    });

    let five_hour = Signal::derive(move || cockpit.usage.with(|usage| usage.five_hour.clone()));
    let weekly = Signal::derive(move || cockpit.usage.with(|usage| usage.seven_day.clone()));
    let codex_five =
        Signal::derive(move || cockpit.codex_usage.with(|usage| usage.five_hour.clone()));
    let codex_week =
        Signal::derive(move || cockpit.codex_usage.with(|usage| usage.seven_day.clone()));
    let codex = move || side.read(|c| c.codex.try_get()) == Some(true);
    let limits = Signal::derive(move || {
        let (five_hour, weekly) = if codex() {
            (codex_five, codex_week)
        } else {
            (five_hour, weekly)
        };
        let figure = |window: Option<UsageWindow>| {
            format::meter("", window.as_ref(), cockpit.now.get()).value
        };
        let week = figure(weekly.get());
        match five_hour.get() {
            None if codex() => format!("Week {week}"),
            session => format!("5h {} \u{b7} Week {week}", figure(session)),
        }
    });
    let working = Signal::derive(move || {
        let tasks = side.read(|chat| chat.working.try_get());
        at_work(&tasks.unwrap_or_default())
    });
    let is_at_work = Memo::new(move |_| {
        side.read(|chat| {
            let codex = chat.codex.try_get()?;
            let active = chat.working.try_read()?;
            let known = chat.tasks.try_read()?;
            Some(crate::working::show_section(codex, &active, &known))
        }) == Some(true)
    });
    let has_chat = move || side.chat.with(Option::is_some);
    let agent = Memo::new(move |_| if codex() { Agent::Codex } else { Agent::Claude });

    view! {
        <aside class="side" id="side" aria-label="Session settings" node_ref=root inert=move || !side.is_open()>
            <div class="side-head">
                <h2>
                    <Show when=has_chat fallback=|| "Session settings">
                        {move || view! { <AgentMark agent=agent.get() />{agent_name(agent.get())}" settings" }}
                    </Show>
                </h2>
                <button type="button" class="icon-button" aria-label="Close panel" title="Close panel" node_ref=close on:click=move |_| side.close()>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <div class="side-body" node_ref=scroller>
                <Show when=has_chat>
                    <RunSettings />
                    <Context />
                </Show>
                <crate::inventory::AgentSettings />
                <Fold id="limits" title="Usage limits" value=limits>
                    {move || {
                        // The one that answers here comes first.
                        let agents = match (cockpit.has_codex(), agent.get()) {
                            (false, _) => vec![Agent::Claude],
                            (true, Agent::Claude) => vec![Agent::Claude, Agent::Codex],
                            (true, Agent::Codex) => vec![Agent::Codex, Agent::Claude],
                        };
                        let is_one = agents.len() == 1;
                        agents.into_iter().map(|agent| {
                            let (session, week) = match agent {
                                Agent::Claude => (five_hour, weekly),
                                Agent::Codex => (codex_five, codex_week),
                            };
                            view! {
                                <div class="limits-of">
                                    {(!is_one).then(|| view! { <p class="limits-agent"><AgentMark agent=agent />{agent_name(agent)}</p> })}
                                    // Not every Codex plan has one.
                                    <Show when=move || agent == Agent::Claude || session.with(Option::is_some)>
                                        <Limit name="5-hour limit" short="5 hours" window=session />
                                    </Show>
                                    <Limit name="Weekly limit" short="Week" window=week />
                                </div>
                            }
                        }).collect_view()
                    }}
                </Fold>
                <Show when=has_chat>
                    <Show when=move || is_at_work.get()>
                        <Fold id="tasks" title="Subagents" value=working note=working>
                            <Working />
                        </Fold>
                    </Show>
                    <Details />
                </Show>
            </div>
        </aside>
    }
}

/// What the next prompt of a chat runs with. The prompt box says it, the panel changes it.
#[derive(Clone, Copy)]
pub struct Setup {
    model: Signal<Option<String>>,
    effort: Signal<Option<String>>,
    pub(crate) models: Memo<Vec<Offer>>,
    pub(crate) efforts: Memo<Vec<Offer>>,
    default_model: Signal<Option<String>>,
    default_effort: Signal<Option<String>>,
    replied: Memo<Option<String>>,
    pub model_now: Signal<String>,
    pub effort_now: Signal<String>,
    pub has_fast: Signal<bool>,
}

impl Setup {
    pub fn offers(self, section: &str) -> bool {
        match section {
            "model" => self.models.with(|m| !m.is_empty()),
            "effort" => self.efforts.with(|e| !e.is_empty()),
            "fast" => self.has_fast.get(),
            _ => true,
        }
    }

    pub fn new(cockpit: Cockpit, codex: Signal<bool>) -> Self {
        Self::for_choice(cockpit, codex, cockpit.choice)
    }

    pub(crate) fn for_choice(
        cockpit: Cockpit,
        codex: Signal<bool>,
        choice: RwSignal<protocol::RunOptions>,
    ) -> Self {
        let side = use_side();
        let model = Signal::derive(move || choice.with(|choice| choice.model.clone()));
        let effort = Signal::derive(move || choice.with(|choice| choice.effort.clone()));
        let selected = Memo::new(move |_| {
            if !codex.get() {
                return None;
            }
            cockpit.codex_models.with(|models| {
                CodexModel::selected(models.as_ref()?, model.get().as_deref()).cloned()
            })
        });
        let models = Memo::new(move |_| {
            if codex.get() {
                return cockpit.codex_models.with(|models| {
                    with_default(
                        models
                            .iter()
                            .flatten()
                            .map(|m| (Some(m.value.clone()), m.label.clone())),
                    )
                });
            }
            cockpit.options.with(|options| {
                let models = options.iter().flat_map(|options| &options.models);
                let models = models.map(|model| (Some(model.value.clone()), model.label.clone()));
                with_default(models)
            })
        });
        let efforts = Memo::new(move |_| {
            if codex.get() {
                return selected.with(|m| {
                    with_default(
                        m.iter()
                            .flat_map(|m| &m.efforts)
                            .map(|e| (Some(e.clone()), effort_label(e))),
                    )
                });
            }
            cockpit.options.with(|options| {
                let efforts = options.iter().flat_map(|options| &options.efforts);
                with_default(efforts.map(|effort| (Some(effort.clone()), effort_label(effort))))
            })
        });
        let default_model = Signal::derive(move || {
            if codex.get() {
                return cockpit.codex_models.with(|models| {
                    Some(CodexModel::selected(models.as_ref()?, None)?.label.clone())
                });
            }
            cockpit.options.with(|options| {
                let options = options.as_ref()?;
                let value = options.default_model.as_deref()?;
                let known = options.models.iter().find(|model| model.value == value);
                Some(known.map_or_else(|| model_label(value), |model| model.label.clone()))
            })
        });
        let default_effort = Signal::derive(move || {
            if codex.get() {
                return selected.with(|m| m.as_ref()?.default_effort.as_deref().map(effort_label));
            }
            cockpit.options.with(|options| {
                options
                    .as_ref()?
                    .default_effort
                    .as_deref()
                    .map(effort_label)
            })
        });
        let replied = Memo::new(move |_| side.read(|chat| chat.replied.try_get().flatten()));
        let model_now = Signal::derive(move || {
            let chosen = model.get().map(|value| {
                models.with(|models| {
                    let known = models.iter().find(|offer| offer.0.as_ref() == Some(&value));
                    known.map_or_else(|| model_label(&value), |offer| offer.1.clone())
                })
            });
            let replied = replied.get().map(|model| reply_label(&model));
            model_in_words(chosen, default_model.get(), replied)
        });
        let effort_now = Signal::derive(move || {
            let chosen = effort.get().as_deref().map(effort_label);
            chosen
                .or_else(|| default_effort.get())
                .unwrap_or("Default".into())
        });
        Self {
            model,
            effort,
            models,
            efforts,
            default_model,
            default_effort,
            replied,
            model_now,
            effort_now,
            has_fast: Signal::derive(move || selected.with(|s| s.as_ref().is_some_and(|m| m.fast))),
        }
    }
}

/// Model, effort and plan mode for the next prompt.
#[component]
fn RunSettings() -> impl IntoView {
    let cockpit = use_cockpit();
    let side = use_side();
    let choice = cockpit.choice;
    let running = move || side.read(|chat| chat.running.try_get()) == Some(true);
    let codex = Signal::derive(move || side.read(|c| c.codex.try_get()) == Some(true));
    let Setup {
        model,
        effort,
        models,
        efforts,
        default_model,
        default_effort,
        replied,
        model_now,
        effort_now,
        has_fast,
    } = Setup::new(cockpit, codex);
    let plan = move || cockpit.plans_first() || choice.with(|choice| choice.plan);
    view! {
        <Show when=move || cockpit.options.with(Option::is_some)>
            <Show when=move || !codex.get() || models.with(|m| !m.is_empty())>
                <Fold id="model" title="Model" value=model_now note=Signal::derive(move || default_note(default_model.get()))>
                    <Choices name="Model" offers=models current=model
                        choose=move |value| choice.update(|choice| choice.model = value) />
                    {move || replied.get().map(|model| view! {
                        <p class="group-note last-reply" title=model.clone()>"Last reply: " {reply_label(&model)}</p>
                    })}
                </Fold>
                <Show when=move || efforts.with(|efforts| !efforts.is_empty())>
                    <Fold id="effort" title="Effort" value=effort_now note=Signal::derive(move || default_note(default_effort.get().or_else(|| codex.get().then(|| "as in Codex".into()))))>
                        <Choices name="Effort" offers=efforts current=effort
                            choose=move |value| choice.update(|choice| choice.effort = value) />
                    </Fold>
                </Show>
            </Show>
            <Show when=move || has_fast.get()>
                <section class="group" id="setting-fast">
                    <button type="button" class="switch-row" role="switch"
                        aria-checked=move || choice.with(|o| o.fast.to_string())
                        on:click=move |_| choice.update(|o| o.fast = !o.fast)>
                        <span class="switch-text"><b>"Fast mode"</b><span>"Faster replies use more of your limit"</span></span>
                        <i class="switch" aria-hidden="true"></i>
                    </button>
                </section>
            </Show>
            <Show when=move || cockpit.options.with(|opts|opts.as_ref().is_some_and(|o| if codex.get(){o.codex_manual}else{o.claude_manual}))>
                <section class="group">
                    <button type="button" class="switch-row" role="switch" disabled=plan
                        aria-checked=move || choice.with(|o|o.ask_first.to_string())
                        on:click=move |_|choice.update(|o|o.ask_first = !o.ask_first)>
                        <span class="switch-text"><b>"Manual approvals"</b><span>
                            {move || if codex.get(){"Use the workspace sandbox and ask for extra access"}else{"Ask before edits and commands unless already allowed"}}
                        </span></span>
                        <i class="switch" aria-hidden="true"></i>
                    </button>
                </section>
            </Show>
            <section class="group" id="setting-plan" aria-label="Plan mode">
                <button
                    type="button"
                    class="switch-row"
                    role="switch"
                    disabled=move || cockpit.plans_first()
                    aria-checked=move || plan().to_string()
                    on:click=move |_| choice.update(|choice| choice.plan = !choice.plan)
                >
                    <span class="switch-text">
                        <b>"Plan mode"</b>
                        <span>{move || if cockpit.plans_first() && !cockpit.plan_only() {"Shares its folder in Brain, so it plans first"}else{"Plans only, changes nothing"}}</span>
                    </span>
                    <i class="switch" aria-hidden="true"></i>
                </button>
                <Show when=running>
                    <p class="group-note">"Changes apply from your next prompt."</p>
                </Show>
            </section>
        </Show>
    }
}

/// What to run with, and its label. `None` follows the user's Claude settings.
type Offer = (Option<String>, String);

fn with_default(offers: impl Iterator<Item = Offer>) -> Vec<Offer> {
    let mut offers: Vec<_> = offers.collect();
    if !offers.is_empty() {
        offers.insert(0, (None, "Default".into()));
    }
    offers
}

/// Which model an alias stood for is known only from a reply. The size of the window is
/// not in the transcript, and shown further down.
fn reply_label(model: &str) -> String {
    model_label(model.trim_end_matches("[1m]"))
}

/// What the default stands for.
fn default_note(label: Option<String>) -> String {
    format!(
        "Default: {}",
        label.as_deref().unwrap_or("as in Claude Code")
    )
}

/// The model of the next prompt. The last reply tells the version that `Opus` stands for,
/// or, with nothing chosen or set, what the default was then.
fn model_in_words(
    chosen: Option<String>,
    default: Option<String>,
    replied: Option<String>,
) -> String {
    match (chosen.or(default), replied) {
        (Some(model), Some(replied)) if replied.starts_with(&format!("{model} ")) => replied,
        (Some(model), _) => model,
        (None, Some(replied)) => format!("Default \u{b7} last {replied}"),
        (None, None) => "Default".into(),
    }
}

/// Side by side as long as the labels are short, else one below the other.
fn layout_of(offers: &[Offer]) -> &'static str {
    let longest = offers.iter().map(|offer| offer.1.chars().count()).max();
    match (offers.len(), longest) {
        (..=5, Some(..=7)) => "choices is-row",
        (_, Some(..=12)) => "choices",
        _ => "choices is-list",
    }
}

/// All choices at once. Arrow keys move between them, as with radio buttons.
#[component]
pub fn Choices(
    name: &'static str,
    offers: Memo<Vec<Offer>>,
    current: Signal<Option<String>>,
    #[prop(into)] choose: Callback<Option<String>>,
) -> impl IntoView {
    let root = NodeRef::<html::Div>::new();
    let on_keydown = move |event: leptos::ev::KeyboardEvent| {
        let step = match event.key().as_str() {
            "ArrowRight" | "ArrowDown" => 1,
            "ArrowLeft" | "ArrowUp" => -1,
            _ => return,
        };
        event.prevent_default();
        let next = offers.with_untracked(|offers| {
            let count = offers.len() as i32;
            let current = current.get_untracked();
            let at = offers.iter().position(|offer| offer.0 == current);
            let next = (at.unwrap_or(0) as i32 + step).rem_euclid(count.max(1));
            offers.get(next as usize).map(|offer| offer.0.clone())
        });
        if let Some(next) = next {
            choose.run(next);
            request_animation_frame(move || {
                use wasm_bindgen::JsCast;
                let checked = root
                    .get_untracked()
                    .and_then(|root| root.query_selector("[aria-checked=true]").ok().flatten())
                    .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok());
                if let Some(checked) = checked {
                    let _ = checked.focus();
                }
            });
        }
    };
    let items = move || {
        let offers = offers.get();
        // A choice that is no longer on offer leaves the first one reachable by keyboard.
        let known = Memo::new({
            let offers = offers.clone();
            move |_| current.with(|current| offers.iter().any(|offer| offer.0 == *current))
        });
        let is_list = layout_of(&offers) == "choices is-list";
        let items = offers.into_iter().enumerate().map(|(at, (value, label))| {
            let checked = {
                let value = value.clone();
                Memo::new(move |_| current.with(|current| *current == value))
            };
            let first = at == 0;
            view! {
                <button
                    type="button"
                    role="radio"
                    class="choice"
                    aria-checked=move || checked.get().to_string()
                    tabindex=move || if checked.get() || (first && !known.get()) { "0" } else { "-1" }
                    on:click=move |_| choose.run(value.clone())
                >
                    <span>{label}</span>
                    {is_list.then(|| view! { <Icon glyph=Glyph::Check /> })}
                </button>
            }
        });
        items.collect_view()
    };
    let layout = move || offers.with(|offers| layout_of(offers));
    view! {
        <div class=layout role="radiogroup" aria-label=name node_ref=root on:keydown=on_keydown>{items}</div>
    }
}

/// `84k of 1M` and how full that is, if the size is known.
fn fullness(usage: ContextUsage) -> (String, Option<u32>) {
    match usage.window_tokens.filter(|size| *size > 0) {
        Some(size) => {
            let percent = (usage.used_tokens as f64 * 100.0 / size as f64).round() as u32;
            let text = format!("{} of {}", tokens(usage.used_tokens), tokens(size));
            (text, Some(percent.min(100)))
        }
        None => (format!("{} tokens", tokens(usage.used_tokens)), None),
    }
}

#[component]
fn Context() -> impl IntoView {
    let side = use_side();
    let usage = Memo::new(move |_| {
        side.read(|chat| chat.context.try_get().flatten())
            .map(fullness)
    });
    let percent = move || usage.with(|usage| usage.as_ref().and_then(|usage| usage.1));
    let level = move || match percent() {
        Some(95..) => "gauge is-critical",
        Some(80..) => "gauge is-high",
        _ => "gauge",
    };
    let value = Signal::derive(move || match usage.get() {
        None => String::new(),
        Some((text, None)) => text,
        Some((text, Some(percent))) => format!("{text} \u{b7} {percent}%"),
    });
    view! {
        // Known after the first reply.
        <Show when=move || usage.with(Option::is_some)>
        <Fold id="context" title="Context window" value=value>
            {move || match usage.get() {
                None => ().into_any(),
                Some((text, None)) => view! { <p class="gauge-line"><span>{text}</span></p> }.into_any(),
                Some((text, Some(percent))) => view! {
                    <div class=level role="meter" aria-label="Context window" aria-valuemin="0" aria-valuemax="100" aria-valuenow=percent aria-valuetext=format!("{text} tokens")>
                        <p class="gauge-line"><span>{text.clone()}</span><b>{percent}"%"</b></p>
                        <span class="gauge-bar"><i style:width=format!("{percent}%")></i></span>
                    </div>
                }.into_any(),
            }}
            {move ||side.chat.get().map(|chat|view!{<ContextActions chat=chat />})}
        </Fold>
        </Show>
    }
}

#[component]
fn ContextActions(chat: Chat) -> impl IntoView {
    let keep = RwSignal::new(String::new());
    let action = RwSignal::new(None::<&'static str>);
    let disabled = move || {
        chat.running.get() || chat.sending.get() || !chat.connected.get() || chat.elsewhere.get()
    };
    let start = move |cmd: &'static str| {
        if untrack(disabled) {
            return;
        }
        let mut text = cmd.to_string();
        if cmd == "/compact" && !chat.codex.get_untracked() {
            let detail = keep.get_untracked();
            if !detail.trim().is_empty() {
                text.push(' ');
                text.push_str(detail.trim())
            }
        }
        action.set(Some(cmd));
        chat.keep_draft.set_value(true);
        chat.send(text, vec![]);
    };
    Effect::new(move |before: Option<bool>| {
        let active = chat.running.get();
        if !active && before == Some(true) {
            action.set(None)
        }
        active
    });
    view! {
        <div class="chat-export">
            <Show when=move || !chat.codex.get()>
                <input class="field" type="text" aria-label="What to keep" placeholder="What to keep (optional)"
                    prop:value=keep on:input=move |e|keep.set(event_target_value(&e)) />
                <button type="button" class="button" disabled=disabled on:click=move |_|start("/context")>"Show breakdown in chat"</button>
            </Show>
            <button type="button" class="button" disabled=disabled on:click=move |_|start("/compact")>
                {move || if action.get()==Some("/compact") && (chat.running.get() || chat.sending.get()) {"Compacting…"} else {"Compact"}}
            </button>
        </div>
    }
}

fn level_class(level: Level) -> &'static str {
    match level {
        Level::Normal => "gauge",
        Level::High => "gauge is-high",
        Level::Critical => "gauge is-critical",
        Level::Unknown | Level::Reset => "gauge is-unknown",
    }
}

#[component]
fn Limit(
    name: &'static str,
    short: &'static str,
    window: Signal<Option<UsageWindow>>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let meter =
        Memo::new(move |_| window.with(|w| format::meter(name, w.as_ref(), cockpit.now.get())));
    let known = move || meter.with(|m| m.level != Level::Unknown);
    let reset = move || {
        meter.with(|m| match (m.level, m.reset.is_empty()) {
            (Level::Unknown, _) => "known after the next reply".to_owned(),
            (_, true) => String::new(),
            _ => format!("resets in {}", m.reset),
        })
    };
    view! {
        <div
            class=move || meter.with(|m| level_class(m.level))
            role="meter"
            aria-label=name
            aria-valuemin="0"
            aria-valuemax="100"
            aria-valuenow=move || known().then(|| meter.with(|m| m.fill))
            aria-valuetext=move || meter.with(|m| m.title.clone())
        >
            <p class="gauge-line">
                <span>{short}</span>
                <span class="gauge-reset">{reset}</span>
                <b>{move || meter.with(|m| m.value.clone())}</b>
            </p>
            <span class="gauge-bar"><i style:width=move || meter.with(|m| format!("{}%", m.fill))></i></span>
        </div>
    }
}

// Both percentages fit side by side without the percent signs.
fn ring_values([session, week]: &[format::Meter; 2]) -> [Option<String>; 2] {
    let both = session.level != Level::Unknown && week.level != Level::Unknown;
    [session, week].map(|m| match m.level {
        Level::Unknown => None,
        _ if both => Some(m.fill.to_string()),
        _ => Some(format!("{}%", m.fill)),
    })
}

/// The arc follows whichever limit is closest to running out.
fn ring_face(meters: &[format::Meter; 2]) -> impl IntoView + use<> {
    let [session, week] = ring_values(meters);
    let both = session.is_some() && week.is_some();
    let fill = meters[0].fill.max(meters[1].fill);
    let [session_critical, week_critical] = meters.each_ref().map(|m| m.level == Level::Critical);
    view! {
        <svg viewBox="0 0 44 44" aria-hidden="true" class:is-critical=session_critical || week_critical>
            <circle cx="22" cy="22" r="20.5" />
            <circle class="ring-fill" cx="22" cy="22" r="20.5" pathLength="100"
                stroke-dasharray=format!("{fill} 100") />
        </svg>
        <span class="ring-values" aria-hidden="true" class:is-full=both && fill == 100>
            {session.map(|value| view! {
                <span class:is-critical=session_critical>{value}</span>
            })}
            {both.then_some("/")}
            {week.map(|value| view! {
                <b class:is-critical=week_critical>{value}</b>
            })}
        </span>
    }
}

#[component]
pub fn LimitRing() -> impl IntoView {
    let cockpit = use_cockpit();
    let side = use_side();
    let codex = move || side.read(|c| c.codex.try_get()) == Some(true);
    let meters = Memo::new(move |_| {
        let now = cockpit.now.get();
        let usage = if codex() {
            cockpit.codex_usage
        } else {
            cockpit.usage
        };
        usage.with(|usage| {
            [
                format::meter("5-hour session limit", usage.five_hour.as_ref(), now),
                format::meter("Weekly limit", usage.seven_day.as_ref(), now),
            ]
        })
    });
    let known = move || meters.with(|items| items.iter().any(|m| m.level != Level::Unknown));
    let title = move || {
        meters.with(|[session, week]| match (session.level, week.level) {
            (Level::Unknown, _) => week.title.clone(),
            (_, Level::Unknown) => session.title.clone(),
            _ => format!("{}\n{}", session.title, week.title),
        })
    };
    view! {
        <Show when=known>
            <button type="button" class="limit-ring" class:is-codex=codex
                aria-label=title title=title on:click=move |_| side.show_limits()>
                {move || meters.with(ring_face)}
            </button>
        </Show>
    }
}

/// Continues a chat in a terminal. The CLI leaves chats started here out of its own
/// list, so the id is needed.
fn cli_command(folder_path: &str, session: &str) -> String {
    let path = folder_path.replace('\'', r"'\''");
    format!("cd '{path}' && claude --resume {session}")
}

/// The user's home folder as `~`.
fn tidy_path(path: &str) -> String {
    let mut parts = path.splitn(4, '/');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(""), Some("Users" | "home"), Some(_), Some(rest)) => format!("~/{rest}"),
        _ => path.to_owned(),
    }
}

#[component]
fn Details() -> impl IntoView {
    let cockpit = use_cockpit();
    let folder = Memo::new(move |_| {
        let name = cockpit.route.with(|route| route.folder.clone())?;
        cockpit.folders.with(|folders| {
            let list = folders.value.as_ref()?;
            list.iter().find(|folder| folder.name == name).cloned()
        })
    });
    let summary = Memo::new(move |_| summary(cockpit));
    let path = move || folder.with(|f| f.as_ref().map(|f| f.path.clone()));
    let branch = move || folder.with(|f| f.as_ref()?.git_branch.clone());
    let library = crate::library::library();
    let messages = move || summary.with(|s| s.as_ref().map_or(0, |s| s.message_count));
    let side = use_side();
    let codex = move || side.read(|c| c.codex.try_get()) == Some(true);
    let value = Signal::derive(move || {
        if codex() {
            "Codex".into()
        } else {
            format::plural(messages(), "message")
        }
    });
    view! {
        <Fold id="chat" title="This chat" value=value>
            <dl class="facts">
                {move || path().map(|path| view! { <dt>"Folder"</dt><dd title=path.clone()>{tidy_path(&path)}</dd> })}
                {move || branch().map(|branch| view! { <dt>"Branch"</dt><dd title=branch.clone()>{branch.clone()}</dd> })}
                <Show when=move || !codex()>
                    <dt>"Messages"</dt>
                    <dd>{messages}</dd>
                </Show>
            </dl>
            <button type="button" class="button find-message" on:click=move |_| library.search(true)>
                <Icon glyph=Glyph::Search />"Find in this chat"
            </button>
            <crate::brain::AddToTask />
            <CopyCommand />
            <crate::rewind::Checkpoint />
            {move || side.chat.get().map(|chat| view! { <crate::export::Export chat=chat /> })}

        </Fold>
    }
}

/// Shown once the chat exists on disk; before that there is nothing to resume.
#[component]
fn CopyCommand() -> impl IntoView {
    let cockpit = use_cockpit();
    let copier = Copier::new();
    let command = Memo::new(move |_| {
        let session = summary(cockpit)
            .filter(|s| s.agent == protocol::Agent::Claude)?
            .session_id;
        let folder = cockpit.route.with(|route| route.folder.clone())?;
        Some(cli_command(&cockpit.folder_path(&folder)?, &session))
    });
    let label = move || match copier.result() {
        None => "Copy CLI command",
        Some(true) => "Copied",
        Some(false) => "Copy failed",
    };
    let copy = move |_| {
        if let Some(command) = command.get_untracked() {
            copier.copy(command);
        }
    };
    view! {
        <Show when=move || command.with(Option::is_some)>
            <button
                type="button"
                class="button copy-command"
                title="Copy the command that continues this chat in a terminal"
                on:click=copy
            >
                <CopyIcon copier=copier />
                <span aria-live="polite">{label}</span>
            </button>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_ring_shows_session_then_week_and_handles_missing_limits() {
        let meter = |used_percent, resets_at_ms| {
            let window = UsageWindow {
                used_percent,
                resets_at_ms,
            };
            format::meter("Limit", Some(&window), 1)
        };
        let unknown = format::meter("Limit", None, 1);
        assert_eq!(
            ring_values(&[meter(83.0, None), meter(10.0, None)]),
            [Some("83".into()), Some("10".into())]
        );
        assert_eq!(
            ring_values(&[unknown.clone(), meter(18.0, None)]),
            [None, Some("18%".into())]
        );
        assert_eq!(
            ring_values(&[meter(55.0, Some(1)), unknown]),
            [Some("0%".into()), None]
        );
    }

    #[test]
    fn command_survives_the_shell() {
        assert_eq!(
            cli_command("/a/it's $HOME", "7f-1"),
            r"cd '/a/it'\''s $HOME' && claude --resume 7f-1"
        );
    }

    #[test]
    fn context_in_words() {
        let usage = |used_tokens, window_tokens| ContextUsage {
            used_tokens,
            window_tokens,
        };
        let known = fullness(usage(84_000, Some(1_000_000)));
        assert_eq!(known, ("84k of 1M".into(), Some(8)));
        let unknown = fullness(usage(84_000, None));
        assert_eq!(unknown, ("84k tokens".into(), None));
        assert_eq!(fullness(usage(300_000, Some(200_000))).1, Some(100));
    }

    #[test]
    fn paths_and_efforts() {
        assert_eq!(tidy_path("/Users/ann/dev/app"), "~/dev/app");
        assert_eq!(tidy_path("/srv/app"), "/srv/app");
        assert_eq!(effort_label("high"), "High");
        assert_eq!(effort_label("xhigh"), "Extra high");
        assert_eq!(reply_label("claude-opus-5-6[1m]"), "Opus 5.6");
    }

    #[test]
    fn the_model_in_one_line() {
        let some = |text: &str| Some(text.to_owned());
        let opus = || some("Opus 5.6");
        assert_eq!(model_in_words(some("Opus"), None, opus()), "Opus 5.6");
        assert_eq!(model_in_words(None, some("Opus"), opus()), "Opus 5.6");
        assert_eq!(model_in_words(some("Haiku"), some("Opus"), opus()), "Haiku");
        assert_eq!(
            model_in_words(None, None, opus()),
            "Default \u{b7} last Opus 5.6"
        );
        assert_eq!(model_in_words(None, None, None), "Default");
    }
}
