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
    /// What went wrong with a button of a row, which has no room for it.
    Failed(String),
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

/// Pin and fork, beside renaming and deleting.
#[component]
pub fn Tools(session: String) -> impl IntoView {
    let cockpit = use_cockpit();
    let library = library();
    let busy = RwSignal::new(false);
    let id = StoredValue::new(session);
    let pinned = Memo::new(move |_| {
        id.with_value(|id| row(cockpit, id))
            .is_some_and(|s| s.pinned)
    });
    let label = move || match pinned.get() {
        true => "Unpin this chat",
        false => "Pin this chat to the top",
    };
    let toggle = move |_| {
        let mark = match pinned.get_untracked() {
            true => ChatMark::Unpin,
            false => ChatMark::Pin,
        };
        busy.set(true);
        spawn_local(async move {
            let result = mark_chat(cockpit, id.get_value(), mark).await;
            busy.try_set(false);
            if let Err(failure) = result {
                library.mode.set(Mode::Failed(failure.message()));
            }
        });
    };
    view! {
        <button type="button" class="icon-button chat-pin" aria-label=label title=label aria-pressed=move || pinned.get().to_string() disabled=busy on:click=toggle>
            <Icon glyph=Glyph::Pin />
        </button>
        <Fork id=id.get_value() />
    }
}

/// Also leaves a chat that was archived while it was on screen.
pub async fn mark_chat(cockpit: Cockpit, id: String, mark: ChatMark) -> Result<(), Failure> {
    let route = cockpit.route.get_untracked();
    let settings = cockpit.settings.get_value();
    let path = format!("/api/sessions/{}/mark", encode(&id));
    let json = serde_json::to_string(&mark).ok();
    api::exchange::<()>(&settings, "PUT", &path, json, REQUEST_TIMEOUT_MS)
        .await
        .inspect_err(|failure| cockpit.check(failure))?;
    // The list from the Mac takes a moment.
    if let ChatMark::Pin | ChatMark::Unpin = mark {
        cockpit.sessions.update(|sessions| {
            let mut chats = sessions.value.iter_mut().flatten();
            if let Some(chat) = chats.find(|chat| chat.session_id == id) {
                chat.pinned = matches!(mark, ChatMark::Pin);
            }
        });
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
    Ok(())
}

#[derive(Clone)]
struct Hit {
    folder: String,
    agent: Agent,
    id: String,
    title: String,
    messages: Vec<(String, String)>,
}

impl Hit {
    fn append(&self, hits: &mut Vec<Hit>, messages: impl Iterator<Item = (String, String)>) {
        let index = hits
            .iter()
            .position(|h| h.id == self.id && h.folder == self.folder)
            .unwrap_or_else(|| {
                hits.push(self.clone());
                hits.len() - 1
            });
        let hit = &mut hits[index];
        let mut seen: std::collections::HashSet<_> =
            hit.messages.iter().map(|m| m.0.clone()).collect();
        hit.messages
            .extend(messages.filter(|m| seen.insert(m.0.clone())));
    }

    fn new(folder: &str, s: SessionSummary) -> Self {
        Self {
            folder: folder.into(),
            agent: s.agent,
            id: s.session_id,
            title: s.title,
            messages: Vec::new(),
        }
    }
}

#[derive(Clone, Copy)]
struct Search {
    cockpit: Cockpit,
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
                        messages: Vec::new(),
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
                            chat.append(
                                hits,
                                page.hits.into_iter().map(|hit| (hit.item, hit.excerpt)),
                            );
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

    fn restore(self, id: String) {
        self.busy.set(true);
        self.error.set(None);
        let serial = self.serial.get_value();
        spawn_local(async move {
            let result = mark_chat(self.cockpit, id.clone(), ChatMark::Restore).await;
            if !self.valid(serial) {
                return;
            }
            self.busy.set(false);
            match result {
                Ok(()) => {
                    self.hits.update(|list| list.retain(|hit| hit.id != id));
                    self.note.set("Restored".into());
                }
                Err(failure) => self.error.set(Some(failure.message())),
            }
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
                    if key.is_none() {
                        library.mode.set(Mode::Failed(failure.message()));
                    } else {
                        error.try_set(Some(failure.message()));
                    }
                }
            }
        });
    };
    view! {
        <button type="button" class=if key.is_some(){"reply-fork"}else{"icon-button chat-fork"} title=if key.is_some(){"Fork through this reply (Codex includes its whole turn)"}else{"Fork this chat"} aria-label=key.is_none().then_some("Fork this chat") aria-busy=move || busy.get().to_string() disabled=busy on:click=fork>
            <Icon glyph=Glyph::Branch />{key.is_some().then_some(move || if busy.get(){"Forking…"}else{"Fork"})}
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
            crate::dom::show_modal(&dialog);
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
        Mode::Failed(_) => "That did not work",
        _ => "Search chats",
    };
    view! {
        <dialog class="dialog library" node_ref=dialog aria-label=title on:close=move |_|mode.set(Mode::Closed)>
            <div class="dialog-head">
                <h2>{title}</h2>
                <button class="icon-button" type="button" aria-label="Close" on:click=move |_|mode.set(Mode::Closed)><Icon glyph=Glyph::Close /></button>
            </div>
            {move || if let Mode::Failed(message)=mode.get() {
                view!{<p role="alert">{message}</p>}.into_any()
            } else if open() {
                view!{
                    <div class="library-query">
                        <input type="search" node_ref=field aria-label=title placeholder=move ||if archive(){"Filter by title"}else{"Search messages"} prop:value=query on:input=move |event|query.set(event_target_value(&event)) />
                        <button type="button" class="button" on:click=move |_|{query.set(String::new());mode.set(if untrack(archive){Mode::All}else{Mode::Archived});}>
                            {move ||if archive(){"Search"}else{"Archived"}}
                        </button>
                    </div>
                    <ul class="library-hits">
                        <For each=move ||search.hits.get() key=|hit|(hit.folder.clone(),hit.id.clone(),hit.messages.len()) let:hit>
                            {let id=hit.id.clone();let folder=hit.folder.clone();
                            let open=Callback::new(move |item:Option<String>|{
                                if untrack(archive) {return search.restore(id.clone())}
                                mode.set(Mode::Closed);
                                cockpit.sidebar_open.set(false);
                                if untrack(||side.is_covering()){side.close();}
                                cockpit.changes.close();
                                cockpit.navigate(folder.clone(),Some(id.clone()),false);
                                library.jump.set(item.map(|item|(id.clone(),item)));
                            });
                            let count=hit.messages.len();
                            let first=hit.messages.first().map(|m|m.0.clone());
                            let title=hit.title.clone();
                            view!{
                                <li>
                                    <button type="button" class="session" disabled=search.busy on:click=move |_|open.run(first.clone())>
                                        <span class="session-title">{hit.title}</span>
                                        <span class="session-meta"><AgentMark agent=hit.agent />{agent_name(hit.agent)}" · "{hit.folder}
                                            {(count>0).then(||format!(" · {}",crate::format::plural(count as u32,"message")))}
                                            {move ||archive().then_some(" · Restore")}
                                        </span>
                                    </button>
                                    {hit.messages.into_iter().enumerate().filter(|(i,(_,text))|*i!=0||text.trim()!=title.trim()).map(|(_, (item,text))|view!{
                                        <button class="session result-message" type="button" on:click=move |_|open.run(Some(item.clone()))><span class="excerpt">{text}</span></button>
                                    }).collect_view()}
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

#[test]
fn combine_hits_per_conversation_and_keep_distinct_jumps() {
    let mut chat = Hit {
        folder: "shop".into(),
        agent: Agent::Codex,
        id: "one".into(),
        title: "Title".into(),
        messages: vec![],
    };
    let mut hits = vec![chat.clone()];
    for id in ["a", "b", "a"] {
        chat.append(&mut hits, std::iter::once((id.into(), "Title".into())));
    }
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].messages.len(), 2);
    chat.folder = "other".into();
    chat.append(&mut hits, std::iter::once(("a".into(), "Title".into())));
    assert_eq!(hits.len(), 2);
}
