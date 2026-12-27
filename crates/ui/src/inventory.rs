//! Project instructions and the capabilities each agent reports.
use leptos::{html, prelude::*};
use protocol::{Agent, EditInstructions, ProjectAgents};
use wasm_bindgen_futures::spawn_local;

use crate::{
    agent::agent_name,
    api::{self, REQUEST_TIMEOUT_MS},
    icons::{Glyph, Icon},
    route::encode,
    state::use_cockpit,
};

#[component]
pub fn AgentSettings() -> impl IntoView {
    let cockpit = use_cockpit();
    let dialog = NodeRef::<html::Dialog>::new();
    let data = RwSignal::new(None);
    let error = RwSignal::new(String::new());
    let generation = RwSignal::new(0u64);
    let open = move |_| {
        let route = cockpit.route.get_untracked();
        let Some(folder) = route.folder else { return };
        let path = format!("/api/folders/{}/agents", encode(&folder));
        let current = route
            .session
            .map(|id| format!("?session={}", encode(&id)))
            .unwrap_or_default();
        let version = generation.get_untracked() + 1;
        generation.set(version);
        data.set(None);
        error.set(String::new());
        if let Some(dialog) = dialog.get_untracked() {
            let _ = dialog.show_modal();
        }
        let settings = cockpit.settings.get_value();
        spawn_local(async move {
            let result = api::exchange::<ProjectAgents>(
                &settings,
                "GET",
                &format!("{path}{current}"),
                None,
                REQUEST_TIMEOUT_MS,
            )
            .await;
            if generation.try_get_untracked() != Some(version) {
                return;
            }
            match result {
                Ok(project) => data.set(Some((path, folder, project))),
                Err(e) => error.set(e.message()),
            }
        });
    };
    view! {
        <section class="group">
            <button class="button" type="button" on:click=open disabled=move||cockpit.route.with(|route|route.folder.is_none())>"Agent settings"</button>
        </section>
        <dialog class="dialog inventory" node_ref=dialog aria-label="Agent settings" on:close=move|_|{generation.update(|v|*v+=1);data.set(None);}>
            <div class="dialog-head">
                <h2>"Agent settings"</h2>
                <button class="icon-button" type="button" aria-label="Close" on:click=move |_|if let Some(d)=dialog.get_untracked(){d.close()}><Icon glyph=Glyph::Close /></button>
            </div>
            {move||data.get().map(|(path,folder,project)|view!{<Project path=path folder=folder data=project/>})}
            <Show when=move||data.with(Option::is_none)>
                <p role="status">{move||if error.with(String::is_empty){"Loading agent settings…".to_owned()}else{error.get()}}</p>
            </Show>
        </dialog>
    }
}

#[component]
fn Project(path: String, folder: String, data: ProjectAgents) -> impl IntoView {
    let mut skills = Vec::new();
    let mut plugins = Vec::new();
    let mut servers = Vec::new();
    let mut hooks = Vec::new();
    let mut notes = Vec::new();
    let mut editors = Vec::new();
    let mut issues = 0;
    for (agent, info) in [
        (Agent::Claude, Some(data.claude)),
        (Agent::Codex, data.codex),
    ] {
        let Some(info) = info else { continue };
        let label = agent_name(agent);
        let rows = |list: Vec<String>| {
            list.into_iter()
                .map(move |item| {
                    view! {
                        <li><span>{item}</span><span class="muted">{label}</span></li>
                    }
                })
                .collect::<Vec<_>>()
        };
        skills.extend(rows(info.skills));
        plugins.extend(rows(info.plugins));
        hooks.extend(rows(info.hooks));
        for (name, status) in info.servers {
            let issue = status.starts_with("Failed") || status == "Sign in required";
            if issue {
                issues += 1
            }
            servers.push(view!{<li><span>{name}" · "{label}</span><span class:inventory-error=issue>{status}</span></li>})
        }
        notes.extend(info.notes);
        editors.push(view! {<Editor agent=agent path=path.clone() text=info.instructions/>});
    }
    let server_count = if issues == 0 {
        servers.len().to_string()
    } else {
        format!("{} · {issues} need attention", servers.len())
    };
    view! {
        <p class="muted">{folder}</p>
        <details><summary>"Skills"<span>{skills.len()}</span></summary><ul>{skills}</ul></details>
        <details><summary>"MCP servers"<span class:inventory-error=(issues>0)>{server_count}</span></summary><ul>{servers}</ul></details>
        <details><summary>"Project instructions"</summary>{editors}</details>
        <details><summary>"Plugins"<span>{plugins.len()}</span></summary><ul>{plugins}</ul></details>
        <details><summary>"Hooks"<span>{hooks.len()}</span></summary><ul>{hooks}</ul></details>
        {notes.into_iter().map(|note|view!{<p class="muted">{note}</p>}).collect_view()}
    }
}

#[component]
fn Editor(agent: Agent, path: String, text: Option<String>) -> impl IntoView {
    let cockpit = use_cockpit();
    let file = match agent {
        Agent::Claude => "CLAUDE.md",
        Agent::Codex => "AGENTS.md",
    };
    let disabled = text.is_none();
    let original = RwSignal::new(text.unwrap_or_default());
    let draft = RwSignal::new(original.get_untracked());
    let busy = RwSignal::new(false);
    let status = RwSignal::new(String::new());
    let save = move |_| {
        let edit = EditInstructions {
            agent,
            original: original.get_untracked(),
            text: draft.get_untracked(),
        };
        let body = serde_json::to_string(&edit).expect("plain text");
        let path = path.clone();
        let settings = cockpit.settings.get_value();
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
        <div class="inventory-editor">
            <label>{file}
                <textarea disabled=move||disabled||busy.get() rows="7" spellcheck="false" prop:value=move||draft.get()
                    on:input=move|ev|{draft.set(event_target_value(&ev));status.set(String::new())}></textarea>
            </label>
            <button type="button" class="button" on:click=save disabled=move||disabled||busy.get()||original.get()==draft.get()>"Save "{file}</button>
            <span role="status">{status}</span>
        </div>
    }
}
