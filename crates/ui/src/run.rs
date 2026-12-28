//! The commands saved for the folder on screen, how their last runs went, and the problems
//! that were found in the output. A page of the panel on the left.

mod commands;
mod form;
mod problems;

use std::collections::HashSet;

use leptos::prelude::*;
use protocol::{
    FixPrompt, FixRequest, RunAction, RunCommand, RunPage as Listing, RunResult, SaveCommands,
    SavedCommand, Severity,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, Failure, REQUEST_TIMEOUT_MS};
use crate::changes::folder_on_screen;
use crate::dom::storage;
use crate::icons::{Glyph, Icon};
use crate::route::encode;
use crate::state::{Cockpit, Connection, Remote, use_cockpit};
use crate::tabs::Tab;
use commands::{Commands, Suggestions};
use form::CommandForm;
use problems::Problems;

const FOLDED_KEY: &str = "cockpit.run-folded";

/// What is written into the prompt box of a folder, as soon as it is there.
#[derive(Debug, Clone, PartialEq)]
struct Note {
    folder: String,
    text: String,
}

#[derive(Clone, Copy)]
pub struct Runs {
    shown: RwSignal<Remote<Listing>>,
    /// Counts requests, so that a late answer cannot replace a newer one.
    asked: StoredValue<u32>,
    /// A change is on its way to the Mac.
    busy: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    /// The daemon is older than this page.
    is_missing: RwSignal<bool>,
    /// The command that is being added or changed.
    form: RwSignal<Option<RunCommand>>,
    /// The one just deleted, and where it was, for as long as it can be put back.
    deleted: RwSignal<Option<(usize, RunCommand)>>,
    folded: RwSignal<HashSet<String>>,
    note: RwSignal<Option<Note>>,
}

impl Runs {
    pub fn new() -> Self {
        let folded = storage::get(FOLDED_KEY).unwrap_or_default();
        let folded = folded.split(',').filter(|id| !id.is_empty());
        Self {
            shown: RwSignal::default(),
            asked: StoredValue::new(0),
            busy: RwSignal::new(false),
            error: RwSignal::new(None),
            is_missing: RwSignal::new(false),
            form: RwSignal::new(None),
            deleted: RwSignal::new(None),
            folded: RwSignal::new(folded.map(str::to_owned).collect()),
            note: RwSignal::new(None),
        }
    }

    /// Follows the folder on screen.
    pub fn watch(self, cockpit: Cockpit) {
        let usable = Memo::new(move |_| {
            let is_online = cockpit.connection.get() == Connection::Online;
            let folder = folder_on_screen(cockpit)?;
            Some((folder, is_online && is_trusted(cockpit)))
        });
        Effect::new(move |before: Option<Option<String>>| {
            let now = usable.get();
            let folder = now.as_ref().map(|(folder, _)| folder.clone());
            if before.is_some_and(|before| before != folder) {
                self.asked.update_value(|n| *n += 1);
                self.shown.set(Remote::default());
                self.error.set(None);
                self.form.set(None);
                self.deleted.set(None);
            }
            if now.is_some_and(|(_, is_usable)| is_usable) {
                self.refresh(cockpit);
            }
            folder
        });
    }

    pub fn changed(self, cockpit: Cockpit, folder: &str) {
        if untrack(|| folder_on_screen(cockpit)).as_deref() == Some(folder) {
            self.refresh(cockpit);
        }
    }

    /// How many errors were found.
    pub fn errors(self) -> usize {
        self.read(|page| {
            let problems = page.problems.iter();
            problems.filter(|p| p.severity == Severity::Error).count()
        })
    }

    fn read<T: Default>(self, f: impl FnOnce(&Listing) -> T) -> T {
        self.shown
            .with(|shown| shown.value.as_ref().map(f))
            .unwrap_or_default()
    }

    fn refresh(self, cockpit: Cockpit) {
        let Some(folder) = untrack(|| folder_on_screen(cockpit).filter(|_| is_trusted(cockpit)))
        else {
            return;
        };
        self.asked.update_value(|n| *n += 1);
        let ask = self.asked.get_value();
        spawn_local(async move {
            let result = request(cockpit, "GET", &url(&folder, ""), None::<()>).await;
            if self.asked.try_get_value() != Some(ask) {
                return;
            }
            self.is_missing.set(result == Err(Failure::NotFound));
            match result {
                Ok(page) => self.show(page),
                Err(Failure::NotFound) => self.shown.set(Remote::default()),
                Err(failure) => {
                    let error = Some(failure.message());
                    self.shown.update(|shown| shown.error = error);
                }
            }
        });
    }

    fn show(self, page: Listing) {
        self.shown.set(Remote {
            value: Some(page),
            error: None,
        });
    }

    /// Sends a change and shows what the Mac has then, if the folder is still on screen.
    fn send(
        self,
        cockpit: Cockpit,
        method: &'static str,
        wanted: impl Serialize + 'static,
        then: impl FnOnce(&Listing) + 'static,
    ) {
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        if self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        self.error.set(None);
        let asked = self.asked.get_value();
        spawn_local(async move {
            let result = request::<Listing>(cockpit, method, &url(&folder, ""), Some(wanted)).await;
            if self.busy.try_set(false).is_some()
                || untrack(|| folder_on_screen(cockpit)).as_ref() != Some(&folder)
            {
                return;
            }
            match result {
                Ok(page) => {
                    let is_latest = self.asked.get_value() == asked;
                    self.asked.update_value(|n| *n += 1);
                    self.show(page.clone());
                    then(&page);
                    if !is_latest {
                        // What was asked meanwhile may be newer: a quick command has ended
                        // before the answer about its start was here.
                        self.refresh(cockpit);
                    }
                }
                Err(failure) => {
                    self.error.set(Some(failure.message()));
                    self.refresh(cockpit);
                }
            }
        });
    }

    /// Replaces the list by a changed one.
    fn change(
        self,
        cockpit: Cockpit,
        edit: impl FnOnce(&mut Vec<RunCommand>),
        then: impl FnOnce(&Listing) + 'static,
    ) {
        let page = self.shown.with_untracked(|shown| shown.value.clone());
        let page = page.unwrap_or_default();
        let mut commands = page.commands.into_iter().map(|c| c.command).collect();
        edit(&mut commands);
        let wanted = SaveCommands {
            revision: page.revision,
            commands,
        };
        self.send(cockpit, "PUT", wanted, then);
    }

    /// Adds a new command, and also runs it if that is wanted.
    fn add(self, cockpit: Cockpit, command: RunCommand, and_run: bool) {
        self.change(
            cockpit,
            |all| all.push(command),
            move |page| {
                let id = page.commands.last().map(|saved| saved.command.id);
                if let Some(id) = id.filter(|_| and_run) {
                    self.start(cockpit, id);
                }
            },
        );
    }

    fn start(self, cockpit: Cockpit, id: u64) {
        self.send(cockpit, "POST", RunAction::Start { id }, |_| ());
    }

    fn stop(self, cockpit: Cockpit, id: u64) {
        self.send(cockpit, "POST", RunAction::Stop { id }, |_| ());
    }

    fn delete(self, cockpit: Cockpit, id: u64) {
        let at = self.position(id);
        let Some(at) = at else { return };
        let command = untrack(|| self.read(|page| page.commands[at].command.clone()));
        self.change(
            cockpit,
            |all| all.retain(|command| command.id != id),
            move |_| self.deleted.set(Some((at, command))),
        );
    }

    fn put_back(self, cockpit: Cockpit) {
        let Some((at, command)) = self.deleted.get_untracked() else {
            return;
        };
        self.change(
            cockpit,
            |all| all.insert(at.min(all.len()), RunCommand { id: 0, ..command }),
            move |_| self.deleted.set(None),
        );
    }

    fn position(self, id: u64) -> Option<usize> {
        let is_it = |saved: &SavedCommand| saved.command.id == id;
        untrack(|| self.read(|page| page.commands.iter().position(is_it)))
    }

    fn shift(self, cockpit: Cockpit, id: u64, by: isize) {
        let other = self.position(id).and_then(|at| at.checked_add_signed(by));
        self.change(
            cockpit,
            |all| {
                let at = all.iter().position(|command| command.id == id);
                if let (Some(at), Some(other)) = (at, other.filter(|other| *other < all.len())) {
                    all.swap(at, other);
                }
            },
            |_| (),
        );
    }

    fn show_output(self, cockpit: Cockpit, name: &str, last: &RunResult) {
        let folder = untrack(|| folder_on_screen(cockpit));
        if let (Some(folder), Some(terminal)) = (folder, &last.terminal) {
            cockpit
                .tabs
                .show_command(cockpit, folder, name.to_owned(), terminal);
        }
    }

    /// The command whose output a tab has or had.
    fn of_tab(self, cockpit: Cockpit, tab: &Tab) -> Option<u64> {
        let is_here = folder_on_screen(cockpit) == tab.folder;
        let (name, terminal) = (tab.command()?, tab.id.get());
        self.read(|page| command_of(&page.commands, &name, terminal.as_deref()))
            .filter(|_| is_here)
    }

    pub fn can_run_again(self, cockpit: Cockpit, tab: &Tab) -> bool {
        self.of_tab(cockpit, tab).is_some()
    }

    /// From the terminal that shows how it has ended.
    pub fn run_again(self, cockpit: Cockpit, tab: &Tab) {
        let Some(id) = untrack(|| self.of_tab(cockpit, tab)) else {
            return;
        };
        self.send(cockpit, "POST", RunAction::Start { id }, move |page| {
            let mut commands = page.commands.iter();
            if let Some(saved) = commands.find(|saved| saved.command.id == id)
                && let Some(last) = &saved.last
            {
                self.show_output(cockpit, &saved.command.name, last);
            }
        });
    }

    // ------------------------------------------------------------ prompts

    /// Puts a prompt about something that has failed into the prompt box. It is not sent.
    fn fix(self, cockpit: Cockpit, wanted: FixRequest) {
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        if self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        self.error.set(None);
        spawn_local(async move {
            let path = url(&folder, "/fix");
            let result = request::<FixPrompt>(cockpit, "POST", &path, Some(wanted)).await;
            if self.busy.try_set(false).is_some()
                || untrack(|| folder_on_screen(cockpit)).as_ref() != Some(&folder)
            {
                return;
            }
            match result {
                Ok(FixPrompt { text }) => self.write(cockpit, Note { folder, text }),
                Err(failure) => {
                    self.error.set(Some(failure.message()));
                    self.refresh(cockpit);
                }
            }
        });
    }

    fn write(self, cockpit: Cockpit, note: Note) {
        self.note.set(Some(note));
        // Whatever lies over the chat goes.
        cockpit.sidebar_open.set(false);
        cockpit.file_open.set(false);
        cockpit.changes.close();
        cockpit.brain.planning.set(false);
        if cockpit
            .route
            .with_untracked(|route| route.session.is_none())
        {
            cockpit.new_chat(cockpit.last_agent());
        }
    }

    /// For the prompt box of a chat in `folder`: what it is to have in it, after the draft
    /// that is there. Tracks it.
    pub fn take_note(self, folder: &str, draft: &str) -> Option<String> {
        let is_ours = self
            .note
            .with(|note| note.as_ref().is_some_and(|note| note.folder == folder));
        let note = is_ours.then(|| self.note.try_update(Option::take).flatten());
        note.flatten().map(|note| appended(draft, &note.text))
    }
}

/// By its latest run, or else by its name, unless others have the same: `Test` is found in the
/// files of many a folder.
fn command_of(commands: &[SavedCommand], name: &str, terminal: Option<&str>) -> Option<u64> {
    let has_it = |saved: &&SavedCommand| {
        let last = saved.last.as_ref();
        terminal.is_some() && last.and_then(|last| last.terminal.as_deref()) == terminal
    };
    let mut same = commands.iter().filter(|saved| saved.command.name == name);
    let by_name = same.next().filter(|_| same.next().is_none());
    let found = commands.iter().find(has_it).or(by_name)?;
    Some(found.command.id)
}

fn appended(draft: &str, text: &str) -> String {
    match draft.trim_end() {
        "" => format!("{text}\n"),
        draft => format!("{draft}\n\n{text}\n"),
    }
}

async fn request<T: DeserializeOwned>(
    cockpit: Cockpit,
    method: &str,
    path: &str,
    body: Option<impl Serialize>,
) -> Result<T, Failure> {
    let settings = cockpit.settings.try_get_value();
    let settings = settings.ok_or(Failure::Unreachable)?;
    let json = body.and_then(|body| serde_json::to_string(&body).ok());
    api::exchange(&settings, method, path, json, REQUEST_TIMEOUT_MS)
        .await
        .inspect_err(|failure| cockpit.check(failure))
}

fn url(folder: &str, action: &str) -> String {
    format!("/api/folders/{}/run{action}", encode(folder))
}

fn is_trusted(cockpit: Cockpit) -> bool {
    let name = cockpit.route.with(|route| route.folder.clone());
    cockpit.folders.with(|folders| {
        let mut list = folders.value.iter().flatten();
        list.any(|folder| Some(&folder.name) == name.as_ref() && folder.trusted)
    })
}

/// A part of the page under a line that folds it up, as in the source control.
#[component]
fn Section(
    id: &'static str,
    title: &'static str,
    #[prop(into)] count: Signal<usize>,
    /// The button at the end of the line.
    #[prop(into, optional)]
    action: ViewFn,
    children: ChildrenFn,
) -> impl IntoView {
    let folded = use_cockpit().runs.folded;
    let is_open = Memo::new(move |_| folded.with(|folded| !folded.contains(id)));
    let toggle = move |_| {
        folded.update(|folded| {
            if !folded.remove(id) {
                folded.insert(id.to_owned());
            }
        });
        let all: Vec<_> = folded.get_untracked().into_iter().collect();
        storage::set(FOLDED_KEY, &all.join(","));
    };
    view! {
        <section class="git-section run-section" class:is-open=is_open aria-label=title>
            <div class="git-line">
                <h3>
                    <button type="button" aria-expanded=move || is_open.get().to_string() on:click=toggle>
                        <Icon glyph=Glyph::Chevron />
                        {title}
                    </button>
                </h3>
                {action.run()}
                <span class="git-count">{count}</span>
            </div>
            <Show when=move || is_open.get()>{children()}</Show>
        </section>
    }
}

#[component]
pub fn RunPage() -> impl IntoView {
    let cockpit = use_cockpit();
    let runs = cockpit.runs;
    runs.refresh(cockpit);
    let is_loaded = Memo::new(move |_| runs.shown.with(|shown| shown.value.is_some()));
    let commands = Memo::new(move |_| runs.read(|page| page.commands.len()));
    let suggestions = Memo::new(move |_| runs.read(|page| page.suggestions.len()));
    let problems = Memo::new(move |_| runs.read(|page| page.problems.len()));
    let error = move || {
        let own = runs.error.get();
        own.or_else(|| runs.shown.with(|shown| shown.error.clone()))
    };
    let nothing = move || match () {
        () if folder_on_screen(cockpit).is_none() => {
            "Open a folder under Chats to run its commands here.".to_owned()
        }
        () if runs.is_missing.get() => format!(
            "cockpit on {} is too old for this. Update it there.",
            crate::host::current().name
        ),
        () if !is_trusted(cockpit) => {
            "Confirm in the chat that you trust this folder first.".into()
        }
        () if runs.shown.with(|shown| shown.error.is_some()) => String::new(),
        () => "Looking\u{2026}".into(),
    };
    let add = move |_| runs.form.set(Some(RunCommand::default()));
    view! {
        <section class="changes run-page" aria-labelledby="run-title">
            <div class="left-head">
                <h2 id="run-title">"Run"</h2>
                <Show when=move || is_loaded.get()>
                    <button type="button" class="icon-button" aria-label="Add a command" title="Add a command" on:click=add>
                        <Icon glyph=Glyph::Plus />
                    </button>
                </Show>
            </div>
            {move || error().map(|error| view! {
                <p class="error-box left-error" role="alert"><span>{error}</span></p>
            })}
            {move || runs.deleted.get().map(|(_, command)| view! {
                <p class="run-undo" role="status">
                    <span>{format!("Deleted \u{201c}{}\u{201d}", command.name)}</span>
                    <button type="button" class="button is-small" on:click=move |_| runs.put_back(cockpit)>"Undo"</button>
                </p>
            })}
            <div class="run-body">
                <Show when=move || is_loaded.get() fallback=move || view! { <p class="left-note">{nothing}</p> }>
                    <Show when=move || { commands.get() > 0 } fallback=move || view! {
                        <div class="run-empty">
                            <p>"Run your build, tests or dev server from here, and see what went wrong."</p>
                            <p class="muted">{move || if suggestions.get() > 0 {
                                "These were found in the project. Nothing runs until you tap it."
                            } else {
                                "Commands keep running when you leave the page."
                            }}</p>
                            <button type="button" class="button" on:click=add><Icon glyph=Glyph::Plus />"Add a command"</button>
                        </div>
                    }>
                        <Section id="commands" title="Commands" count=commands>
                            <Commands />
                        </Section>
                    </Show>
                    <Show when=move || { problems.get() > 0 }>
                        <Section id="problems" title="Problems" count=problems action=move || view! {
                            <button type="button" class="button is-small" disabled=runs.busy
                                title="Puts a prompt about all of them into the prompt box"
                                on:click=move |_| runs.fix(cockpit, FixRequest::Problems)
                            >"Fix all"</button>
                        }>
                            <Problems />
                        </Section>
                    </Show>
                    <Show when=move || { suggestions.get() > 0 }>
                        <Section id="suggestions" title="Suggestions" count=suggestions>
                            <Suggestions />
                        </Section>
                    </Show>
                </Show>
            </div>
            <CommandForm />
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tab_finds_its_own_command() {
        let saved = |id, name: &str, terminal: Option<&str>| SavedCommand {
            command: RunCommand {
                id,
                name: name.into(),
                ..Default::default()
            },
            last: terminal.map(|terminal| RunResult {
                terminal: Some(terminal.into()),
                ..Default::default()
            }),
        };
        let all = [
            saved(1, "Test", Some("a")),
            saved(2, "Test", Some("b")),
            saved(3, "Build", None),
        ];
        assert_eq!(command_of(&all, "Test", Some("b")), Some(2));
        assert_eq!(command_of(&all, "Old name", Some("a")), Some(1));
        assert_eq!(command_of(&all, "Test", Some("gone")), None);
        assert_eq!(command_of(&all, "Build", Some("gone")), Some(3));
        assert_eq!(command_of(&all, "Build", None), Some(3));
    }

    #[test]
    fn a_draft_is_never_lost() {
        assert_eq!(appended("", "Fix it"), "Fix it\n");
        assert_eq!(appended(" \n", "Fix it"), "Fix it\n");
        assert_eq!(
            appended("Look at\nthis \n", "Fix it"),
            "Look at\nthis\n\nFix it\n"
        );
    }
}
