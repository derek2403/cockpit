//! What each agent can use in a project: skills, plugins, servers and its instructions.
use leptos::{html, prelude::*};
use protocol::{
    Agent, AgentInventory, AgentItem, AgentItemKind, EditInstructions, ProjectAgents,
    SwitchAgentItem,
};
use wasm_bindgen_futures::spawn_local;

use crate::{
    agent::{AgentMark, agent_name},
    api::{self, REQUEST_TIMEOUT_MS},
    icons::{Glyph, Icon},
    panel::use_side,
    route::encode,
    state::{Cockpit, use_cockpit},
};

#[derive(Clone, Copy, PartialEq)]
enum Part {
    Skills,
    Plugins,
    Servers,
    Instructions,
}

/// With more than this, a field to find one by its name.
const MANY: usize = 8;

#[derive(Clone, Copy)]
struct Page {
    cockpit: Cockpit,
    dialog: NodeRef<html::Dialog>,
    folder: RwSignal<String>,
    data: RwSignal<Option<ProjectAgents>>,
    error: RwSignal<String>,
    agent: RwSignal<Agent>,
    part: RwSignal<Part>,
    find: RwSignal<String>,
    /// The switch that is on its way, and where to.
    busy: RwSignal<Option<SwitchAgentItem>>,
    /// Counts openings, so that a late answer to an earlier one is dropped.
    opened: RwSignal<u32>,
}

impl Page {
    fn path(self) -> String {
        format!(
            "/api/folders/{}/agents",
            encode(&self.folder.get_untracked())
        )
    }

    async fn load(self, version: u32) {
        let session = self.cockpit.route.with_untracked(|r| r.session.clone());
        let query = session
            .map(|id| format!("?session={}", encode(&id)))
            .unwrap_or_default();
        let path = format!("{}{query}", self.path());
        let settings = self.cockpit.settings.get_value();
        let result =
            api::exchange::<ProjectAgents>(&settings, "GET", &path, None, REQUEST_TIMEOUT_MS).await;
        if self.opened.try_get_untracked() != Some(version) {
            return;
        }
        match result {
            Ok(project) => self.data.set(Some(project)),
            Err(e) => self.error.set(e.message()),
        }
    }

    fn open(self, agent: Agent) {
        let Some(folder) = self.cockpit.route.with_untracked(|r| r.folder.clone()) else {
            return;
        };
        self.folder.set(folder);
        self.agent.set(agent);
        self.data.set(None);
        self.error.set(String::new());
        self.find.set(String::new());
        self.busy.set(None);
        self.opened.update(|n| *n += 1);
        if let Some(dialog) = self.dialog.get_untracked() {
            crate::dom::show_modal(&dialog);
        }
        spawn_local(self.load(self.opened.get_untracked()));
    }

    fn close(self) {
        if let Some(dialog) = self.dialog.get_untracked() {
            dialog.close();
        }
    }

    fn switch(self, wanted: SwitchAgentItem) {
        if self.busy.with_untracked(Option::is_some) {
            return;
        }
        let body = serde_json::to_string(&wanted).expect("plain data");
        let version = self.opened.get_untracked();
        let settings = self.cockpit.settings.get_value();
        let path = self.path();
        self.error.set(String::new());
        self.busy.set(Some(wanted));
        spawn_local(async move {
            // The CLI is started three times for this, so it gets longer than usual.
            let wait = 4 * REQUEST_TIMEOUT_MS;
            let result = api::exchange::<()>(&settings, "POST", &path, Some(body), wait).await;
            if self.opened.try_get_untracked() != Some(version) {
                return;
            }
            match result {
                // A plugin brings its own skills, so all of it may be different now.
                Ok(()) => self.load(version).await,
                Err(e) => self.error.set(e.message()),
            }
            if self.opened.try_get_untracked() == Some(version) {
                self.busy.set(None);
            }
        });
    }

    fn read<T>(self, read: impl FnOnce(&AgentInventory) -> T) -> Option<T> {
        self.data.with(|data| {
            let data = data.as_ref()?;
            match self.agent.get() {
                Agent::Claude => Some(read(&data.claude)),
                Agent::Codex => data.codex.as_ref().map(read),
            }
        })
    }
}

#[component]
pub fn AgentSettings() -> impl IntoView {
    let cockpit = use_cockpit();
    let side = use_side();
    let page = Page {
        cockpit,
        dialog: NodeRef::new(),
        folder: RwSignal::default(),
        data: RwSignal::new(None),
        error: RwSignal::default(),
        agent: RwSignal::new(Agent::Claude),
        part: RwSignal::new(Part::Skills),
        find: RwSignal::default(),
        busy: RwSignal::new(None),
        opened: RwSignal::new(0),
    };
    let ready = Memo::new(move |_| page.data.with(Option::is_some));
    let has_codex = Memo::new(move |_| {
        page.data
            .with(|data| data.as_ref().is_some_and(|data| data.codex.is_some()))
    });
    let count = move |part: Part| {
        page.read(|info| match part {
            Part::Skills => info.skills.len(),
            Part::Plugins => info.plugins.len(),
            Part::Servers => info.servers.len(),
            Part::Instructions => 0,
        })
        .unwrap_or_default()
    };
    let tab = move |part: Part, name: &'static str| {
        view! {
            <button type="button" class="choice" role="radio" aria-checked=move || (page.part.get() == part).to_string()
                on:click=move |_| { page.find.set(String::new()); page.part.set(part) }>
                {name}
                <Show when=move || { count(part) > 0 }><span class="agents-count">{move || count(part)}</span></Show>
            </button>
        }
    };
    let choose = move |agent: Agent| {
        view! {
            <button type="button" class="choice" role="radio" aria-checked=move || (page.agent.get() == agent).to_string()
                on:click=move |_| { page.find.set(String::new()); page.agent.set(agent) }>
                <AgentMark agent=agent />{agent_name(agent)}
            </button>
        }
    };
    view! {
        <section class="group">
            <button class="button" type="button" disabled=move || cockpit.route.with(|route| route.folder.is_none())
                on:click=move |_| page.open(untrack(|| side.agent()).unwrap_or(Agent::Claude))>"Agent settings"</button>
        </section>
        <dialog class="dialog agents-page" node_ref=page.dialog aria-label="Agent settings"
            on:close=move |_| { page.opened.update(|n| *n += 1); page.data.set(None) }>
            <div class="dialog-head">
                <h2>"Agent settings"<span class="muted">{move || page.folder.get()}</span></h2>
                <button class="icon-button" type="button" aria-label="Close" on:click=move |_| page.close()><Icon glyph=Glyph::Close /></button>
            </div>
            <Show when=move || has_codex.get()>
                <div class="choices is-row agents-who" role="radiogroup" aria-label="Agent">{choose(Agent::Claude)}{choose(Agent::Codex)}</div>
            </Show>
            <Show when=move || ready.get()>
                <div class="choices is-row" role="radiogroup" aria-label="Settings">
                    {tab(Part::Skills, "Skills")}{tab(Part::Plugins, "Plugins")}{tab(Part::Servers, "Servers")}{tab(Part::Instructions, "Instructions")}
                </div>
            </Show>
            <Show when=move || !page.error.with(String::is_empty)>
                <p class="agents-error" role="alert">{page.error}</p>
            </Show>
            <Show when=move || ready.get() fallback=move || view! {
                <Show when=move || page.error.with(String::is_empty)><p class="muted" role="status">"Loading…"</p></Show>
            }>
                <div class="agents-body">
                    {move || match page.part.get() {
                        Part::Skills => view! { <Skills page=page /> }.into_any(),
                        Part::Plugins => view! { <Plugins page=page /> }.into_any(),
                        Part::Servers => view! { <Servers page=page /> }.into_any(),
                        Part::Instructions => ().into_any(),
                    }}
                    // Kept while another tab is open, with what was typed.
                    <Editor page=page agent=Agent::Claude />
                    <Show when=move || has_codex.get()><Editor page=page agent=Agent::Codex /></Show>
                    {move || page.read(|info| info.notes.clone()).unwrap_or_default().into_iter()
                        .map(|note| view! { <p class="muted">{note}</p> }).collect_view()}
                </div>
            </Show>
        </dialog>
    }
}

#[component]
fn Switch(page: Page, kind: AgentItemKind, item: AgentItem) -> impl IntoView {
    let AgentItem { id, name, on, .. } = item;
    let on = on.unwrap_or_default();
    let wanted = SwitchAgentItem {
        agent: page.agent.get_untracked(),
        kind,
        id,
        on: !on,
    };
    let own = wanted.clone();
    let moving = Memo::new(move |_| {
        page.busy.with(|busy| {
            busy.as_ref()
                .is_some_and(|b| b.kind == own.kind && b.agent == own.agent && b.id == own.id)
        })
    });
    view! {
        <button type="button" class="agents-switch" role="switch" aria-label=name aria-checked=move || (on != moving.get()).to_string()
            disabled=move || page.busy.with(Option::is_some) on:click=move |_| page.switch(wanted.clone())>
            <i class="switch" aria-hidden="true"></i>
        </button>
    }
}

/// Skills by the plugin before the colon of their name; those without one come first.
fn grouped(mut skills: Vec<AgentItem>, find: &str) -> Vec<(String, Vec<AgentItem>)> {
    let find = find.trim().to_lowercase();
    skills.retain(|skill| {
        skill.name.to_lowercase().contains(&find) || skill.about.to_lowercase().contains(&find)
    });
    let mut groups = std::collections::BTreeMap::<String, Vec<AgentItem>>::new();
    for skill in skills {
        let group = skill.name.split_once(':').map_or("", |(group, _)| group);
        groups.entry(group.to_owned()).or_default().push(skill);
    }
    for list in groups.values_mut() {
        list.sort_by(|a, b| a.name.cmp(&b.name));
    }
    groups.into_iter().collect()
}

#[component]
fn Skills(page: Page) -> impl IntoView {
    let side = use_side();
    let skills = Memo::new(move |_| page.read(|info| info.skills.clone()).unwrap_or_default());
    let usable = Memo::new(move |_| side.agent() == Some(page.agent.get()));
    let insert = move |id: &str| {
        if let Some(chat) = side.chat.get_untracked() {
            page.close();
            if untrack(|| side.is_covering()) {
                side.close();
            }
            chat.insert.set(Some(format!("/{id}")));
        }
    };
    let row = move |skill: AgentItem| {
        let short = skill
            .name
            .split_once(':')
            .map_or(skill.name.as_str(), |(_, name)| name)
            .to_owned();
        let id = skill.id.clone();
        let off = skill.on == Some(false);
        let about = skill.about.clone();
        let has_switch = skill.on.is_some();
        view! {
            <li>
                <button type="button" class="agents-item" class:is-off=off disabled=move || off || !usable.get() on:click=move |_| insert(&id)>
                    <b>{short}</b>
                    {(!about.is_empty()).then(|| view! { <span>{about}</span> })}
                </button>
                {has_switch.then(|| view! { <Switch page=page kind=AgentItemKind::Skill item=skill /> })}
            </li>
        }
    };
    view! {
        <p class="muted">{move || {
            let name = agent_name(page.agent.get());
            if skills.with(Vec::is_empty) {
                format!("Send {name} a message in this folder, then its skills show here.")
            } else if usable.get() {
                "Tap a skill to put it in your prompt.".to_owned()
            } else {
                format!("Open a {name} chat to use one of these.")
            }
        }}</p>
        <Show when=move || skills.with(|list| list.len() > MANY)>
            <input type="search" class="agents-find" placeholder="Find a skill" aria-label="Find a skill" autocomplete="off"
                prop:value=page.find on:input=move |ev| page.find.set(event_target_value(&ev)) />
        </Show>
        {move || {
            let groups = grouped(skills.get(), &page.find.get());
            if groups.is_empty() && !page.find.with(String::is_empty) {
                return view! { <p class="muted">"No skill with that name."</p> }.into_any();
            }
            groups.into_iter().map(|(group, list)| view! {
                {(!group.is_empty()).then(|| view! { <h3>{group}</h3> })}
                <ul>{list.into_iter().map(row).collect_view()}</ul>
            }).collect_view().into_any()
        }}
    }
}

#[component]
fn Plugins(page: Page) -> impl IntoView {
    let plugins = Memo::new(move |_| page.read(|info| info.plugins.clone()).unwrap_or_default());
    let hooks = Memo::new(move |_| page.read(|info| info.hooks.clone()).unwrap_or_default());
    view! {
        <p class="muted">{move || if plugins.with(Vec::is_empty) {
            "No plugins installed."
        } else {
            "A switch applies to all your projects unless the plugin belongs to this one, and counts from the next prompt."
        }}</p>
        <ul>{move || plugins.get().into_iter().map(|plugin| {
            let AgentItem { name, about, on, .. } = plugin.clone();
            view! {
                <li>
                    <div class="agents-item" class:is-off=on == Some(false)>
                        <b>{name}</b>
                        {(!about.is_empty()).then(|| view! { <span>{about}</span> })}
                    </div>
                    {on.is_some().then(|| view! { <Switch page=page kind=AgentItemKind::Plugin item=plugin /> })}
                </li>
            }
        }).collect_view()}</ul>
        <Show when=move || !hooks.with(Vec::is_empty)>
            <h3>"Hooks"</h3>
            <ul>{move || hooks.get().into_iter().map(|hook| view! { <li><div class="agents-item"><b>{hook}</b></div></li> }).collect_view()}</ul>
        </Show>
    }
}

/// Where the connectors of a Claude account are signed in.
const CONNECTORS: &str = "https://claude.ai/settings/connectors";

#[component]
fn Servers(page: Page) -> impl IntoView {
    let servers = Memo::new(move |_| page.read(|info| info.servers.clone()).unwrap_or_default());
    let row = move |(name, status): (String, String)| {
        let sign_in = status == "Sign in required";
        let failed = sign_in || status.starts_with("Failed");
        let online = sign_in && name.starts_with("claude.ai ");
        let command = (sign_in && !online).then(|| {
            let cli = match page.agent.get_untracked() {
                Agent::Claude => "claude",
                Agent::Codex => "codex",
            };
            format!(
                "On {}: {cli} mcp login \"{name}\"",
                crate::host::current().name
            )
        });
        view! {
            <li>
                <div class="agents-item"><b>{name}</b><span class:agents-error=failed>{status}</span>{command.map(|text| view! { <code>{text}</code> })}</div>
                {online.then(|| view! { <a class="button" href=CONNECTORS target="_blank" rel="noopener noreferrer">"Sign in"</a> })}
            </li>
        }
    };
    view! {
        <Show when=move || servers.with(|list| list.is_empty())>
            <p class="muted">"No MCP servers known here."</p>
        </Show>
        <ul>{move || servers.get().into_iter().map(row).collect_view()}</ul>
    }
}

#[component]
fn Editor(page: Page, agent: Agent) -> impl IntoView {
    let file = match agent {
        Agent::Claude => "CLAUDE.md",
        Agent::Codex => "AGENTS.md",
    };
    let text = page.data.with_untracked(|data| {
        let data = data.as_ref()?;
        match agent {
            Agent::Claude => data.claude.instructions.clone(),
            Agent::Codex => data.codex.as_ref()?.instructions.clone(),
        }
    });
    let disabled = text.is_none();
    let original = RwSignal::new(text.unwrap_or_default());
    let draft = RwSignal::new(original.get_untracked());
    let busy = RwSignal::new(false);
    let status = RwSignal::new(String::new());
    let hidden = move || page.part.get() != Part::Instructions || page.agent.get() != agent;
    let save = move |_| {
        let edit = EditInstructions {
            agent,
            original: original.get_untracked(),
            text: draft.get_untracked(),
        };
        let body = serde_json::to_string(&edit).expect("plain text");
        let path = page.path();
        let settings = page.cockpit.settings.get_value();
        busy.set(true);
        status.set("Saving…".into());
        spawn_local(async move {
            let result =
                api::exchange::<()>(&settings, "PUT", &path, Some(body), REQUEST_TIMEOUT_MS).await;
            if busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(()) => {
                    original.set(edit.text);
                    status.set("Saved".into())
                }
                Err(e) => status.set(e.message()),
            }
        });
    };
    view! {
        <div class="agents-editor" hidden=hidden>
            <p class="muted">{format!("{} reads {file} at the start of every chat in this project.", agent_name(agent))}</p>
            <textarea aria-label=file disabled=move || disabled || busy.get() spellcheck="false" placeholder="For example: Run the tests before you finish."
                prop:value=move || draft.get() on:input=move |ev| { draft.set(event_target_value(&ev)); status.set(String::new()) }></textarea>
            <div class="agents-save">
                <span class="muted" role="status">{status}</span>
                <button type="button" class="button is-primary" on:click=save
                    disabled=move || disabled || busy.get() || original.get() == draft.get()>"Save "{file}</button>
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skills_are_found_by_name_or_text_below_their_plugin() {
        let skill = |name: &str, about: &str| AgentItem {
            id: name.into(),
            name: name.into(),
            about: about.into(),
            on: None,
        };
        let all = vec![
            skill("pdf:read", "Reads files"),
            skill("verify", ""),
            skill("debug", "Finds bugs"),
        ];
        let shown = |find: &str| {
            let groups = grouped(all.clone(), find).into_iter();
            groups
                .map(|(group, list)| {
                    let names: Vec<_> = list.into_iter().map(|s| s.name).collect();
                    format!("{group}={}", names.join(","))
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(shown(""), ["=debug,verify", "pdf=pdf:read"]);
        assert_eq!(shown(" FILES "), ["pdf=pdf:read"]);
        assert!(shown("none").is_empty());
    }
}
