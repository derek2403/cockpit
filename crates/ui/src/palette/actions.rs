//! What can be done from the palette. A new action is one more entry in [`ACTIONS`].

use leptos::prelude::*;
use protocol::{Agent, HostKind};
use wasm_bindgen::JsCast;
use web_sys::HtmlElement;

use crate::icons::Glyph;
use crate::left::{self, Page};
use crate::library::Library;
use crate::state::Cockpit;
use crate::textsearch::TextSearch;

/// What the actions work with.
#[derive(Clone, Copy)]
pub struct Doors {
    pub cockpit: Cockpit,
    pub library: Library,
    pub search: TextSearch,
}

pub enum Run {
    Do(fn(Doors)),
    /// Presses the button that does it, by its selector. Without one there is no such action.
    Press(&'static str),
}

pub struct Action {
    pub name: &'static str,
    /// Other words for it, which find it too.
    pub also: &'static str,
    pub glyph: Glyph,
    pub run: Run,
    /// Whether there is anything to do it with now. Tracks what that depends on.
    pub when: fn(Doors) -> bool,
}

const fn action(name: &'static str, also: &'static str, glyph: Glyph, run: Run) -> Action {
    Action {
        name,
        also,
        glyph,
        run,
        when: |_| true,
    }
}

const fn if_folder(action: Action) -> Action {
    Action {
        when: has_folder,
        ..action
    }
}

fn has_folder(doors: Doors) -> bool {
    crate::changes::folder_on_screen(doors.cockpit).is_some()
}

fn start(doors: Doors, agent: Agent) {
    doors.cockpit.sidebar_open.set(false);
    doors.cockpit.new_chat(agent);
}

const fn files(kind: HostKind) -> Action {
    action(
        crate::host::labels(kind).files,
        "finder",
        Glyph::Folder,
        Run::Press(".topbar .files-button"),
    )
}

const fn status(kind: HostKind) -> Action {
    let keywords = match kind {
        HostKind::Mac => "awake clipboard processes temperature screen",
        HostKind::Server => "processes",
    };
    action(
        crate::host::labels(kind).title,
        keywords,
        Glyph::Laptop,
        Run::Press(".topbar .host-button"),
    )
}

pub static ACTIONS: &[Action] = &[
    if_folder(action(
        "New chat with Claude",
        "start session",
        Glyph::Plus,
        Run::Do(|doors| start(doors, Agent::Claude)),
    )),
    Action {
        when: |doors| has_folder(doors) && doors.cockpit.has_codex(),
        ..action(
            "New chat with Codex",
            "start session",
            Glyph::Plus,
            Run::Do(|doors| start(doors, Agent::Codex)),
        )
    },
    if_folder(action(
        "Search in files",
        "find text grep",
        Glyph::Search,
        Run::Do(|doors| doors.search.show()),
    )),
    action(
        "Search chats",
        "find messages",
        Glyph::Search,
        Run::Do(|doors| doors.library.search(false)),
    ),
    if_folder(action(
        "Find in this chat",
        "search messages",
        Glyph::Search,
        Run::Do(|doors| doors.library.search(true)),
    )),
    action(
        "Open folder\u{2026}",
        "project add",
        Glyph::Folder,
        Run::Do(|doors| doors.cockpit.opener.show()),
    ),
    action(
        "Clone repository\u{2026}",
        "git github download",
        Glyph::Download,
        Run::Do(|doors| doors.cockpit.opener.cloning.set(true)),
    ),
    action(
        "Show or hide the terminal",
        "shell console",
        Glyph::Terminal,
        Run::Do(|doors| doors.cockpit.toggle_drawer()),
    ),
    action(
        "Chats",
        "folders projects sidebar",
        Glyph::Chats,
        Run::Do(|doors| left::show(doors.cockpit, Page::Chats)),
    ),
    action(
        "Explorer",
        "files tree",
        Glyph::Files,
        Run::Do(|doors| left::show(doors.cockpit, Page::Explorer)),
    ),
    action(
        "Source control",
        "git changes commit diff push pull",
        Glyph::Branch,
        Run::Do(|doors| left::show(doors.cockpit, Page::Git)),
    ),
    action(
        "Run",
        "commands start test build",
        Glyph::Chevron,
        Run::Press(".rail-button[aria-label^=\"Run\"]"),
    ),
    action(
        "Brain",
        "tasks plan board memory",
        Glyph::Brain,
        Run::Do(|doors| left::show(doors.cockpit, Page::Brain)),
    ),
    Action {
        when: |_| crate::host::is_mac(),
        ..files(HostKind::Mac)
    },
    Action {
        when: |_| !crate::host::is_mac(),
        ..files(HostKind::Server)
    },
    Action {
        when: |_| crate::host::is_mac(),
        ..status(HostKind::Mac)
    },
    Action {
        when: |_| !crate::host::is_mac(),
        ..status(HostKind::Server)
    },
    action(
        "Scheduled prompts",
        "cron later repeat",
        Glyph::Clock,
        Run::Press(".schedule-button"),
    ),
    action(
        "Recent activity",
        "while you were away journal history finished failed",
        Glyph::Clock,
        Run::Do(|doors| doors.cockpit.away.recent(doors.cockpit)),
    ),
    action(
        "Previews",
        "localhost site browser",
        Glyph::Globe,
        Run::Press(".previews-button"),
    ),
    action(
        "Switch between light and dark",
        "theme appearance mode",
        Glyph::Moon,
        Run::Press(".theme-button"),
    ),
    action(
        "Settings",
        "preferences connection sound notifications devices",
        Glyph::Settings,
        Run::Press(".rail-button[aria-label=\"Settings\"]"),
    ),
];

fn button(selector: &str) -> Option<HtmlElement> {
    let found = document().query_selector(selector).ok().flatten();
    found?.dyn_into().ok()
}

impl Action {
    pub fn is_there(&self, doors: Doors) -> bool {
        (self.when)(doors)
            && match self.run {
                Run::Do(_) => true,
                Run::Press(selector) => button(selector).is_some(),
            }
    }

    pub fn run(&self, doors: Doors) {
        match self.run {
            Run::Do(work) => work(doors),
            Run::Press(selector) => {
                if let Some(button) = button(selector) {
                    button.click();
                }
            }
        }
    }
}
