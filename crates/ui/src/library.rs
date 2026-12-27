//! Per-chat actions, archives and a search over saved messages.
use leptos::{html, prelude::*};
use protocol::{Agent, ChatHits, ChatMark, SessionSummary};
use wasm_bindgen_futures::spawn_local;

use crate::{
    agent::{AgentMark, agent_name},
    api::{self, Failure, REQUEST_TIMEOUT_MS},
    dom::sleep,
    icons::{Glyph, Icon},
    panel::use_side,
    route::encode,
    state::{Cockpit, use_cockpit},
};

#[derive(Clone, PartialEq, Default)]
enum Mode {
    #[default]
    Closed,
    All,
    Chat,
    Archived,
    Actions(SessionSummary),
}

#[derive(Clone, Copy)]
pub struct Library {
    mode: RwSignal<Mode>,
    pub jump: RwSignal<Option<(String, String)>>,
}

impl Library {
    pub fn new() -> Self {
        Self {
            mode: RwSignal::default(),
            jump: RwSignal::default(),
        }
    }
    pub fn search(self, here: bool) {
        self.mode.set(if here { Mode::Chat } else { Mode::All });
    }
}

pub fn library() -> Library {
    expect_context()
}

fn row(cockpit: Cockpit, id: &str) -> Option<SessionSummary> {
    cockpit.sessions.with(|s| {
        s.value
            .as_ref()?
            .iter()
            .find(|s| s.session_id == id)
            .cloned()
    })
}

#[component]
pub fn Pinned(session: String) -> impl IntoView {
    let cockpit = use_cockpit();
    view! {<Show when=move || row(cockpit,&session).is_some_and(|s|s.pinned)><Icon glyph=Glyph::Pin /></Show>}
}

#[component]
pub fn Options(session: String) -> impl IntoView {
    let cockpit = use_cockpit();
    let library = library();
    let show = move |_| {
        if let Some(s) = untrack(|| row(cockpit, &session)) {
            library.mode.set(Mode::Actions(s));
        }
    };
    view! {<button class="icon-button chat-options" type="button" title="Chat actions" aria-label="Chat actions" on:click=show><Icon glyph=Glyph::More /></button>}
}

#[derive(Clone)]
struct Hit {
    folder: String,
    agent: Agent,
    id: String,
    title: String,
    message: Option<(String, String)>,
}

impl Hit {
    fn new(folder: &str, s: SessionSummary) -> Self {
        Self {
            folder: folder.into(),
            agent: s.agent,
            id: s.session_id,
            title: s.title,
            message: None,
        }
    }
}

#[derive(Clone, Copy)]
struct Search {
    cockpit: Cockpit,
    library: Library,
    serial: StoredValue<u64>,
    hits: RwSignal<Vec<Hit>>,
    note: RwSignal<String>,
    error: RwSignal<Option<String>>,
    busy: RwSignal<bool>,
}

impl Search {
    fn valid(self, serial: u64) -> bool {
        self.serial.try_get_value() == Some(serial)
    }
    fn error(self, failure: Failure) {
        self.cockpit.check(&failure);
        self.error.try_set(Some(failure.message()));
    }
    async fn find(self, mode: Mode, needle: String, serial: u64) {
        if mode != Mode::Archived {
            sleep(300).await;
        }
        if !self.valid(serial) {
            return;
        }
        let cockpit = self.cockpit;
        let settings = cockpit.settings.get_value();
        let mut chats = vec![];
        if mode == Mode::Chat {
            let route = cockpit.route.get_untracked();
            if let (Some(folder), Some(id)) = (route.folder, route.session) {
                if let Some(summary) = untrack(|| row(cockpit, &id)) {
                    chats.push(Hit::new(&folder, summary));
                } else {
                    let agent = cockpit
                        .chat
                        .get_value()
                        .and_then(|chat| chat.codex.try_get_untracked())
                        .unwrap_or(false);
                    chats.push(Hit {
                        folder,
                        id,
                        title: "This chat".into(),
                        agent: if agent { Agent::Codex } else { Agent::Claude },
                        message: None,
                    });
                }
            }
        } else {
            let folders = cockpit
                .folders
                .with_untracked(|v| v.value.clone())
                .unwrap_or_default();
            let archived = mode == Mode::Archived;
            for agent in ["claude", "codex"] {
                if agent == "codex" && !untrack(|| cockpit.has_codex()) {
                    continue;
                }
                for folder in &folders {
                    if folder.missing || (agent == "codex" && !folder.trusted) {
                        continue;
                    }
                    let path = format!(
                        "/api/folders/{}/library?agent={agent}&archived={archived}",
                        encode(&folder.name)
                    );
                    let list = api::exchange::<Vec<SessionSummary>>(
                        &settings,
                        "GET",
                        &path,
                        None,
                        REQUEST_TIMEOUT_MS,
                    )
                    .await;
                    if !self.valid(serial) {
                        return;
                    }
                    match list {
                        Ok(rows) => {
                            let start = chats.len();
                            chats.extend(rows.into_iter().map(|s| Hit::new(&folder.name, s)));
                            let titles = chats[start..]
                                .iter()
                                .filter(|row| row.title.to_lowercase().contains(&needle));
                            self.hits.update(|hits| hits.extend(titles.cloned()));
                        }
                        Err(failure) => self.error(failure),
                    }
                }
            }
        }
        if mode != Mode::Archived {
            self.note.set("Searching messages…".into());
            for chat in chats {
                let mut before = None;
                loop {
                    if !self.valid(serial) {
                        return;
                    }
                    let path = format!("/api/sessions/{}/find", encode(&chat.id));
                    let json = serde_json::json!({"text":needle,"before":before}).to_string();
                    let result = api::exchange::<ChatHits>(
                        &settings,
                        "POST",
                        &path,
                        Some(json),
                        REQUEST_TIMEOUT_MS,
                    )
                    .await;
                    if !self.valid(serial) {
                        return;
                    }
                    let page = match result {
                        Ok(page) => page,
                        Err(failure) => {
                            self.error(failure);
                            break;
                        }
                    };
                    if !page.hits.is_empty() {
                        self.hits.update(|hits| {
                            hits.extend(page.hits.into_iter().map(|hit| Hit {
                                message: Some((hit.item, hit.excerpt)),
                                ..chat.clone()
                            }))
                        });
                    }
                    if page.before.is_none() || page.before == before {
                        break;
                    }
                    before = page.before;
                }
            }
        }
        let empty = self.hits.with_untracked(Vec::is_empty);
        self.note.set(
            if empty {
                if mode == Mode::Archived {
                    "No archived chats."
                } else {
                    "No matches."
                }
            } else {
                ""
            }
            .into(),
        );
    }

    fn mark(self, id: String, mark: ChatMark) {
        self.busy.set(true);
        self.error.set(None);
        let cockpit = self.cockpit;
        let route = cockpit.route.get_untracked();
        let settings = cockpit.settings.get_value();
        let serial = self.serial.get_value();
        spawn_local(async move {
            let path = format!("/api/sessions/{}/mark", encode(&id));
            let result = api::exchange::<()>(
                &settings,
                "PUT",
                &path,
                serde_json::to_string(&mark).ok(),
                REQUEST_TIMEOUT_MS,
            )
            .await;
            if !self.valid(serial) {
                return;
            }
            self.busy.set(false);
            if let Err(failure) = result {
                return self.error(failure);
            }
            if matches!(mark, ChatMark::Restore) {
                self.hits.update(|list| list.retain(|hit| hit.id != id));
                self.note.set("Restored".into());
            } else {
                self.library.mode.set(Mode::Closed);
            }
            if matches!(mark, ChatMark::Archive)
                && cockpit.route.get_untracked() == route
                && route.session == Some(id)
                && let Some(folder) = route.folder
            {
                cockpit.navigate(folder, None, true);
            }
            cockpit.refresh_sessions();
            cockpit.refresh_folders();
        });
    }
}

#[component]
pub fn Fork(
    #[prop(optional)] key: Option<u64>,
    #[prop(optional)] id: Option<String>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let library = library();
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let fork = move |_| {
        let route = cockpit.route.get_untracked();
        let Some(folder) = route.folder.clone() else {
            return;
        };
        let Some(session) = id.clone().or_else(|| route.session.clone()) else {
            return;
        };
        let item = match key {
            Some(key) => match cockpit.chat.get_value().and_then(|chat| chat.item_id(key)) {
                Some(item) => Some(item),
                None => return error.set(Some("Wait for the reply to be saved.".into())),
            },
            None => None,
        };
        let title = untrack(|| row(cockpit, &session)).map_or_else(|| "chat".into(), |s| s.title);
        let settings = cockpit.settings.get_value();
        let path = format!("/api/sessions/{}/fork", encode(&session));
        let body = serde_json::json!({"folder":folder,"title":title,"item":item}).to_string();
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let result =
                api::exchange::<protocol::NewSession>(&settings, "POST", &path, Some(body), 60_000)
                    .await;
            if busy.try_set(false).is_some() || cockpit.route.try_get_untracked() != Some(route) {
                return;
            }
            match result {
                Ok(new) => {
                    library.mode.set(Mode::Closed);
                    cockpit.sidebar_open.set(false);
                    cockpit.navigate(new.folder, Some(new.session_id), false);
                    cockpit.refresh_sessions();
                }
                Err(failure) => {
                    cockpit.check(&failure);
                    error.try_set(Some(failure.message()));
                }
            }
        });
    };
    view! {
        <button type="button" class=if key.is_some(){"reply-fork"}else{"button"} title=if key.is_some(){"Fork through this reply (Codex includes its whole turn)"}else{"Fork this chat"} disabled=busy on:click=fork>
            <Icon glyph=Glyph::Branch />{move || if busy.get(){"Forking…"}else{"Fork"}}
        </button>
        {move || error.get().map(|message|view!{<p class="group-note" role="alert">{message}</p>})}
    }
}

#[component]
pub fn Dialog() -> impl IntoView {
    let cockpit = use_cockpit();
    let library = library();
    let side = use_side();
    let mode = library.mode;
    let query = RwSignal::new(String::new());
    let dialog = NodeRef::<html::Dialog>::new();
    let field = NodeRef::<html::Input>::new();
    let search = Search {
        cockpit,
        library,
        serial: StoredValue::new(0),
        hits: RwSignal::default(),
        note: RwSignal::default(),
        error: RwSignal::default(),
        busy: RwSignal::new(false),
    };
    let open = move || mode.get() != Mode::Closed;
    let archive = move || mode.get() == Mode::Archived;
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if !open() {
            if dialog.open() {
                dialog.close();
            }
            query.set(String::new());
        } else if !dialog.open() {
            let _ = dialog.show_modal();
        }
    });
    Effect::new(move || {
        let which = mode.get();
        search.serial.update_value(|n| *n += 1);
        search.error.set(None);
        search.busy.set(false);
        search.hits.set(vec![]);
        search.note.set(String::new());
        if !matches!(which, Mode::All | Mode::Chat | Mode::Archived) {
            return;
        }
        let needle = query.get().trim().to_lowercase();
        if needle.is_empty() && which != Mode::Archived {
            return;
        }
        search.note.set("Searching…".into());
        spawn_local(search.find(which, needle, search.serial.get_value()));
    });
    Effect::new(move || {
        if let Some(field) = field.get() {
            let _ = field.focus();
        }
    });
    let title = move || match mode.get() {
        Mode::Chat => "Find in this chat",
        Mode::Archived => "Archived chats",
        Mode::Actions(_) => "Chat actions",
        _ => "Search chats",
    };
    view! {
        <dialog class="dialog library" node_ref=dialog aria-label=title on:close=move |_|mode.set(Mode::Closed)>
            <div class="dialog-head">
                <h2>{title}</h2>
                <button class="icon-button" type="button" aria-label="Close" on:click=move |_|mode.set(Mode::Closed)><Icon glyph=Glyph::Close /></button>
            </div>
            {move || if let Mode::Actions(chat)=mode.get() {
                let id=StoredValue::new(chat.session_id);
                let pin=if chat.pinned {ChatMark::Unpin}else{ChatMark::Pin};
                view!{
                    <p class="library-title">{chat.title}</p>
                    <button class="button" type="button" disabled=search.busy on:click=move |_|search.mark(id.get_value(),pin)>
                        <Icon glyph=Glyph::Pin />{if chat.pinned{"Unpin"}else{"Pin"}}
                    </button>
                    <Fork id=id.get_value() />
                    {(!chat.running && !chat.open_elsewhere).then(||view!{
                        <button class="button" type="button" disabled=search.busy on:click=move |_|search.mark(id.get_value(),ChatMark::Archive)>"Archive"</button>
                    })}
                }.into_any()
            } else if open() {
                view!{
                    <div class="library-query">
                        <input type="search" node_ref=field aria-label=title placeholder=move ||if archive(){"Filter by title"}else{"Search messages"} prop:value=query on:input=move |event|query.set(event_target_value(&event)) />
                        <button type="button" class="button" on:click=move |_|{query.set(String::new());mode.set(if untrack(archive){Mode::All}else{Mode::Archived});}>
                            {move ||if archive(){"Search"}else{"Archived"}}
                        </button>
                    </div>
                    <ul class="library-hits">
                        <For each=move ||search.hits.get() key=|hit|(hit.folder.clone(),hit.id.clone(),hit.message.as_ref().map(|m|m.0.clone())) let:hit>
                            {let id=hit.id.clone();let item=hit.message.as_ref().map(|m|m.0.clone());let folder=hit.folder.clone();
                            view!{
                                <li>
                                    <button type="button" class="session" disabled=search.busy on:click=move |_|{
                                        if untrack(archive) {return search.mark(id.clone(),ChatMark::Restore)}
                                        mode.set(Mode::Closed);
                                        cockpit.sidebar_open.set(false);
                                        if untrack(||side.is_covering()){side.close();}
                                        cockpit.changes.close();
                                        cockpit.navigate(folder.clone(),Some(id.clone()),false);
                                        library.jump.set(item.clone().map(|item|(id.clone(),item)));
                                    }>
                                        <span class="session-title">{hit.title}</span>
                                        <span class="session-meta"><AgentMark agent=hit.agent />{agent_name(hit.agent)}" · "{hit.folder}
                                            {move ||archive().then_some(" · Restore")}
                                        </span>
                                        {hit.message.map(|(_,text)|view!{<span class="excerpt">{text}</span>})}
                                    </button>
                                </li>
                            }}
                        </For>
                    </ul>
                    <p role="status" class="group-note">{search.note}</p>
                }.into_any()
            } else {().into_any()}}
            {move || search.error.get().map(|text|view!{<p class="error-box" role="alert">{text}</p>})}
        </dialog>
    }
}
