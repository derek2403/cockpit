//! What differs from the last commit in the folder on screen, to look at, commit, push or undo.
//! The list is a page of the panel on the left, and one file's diff lies over the chat.

mod blocks;
mod branches;
mod comments;
mod conflicts;
mod discard;
mod files;
mod graph;
mod history;
mod menu;
mod pulls;
mod secrets;
mod section;
mod sync;
mod worktrees;

pub use files::marks;

use std::collections::{HashMap, HashSet};

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{
    ChangeKind, ChangedFile, Changes, CommitRequest, Committed, DiffRequest, FileDiff, PickedFile,
    PushRequest,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, Failure, REQUEST_TIMEOUT_MS};
use crate::chat::{Chat, Phase};
use crate::dom::{listen, sleep};
use crate::format::{plural, strip_ansi};
use crate::highlight;
use crate::icons::{Glyph, Icon};
use crate::opener::{Standing, standing};
use crate::route::{Route, encode};
use crate::state::{Cockpit, Connection, Drawer, Remote, use_cockpit};
use crate::tools::spelled_out;
use branches::{BranchButton, Chooser};
use files::ChangedFiles;
use history::{Commits, Past};
use menu::{Choice, Door, Menu};
use sync::{NextStep, Step};

/// The daemon gives up earlier and says so.
const LONG_TIMEOUT_MS: u32 = 330_000;
/// What changes under the finger that is about to commit must not go along.
const REST_MS: u32 = 1_000;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Doing {
    Commit,
    Push,
    Pull,
    Fetch,
    Switch,
    Create,
    Discard,
    BringBack,
    Solve,
    Finish,
    Stop,
    Merge,
}

impl Doing {
    fn words(self) -> &'static str {
        match self {
            Doing::Commit => "Committing\u{2026}",
            Doing::Push => "Pushing\u{2026}",
            Doing::Pull => "Pulling\u{2026}",
            Doing::Fetch => "Fetching\u{2026}",
            Doing::Switch => "Switching\u{2026}",
            Doing::Create => "Creating\u{2026}",
            Doing::Discard => "Discarding\u{2026}",
            Doing::BringBack => "Bringing back\u{2026}",
            Doing::Solve => "Saving\u{2026}",
            Doing::Finish => "Finishing\u{2026}",
            Doing::Stop => "Stopping\u{2026}",
            Doing::Merge => "Merging\u{2026}",
        }
    }
}

/// The file whose diff is on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Opened {
    /// The id of the commit that has changed it; `None` for what is not committed yet.
    commit: Option<String>,
    path: String,
}

/// The changes of the folder on screen.
#[derive(Clone, Copy)]
pub struct Review {
    open: RwSignal<Option<Opened>>,
    shown: RwSignal<Remote<Changes>>,
    comments: RwSignal<Vec<String>>,
    past: Past,
    is_loading: RwSignal<bool>,
    /// Counts requests, so that a late answer cannot replace a newer one.
    asked: StoredValue<u32>,
    /// The paths that the next commit is to take, by folder. Without any it takes them all.
    staged: RwSignal<HashMap<String, HashSet<String>>>,
    /// Of those, the files that it takes only in part.
    parts: RwSignal<blocks::Parts>,
    folded: RwSignal<Vec<String>>,
    /// Messages not used yet, by folder.
    messages: RwSignal<HashMap<String, String>>,
    allow_secrets: RwSignal<bool>,
    doing: RwSignal<Option<Doing>>,
    is_resting: RwSignal<bool>,
    outcome: RwSignal<Option<Result<String, String>>>,
    /// What keeps the last commit from being made, until the user has decided.
    stopped: RwSignal<Option<secrets::Stopped>>,
    /// Whether that commit was to be pushed.
    then_push: StoredValue<bool>,
    /// How the outcome can be undone.
    undo: RwSignal<Option<String>>,
}

impl Review {
    pub fn new() -> Self {
        Self {
            open: RwSignal::new(None),
            shown: RwSignal::default(),
            comments: RwSignal::default(),
            past: Past::new(),
            is_loading: RwSignal::new(false),
            asked: StoredValue::new(0),
            staged: RwSignal::default(),
            parts: RwSignal::default(),
            folded: RwSignal::new(section::remembered()),
            messages: RwSignal::default(),
            allow_secrets: RwSignal::new(false),
            doing: RwSignal::new(None),
            is_resting: RwSignal::new(false),
            outcome: RwSignal::new(None),
            stopped: RwSignal::new(None),
            then_push: StoredValue::new(false),
            undo: RwSignal::new(None),
        }
    }

    pub fn is_open(self) -> bool {
        self.open.with(Option::is_some)
    }

    /// Follows the folder on screen and the runs in it.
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
                self.open.set(None);
                self.is_loading.set(false);
                self.shown.set(Remote::default());
                self.past.reset();
                self.allow_secrets.set(false);
                self.outcome.set(None);
                self.stopped.set(None);
                self.undo.set(None);
            }
            if now.is_some_and(|(_, is_usable)| is_usable) {
                self.refresh(cockpit);
            }
            folder
        });
        // Changes made in another app while cockpit was in the background.
        listen(&window(), "focus", move |_| {
            if untrack(|| self.is_ready(cockpit) && !self.is_loading.get()) {
                self.refresh(cockpit);
            }
        });
        // The end of a run elsewhere; the daemon's own may be too short to be seen here.
        let is_running = Memo::new(move |_| is_running(cockpit));
        Effect::new(move |before: Option<bool>| {
            let now = is_running.get();
            if before == Some(true) && !now {
                self.refresh(cockpit);
            }
            now
        });
        // Another chat, or the terminal, is wanted on screen instead.
        Effect::new(move |before: Option<Route>| {
            let route = cockpit.route.get();
            if before.is_some_and(|before| before != route) {
                self.comments.update(Vec::clear);
                self.open.set(None);
            }
            route
        });
        Effect::new(move || {
            // A file takes the same place.
            if cockpit.drawer.get() == Drawer::Open || cockpit.file_open.get() {
                self.open.set(None);
            }
        });
    }

    pub fn run_finished(self, cockpit: Cockpit, folder: &str) {
        if untrack(|| folder_on_screen(cockpit)).as_deref() == Some(folder) {
            self.refresh(cockpit);
        }
    }

    fn open(self, cockpit: Cockpit, opened: Opened) {
        cockpit.file_open.set(false);
        cockpit.sidebar_open.set(false);
        self.open.set(Some(opened));
    }

    pub fn close(self) {
        self.open.set(None);
    }

    /// How many files are different.
    pub fn count(self) -> u32 {
        self.read(|changes| changes.total)
    }

    fn refresh(self, cockpit: Cockpit) {
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        if !untrack(|| is_trusted(cockpit)) {
            return;
        }
        self.asked.update_value(|n| *n += 1);
        let ask = self.asked.get_value();
        self.is_loading.set(true);
        spawn_local(async move {
            let Some(settings) = cockpit.settings.try_get_value() else {
                return;
            };
            let path = url(&folder, "");
            let result = api::exchange(&settings, "GET", &path, None, REQUEST_TIMEOUT_MS).await;
            if self.asked.try_get_value() != Some(ask) {
                return;
            }
            self.is_loading.set(false);
            match result {
                Ok(changes) => self.show(&folder, changes, true),
                // A daemon that predates this.
                Err(Failure::NotFound) => self.shown.set(Remote::default()),
                Err(failure) => {
                    cockpit.check(&failure);
                    self.shown
                        .update(|shown| shown.error = Some(failure.message()));
                }
            }
        });
    }

    fn show(self, folder: &str, changes: Changes, may_rest: bool) {
        let is_news = self.shown.with_untracked(|shown| {
            let before = shown.value.as_ref();
            before.is_some_and(|before| before.files != changes.files)
        });
        if may_rest && is_news {
            self.is_resting.set(true);
            spawn_local(async move {
                sleep(REST_MS).await;
                self.is_resting.try_set(false);
            });
        }
        // Committed, or as it was before.
        let is_gone = self.open.with_untracked(|open| {
            let files = changes.files.iter().map(|file| &file.path);
            let merging = changes.merging.iter().flat_map(|merging| &merging.files);
            let mut files = files.chain(merging.map(|file| &file.path));
            open.as_ref()
                .filter(|open| open.commit.is_none())
                .is_some_and(|open| !files.any(|path| *path == open.path))
        });
        if is_gone {
            self.open.set(None);
        }
        self.staged.update(|staged| {
            if let Some(staged) = staged.get_mut(folder) {
                staged.retain(|path| changes.files.iter().any(|file| file.path == *path));
            }
        });
        self.shown.set(Remote {
            value: Some(changes),
            error: None,
        });
    }

    fn read<T: Default>(self, f: impl FnOnce(&Changes) -> T) -> T {
        self.shown
            .with(|shown| shown.value.as_ref().map(f))
            .unwrap_or_default()
    }

    /// Those that a commit has changed, or else those that are not committed yet.
    fn files<T: Default>(self, opened: &Opened, f: impl FnOnce(&[ChangedFile]) -> T) -> T {
        match &opened.commit {
            Some(id) => self.past.files_of(id, f),
            None => self.read(|changes| f(&changes.files)),
        }
    }

    /// Those that are staged, and all others.
    fn divided(self, cockpit: Cockpit) -> (Vec<ChangedFile>, Vec<ChangedFile>) {
        let folder = folder_on_screen(cockpit).unwrap_or_default();
        let files = self.read(|changes| changes.files.clone());
        self.staged.with(|staged| {
            let staged = staged.get(&folder);
            files.into_iter().partition(|file| {
                file.blocked.is_none() && staged.is_some_and(|paths| paths.contains(&file.path))
            })
        })
    }

    /// What a commit takes.
    fn picked(self, cockpit: Cockpit) -> Vec<ChangedFile> {
        let (staged, mut others) = self.divided(cockpit);
        if !staged.is_empty() {
            return staged;
        }
        others.retain(|file| file.blocked.is_none() && !file.secret);
        others
    }

    fn stage(self, cockpit: Cockpit, path: String, is_wanted: bool) {
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        self.allow_secrets.set(false);
        self.whole(&folder, Some(&path));
        self.staged.update(|staged| {
            let paths = staged.entry(folder).or_default();
            if is_wanted {
                paths.insert(path);
            } else {
                paths.remove(&path);
            }
        });
    }

    /// Forgets which parts of a file, or of all files, are staged.
    fn whole(self, folder: &str, path: Option<&str>) {
        self.parts
            .update(|parts| match (path, parts.get_mut(folder)) {
                (Some(path), Some(files)) => {
                    files.remove(path);
                }
                _ => {
                    parts.remove(folder);
                }
            });
    }

    /// Those that may hold secrets are only ever staged one by one.
    fn stage_all(self, cockpit: Cockpit, is_wanted: bool) {
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        let files = untrack(|| self.read(|changes| changes.files.clone()));
        let files = files.into_iter();
        let plain = files.filter(|file| file.blocked.is_none() && !file.secret);
        self.allow_secrets.set(false);
        self.whole(&folder, None);
        self.staged.update(|staged| {
            let paths = staged.entry(folder).or_default();
            if is_wanted {
                paths.extend(plain.map(|file| file.path));
            } else {
                paths.clear();
            }
        });
    }

    fn message(self, cockpit: Cockpit) -> String {
        let folder = folder_on_screen(cockpit).unwrap_or_default();
        self.messages
            .with(|messages| messages.get(&folder).cloned())
            .unwrap_or_default()
    }

    fn has_message(self, cockpit: Cockpit) -> bool {
        !self.message(cockpit).trim().is_empty()
    }

    /// Whether only the message may be missing.
    fn can_commit(self, cockpit: Cockpit) -> bool {
        let picked = self.picked(cockpit);
        self.is_ready(cockpit)
            && !self.is_resting.get()
            && !picked.is_empty()
            && (self.allow_secrets.get() || !picked.iter().any(|file| file.secret))
            && self.read(|changes| changes.blocked.is_none())
    }

    fn is_ready(self, cockpit: Cockpit) -> bool {
        self.doing.get().is_none() && cockpit.connection.get() == Connection::Online
    }

    /// `then_push` is for a commit that went without a word from git, and `anyway` for one whose
    /// secrets the user has read about.
    fn commit(self, cockpit: Cockpit, then_push: bool, anyway: Option<String>) {
        if !untrack(|| self.can_commit(cockpit) && self.has_message(cockpit)) {
            return;
        }
        self.then_push.set_value(then_push);
        let picked = untrack(|| self.picked(cockpit));
        let shown = self.shown.with_untracked(|shown| shown.value.clone());
        let shown = shown.unwrap_or_default();
        let wanted = CommitRequest {
            message: untrack(|| self.message(cockpit)),
            branch: shown.branch,
            head: shown.head,
            files: picked
                .into_iter()
                .map(|file| PickedFile {
                    blocks: untrack(|| self.part(cockpit, &file.path))
                        .map(|blocks| blocks.into_iter().collect()),
                    path: file.path,
                    fingerprint: file.fingerprint,
                })
                .collect(),
            allow_secrets: self.allow_secrets.get_untracked(),
            anyway,
        };
        self.act(
            cockpit,
            Doing::Commit,
            wanted,
            move |folder, done: Committed| {
                self.messages.update(|messages| {
                    messages.remove(folder);
                });
                // The rest of a file that was taken in part is not staged.
                self.whole(folder, None);
                self.staged.update(|staged| {
                    staged.remove(folder);
                });
                let commit = done.commit;
                let mut words = format!("Committed {}: {}", commit.id, commit.subject);
                if then_push && done.warning.is_none() {
                    let folder = folder.to_owned();
                    // Once this commit is on screen, as a push is of what is shown there.
                    spawn_local(async move {
                        if untrack(|| folder_on_screen(cockpit)).as_ref() == Some(&folder) {
                            self.push(cockpit);
                        }
                    });
                }
                for note in [done.warning, secrets::unchecked(&done.unchecked)] {
                    words += &note.map(|note| format!("\n{note}")).unwrap_or_default();
                }
                (words, done.changes)
            },
        );
    }

    fn push(self, cockpit: Cockpit) {
        let Some(shown) = self.shown.with_untracked(|shown| shown.value.clone()) else {
            return;
        };
        let (Some(branch), Some(head)) = (shown.branch, shown.head) else {
            return;
        };
        if !untrack(|| self.is_ready(cockpit)) {
            return;
        }
        let confirmed = shown.push.needs_confirmation;
        if confirmed {
            let target = shown
                .push
                .upstream
                .clone()
                .unwrap_or_else(|| format!("origin/{branch}"));
            let question = format!(
                "Push {branch} at {} to {target}?\n{}",
                head.chars().take(8).collect::<String>(),
                shown.push.url.as_deref().unwrap_or_default()
            );
            if !window().confirm_with_message(&question).unwrap_or(false) {
                return;
            }
        }
        let wanted = PushRequest {
            confirmed,
            branch,
            head,
            set_upstream: shown.push.upstream.is_none(),
        };
        self.act(cockpit, Doing::Push, wanted, |_, changes: Changes| {
            let there = changes.push.upstream.clone();
            let there = there.unwrap_or_else(|| "the remote".into());
            (format!("Pushed to {there}"), changes)
        });
    }

    fn act<T: DeserializeOwned + 'static>(
        self,
        cockpit: Cockpit,
        doing: Doing,
        wanted: impl Serialize,
        done: impl FnOnce(&str, T) -> (String, Changes) + 'static,
    ) {
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        let action = match doing {
            Doing::Commit => "commit",
            Doing::Push => "push",
            Doing::Pull => "pull",
            Doing::Fetch => "fetch",
            Doing::Switch => "switch",
            Doing::Create => "create",
            Doing::Discard => "discard",
            Doing::BringBack => "bring-back",
            Doing::Solve => "solve",
            Doing::Finish | Doing::Stop => "finish",
            Doing::Merge => "merge",
        };
        let json = serde_json::to_string(&wanted).ok();
        self.doing.set(Some(doing));
        self.outcome.set(None);
        self.stopped.set(None);
        self.undo.set(None);
        spawn_local(async move {
            let settings = cockpit.settings.try_get_value().unwrap_or_default();
            let path = url(&folder, action);
            let result = api::exchange(&settings, "POST", &path, json, LONG_TIMEOUT_MS).await;
            if self.doing.try_set(None).is_some() {
                return;
            }
            let is_here = untrack(|| folder_on_screen(cockpit)).as_ref() == Some(&folder);
            match result {
                Ok(answer) => {
                    let (words, changes) = done(&folder, answer);
                    if is_here {
                        // Newer than anything that is still on its way.
                        self.asked.update_value(|n| *n += 1);
                        self.is_loading.set(false);
                        self.allow_secrets.set(false);
                        self.show(&folder, changes, false);
                        self.outcome.set(Some(Ok(words)));
                    }
                }
                Err(failure) => {
                    cockpit.check(&failure);
                    if let Failure::Stopped(found) = failure {
                        if is_here {
                            let found = *found;
                            self.stopped.set(Some(secrets::Stopped { found, doing }));
                        }
                    } else if is_here {
                        let mut words = reason(&failure, doing);
                        let has_parts = self.parts.with_untracked(|parts| {
                            parts.get(&folder).is_some_and(|files| !files.is_empty())
                        });
                        if doing == Doing::Commit && has_parts && failure == Failure::Conflict {
                            words += " Open each file marked \"part\" to check what is staged.";
                        }
                        self.outcome.set(Some(Err(words)));
                        // A hook may have changed files.
                        self.refresh(cockpit);
                    }
                }
            }
        });
    }
}

fn reason(failure: &Failure, doing: Doing) -> String {
    let done = match doing {
        Doing::Commit => "committed",
        Doing::Push => "pushed",
        Doing::Pull => "pulled",
        Doing::Fetch => "fetched",
        Doing::Switch => "switched",
        Doing::Create => "created",
        Doing::Discard => "discarded",
        Doing::BringBack => "brought back",
        Doing::Solve => "saved",
        Doing::Finish => "finished",
        Doing::Stop => "stopped",
        Doing::Merge => "merged",
    };
    match failure {
        Failure::Conflict => format!(
            "Nothing was {done}, as something has changed since it was shown. Look again at \
             what is there now."
        ),
        Failure::Unreachable => {
            format!(
                "{} did not answer. It may still have {done}; refresh to see.",
                crate::host::current().subject
            )
        }
        failure => strip_ansi(&failure.message()),
    }
}

fn url(folder: &str, action: &str) -> String {
    let slash = if action.is_empty() { "" } else { "/" };
    format!("/api/folders/{}/changes{slash}{action}", encode(folder))
}

pub fn folder_on_screen(cockpit: Cockpit) -> Option<String> {
    let folder = cockpit.route.with(|route| route.folder.clone())?;
    (standing(cockpit) == Standing::Open).then_some(folder)
}

fn of_folder(cockpit: Cockpit, is: impl Fn(&protocol::FolderInfo) -> bool) -> bool {
    let name = cockpit.route.with(|route| route.folder.clone());
    cockpit.folders.with(|folders| {
        let mut list = folders.value.iter().flatten();
        list.any(|folder| Some(&folder.name) == name.as_ref() && is(folder))
    })
}

fn is_trusted(cockpit: Cockpit) -> bool {
    of_folder(cockpit, |folder| folder.trusted)
}

pub fn is_running(cockpit: Cockpit) -> bool {
    of_folder(cockpit, |folder| folder.running)
}

/// Handover belongs to the open chat. Its draft and the default for New chat
/// both stay as they were.
#[component]
fn ReviewDialog(chat: Chat, door: Door) -> impl IntoView {
    let cockpit = use_cockpit();
    let review = cockpit.changes;
    let starting = RwSignal::new(false);
    let available = move || {
        chat.phase.try_get() == Some(Phase::Ready)
            // A new chat has nothing to hand over yet.
            && chat.entries.try_with(|all| !all.is_empty()) == Some(true)
            && is_trusted(cockpit)
            && review.shown.with(|shown| {
                shown.error.is_none()
                    && shown
                        .value
                        .as_ref()
                        .is_some_and(|changes| changes.total > 0 || changes.head.is_some())
            })
    };
    let disabled = move || {
        starting.get()
            || !review.is_ready(cockpit)
            || review.is_loading.get()
            || chat.sending.try_get().unwrap_or(true)
    };
    let dialog = NodeRef::<leptos::html::Dialog>::new();
    let codex = RwSignal::new(false);
    let target = RwSignal::new(String::new());
    let reference = RwSignal::new(String::new());
    let focus = RwSignal::new(String::new());
    let choices = RwSignal::new(Vec::<(String, String)>::new());
    let open = Callback::new(move |()| {
        codex.set(untrack(|| cockpit.has_codex() && !chat.codex.get()));
        reference.set(String::new());
        focus.set(String::new());
        target.set(
            if untrack(|| review.count()) > 0 {
                "local"
            } else {
                "commit"
            }
            .into(),
        );
        if let Some(d) = dialog.get_untracked() {
            crate::dom::show_modal(&d);
        }
    });
    door.leads_to(move || available() && !disabled(), open);
    Effect::new(move || {
        let kind = target.get();
        choices.set(vec![]);
        if kind != "branch" && kind != "commit" {
            return;
        }
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        let settings = cockpit.settings.get_value();
        spawn_local(async move {
            let list = if kind == "branch" {
                api::exchange::<protocol::Branches>(
                    &settings,
                    "GET",
                    &url(&folder, "branches"),
                    None,
                    REQUEST_TIMEOUT_MS,
                )
                .await
                .ok()
                .map(|bs| {
                    bs.list
                        .into_iter()
                        .map(|b| {
                            let name = match b.remote {
                                Some(r) => format!("{r}/{}", b.name),
                                None => b.name,
                            };
                            (name, b.subject)
                        })
                        .collect()
                })
            } else {
                api::exchange::<protocol::History>(
                    &settings,
                    "GET",
                    &url(&folder, "history?skip=0"),
                    None,
                    REQUEST_TIMEOUT_MS,
                )
                .await
                .ok()
                .map(|h| {
                    h.commits
                        .into_iter()
                        .map(|c| (c.short, c.subject))
                        .collect()
                })
            };
            if target.try_get_untracked() == Some(kind) {
                choices.set(list.unwrap_or_default());
            }
        });
    });
    let invalid = move || {
        disabled()
            || match target.get().as_str() {
                "local" => review.count() == 0,
                _ => reference.with(|v| v.trim().is_empty()),
            }
    };
    let start = move |_| {
        if untrack(invalid) {
            return;
        }
        let before = cockpit.route.get_untracked();
        let (Some(folder), Some(source)) = (before.folder.clone(), before.session.clone()) else {
            return;
        };
        if !chat.is_session(&source) {
            return;
        }
        let value = reference.get_untracked().trim().to_owned();
        let wanted = protocol::ReviewRequest {
            agent: if codex.get_untracked() {
                protocol::Agent::Codex
            } else {
                protocol::Agent::Claude
            },
            target: match target.get_untracked().as_str() {
                "branch" => protocol::ReviewTarget::BaseBranch { branch: value },
                "commit" => protocol::ReviewTarget::Commit { sha: value },
                _ => protocol::ReviewTarget::UncommittedChanges,
            },
            focus: focus.get_untracked(),
        };
        if let Some(d) = dialog.get_untracked() {
            d.close();
        }
        starting.set(true);
        spawn_local(async move {
            let Some(settings) = cockpit.settings.try_get_value() else {
                return;
            };
            let result = api::review(&settings, &folder, &source, &wanted).await;
            if starting.try_set(false).is_some()
                || cockpit.route.try_get_untracked() != Some(before)
            {
                return;
            }
            match result {
                Ok(new) => {
                    cockpit.sidebar_open.set(false);
                    cockpit.navigate(new.folder, Some(new.session_id), false);
                }
                Err(failure) => {
                    cockpit.check(&failure);
                    review.outcome.set(Some(Err(failure.message())));
                    review.refresh(cockpit);
                }
            }
        });
    };
    view! {
        <Show when=available>
            <dialog class="dialog review-menu" node_ref=dialog aria-label="Review changes"
                on:keydown=move |e| {
                    use wasm_bindgen::JsCast;
                    if e.key()=="Enter" && e.target().is_some_and(|t|t.is_instance_of::<web_sys::HtmlInputElement>()){
                        e.prevent_default();
                    }
                    e.stop_propagation();
                }>
                <div class="dialog-head"><h2>"Review changes"</h2></div>
                <Show when=move ||cockpit.has_codex()>
                    <label>"Reviewer"<select prop:value=move ||if codex.get(){"codex"}else{"claude"}
                        on:change=move |e|codex.set(event_target_value(&e)=="codex")>
                        <option value="claude">"Claude"</option><option value="codex">"Codex"</option>
                    </select></label>
                </Show>
                <label>"Review"<select prop:value=target on:change=move |e|{reference.set(String::new());target.set(event_target_value(&e))}>
                    <option value="local" disabled=move ||review.count()==0>{move || format!("Uncommitted changes ({})", review.count())}</option>
                    <option value="branch" disabled=move ||review.read(|c|c.head.is_none())>"Against a branch"</option>
                    <option value="commit" disabled=move ||review.read(|c|c.head.is_none())>"One commit"</option>
                </select></label>
                <Show when=move ||target.get()!="local">
                    <label>{move ||if target.get()=="branch"{"Base branch"}else{"Commit ID"}}
                        <input list="review-refs" autocomplete="off" autocapitalize="none" prop:value=reference on:input=move |e|reference.set(event_target_value(&e))/>
                    </label>
                    <datalist id="review-refs">{move ||choices.get().into_iter().map(|(id,title)|view!{<option value=id label=title/>}).collect_view()}</datalist>
                </Show>
                <label>"Focus (optional)"<input maxlength="256" prop:value=focus on:input=move |e|focus.set(event_target_value(&e))/></label>
                <div class="dialog-actions">
                    <button type="button" class="button" on:click=move |_|if let Some(d)=dialog.get_untracked(){d.close()}>"Cancel"</button>
                    <button type="button" class="button is-primary" disabled=invalid on:click=start>{move ||if codex.get(){"Review with Codex"}else{"Review with Claude"}}</button>
                </div>
            </dialog>
        </Show>
    }
}

#[component]
pub fn GitPage() -> impl IntoView {
    let cockpit = use_cockpit();
    let side = crate::panel::use_side();
    let review = cockpit.changes;
    review.refresh(cockpit);
    let is_there = Memo::new(move |_| review.read(|changes| changes.is_repository));
    let place = move || {
        review.read(|changes| {
            let branch = match (&changes.branch, &changes.head) {
                (Some(branch), _) => branch.clone(),
                (None, Some(head)) => {
                    format!("Not on a branch, at {}", head.get(..7).unwrap_or(head))
                }
                (None, None) => String::new(),
            };
            match changes.within.as_str() {
                "" => branch,
                within => format!("{branch} \u{b7} only {within}, a part of its repository"),
            }
        })
    };
    let has_files = Memo::new(move |_| review.read(|changes| !changes.files.is_empty()));
    let is_loaded = move || review.shown.with(|shown| shown.value.is_some());
    let error = move || review.shown.with(|shown| shown.error.clone());
    let left_out = move || {
        review.read(|changes| {
            let shown = changes.files.len() as u32;
            (changes.total > shown).then(|| {
                format!(
                    "Shows the first {shown} of {} files. Is something missing in .gitignore?",
                    changes.total
                )
            })
        })
    };

    let is_choosing = RwSignal::new(false);
    let (to_review, to_pulls, to_worktrees) = (Door::default(), Door::default(), Door::default());
    let to_kept = Door::default();
    let choices = Callback::new(move |()| {
        vec![
            sync::choices(review, cockpit),
            discard::choices(review, cockpit, to_kept),
            vec![
                to_review.choice("Review changes\u{2026}"),
                to_pulls.choice("Pull request\u{2026}"),
                to_worktrees.choice("Worktrees\u{2026}"),
            ],
        ]
    });

    let nothing = move || match (is_loaded(), is_there.get()) {
        _ if untrack(|| folder_on_screen(cockpit)).is_none() => {
            "Open a folder under Chats to see its changes here."
        }
        (true, true) => "Nothing has changed since the last commit.",
        (true, false) => "This folder is not in a git repository.",
        _ if error().is_some() => "",
        _ if !is_trusted(cockpit) => "Confirm in the chat that you trust this folder first.",
        _ => "Looking\u{2026}",
    };

    view! {
        <section class="changes" aria-labelledby="changes-title">
            <h2 id="changes-title" class="visually-hidden">"Source control"</h2>
            <div class="left-head git-head">
                <Show when=move || is_there.get() fallback=|| view! { <p class="git-title">"Source control"</p> }>
                    <BranchButton review=review place=Signal::derive(place) is_open=is_choosing />
                </Show>
                <button
                    type="button"
                    class="icon-button"
                    aria-label="Refresh"
                    title="Refresh"
                    aria-busy=move || review.is_loading.get().to_string()
                    on:click=move |_| { review.outcome.set(None); review.stopped.set(None); review.refresh(cockpit) }
                >
                    <Icon glyph=Glyph::Restart />
                </button>
                <Show when=move || is_there.get()>
                    <Menu title="More" glyph=Glyph::More class="icon-button" choices=choices />
                </Show>
            </div>
            <Show when=move ||is_there.get()>
                <div class="git-shortcuts">
                    <button type="button" class="button is-small" disabled=move ||!to_worktrees.is_possible.get() on:click=move |_|to_worktrees.show()>"Worktrees"</button>
                    <button type="button" class="button is-small" disabled=move ||!to_review.is_possible.get()
                        title="Review changes from an idle chat with messages" on:click=move |_|to_review.show()>"Review"</button>
                </div>
            </Show>
            {move || side.chat.get().map(|chat| view! { <ReviewDialog chat=chat door=to_review /> })}
            <Show when=move || is_there.get()>
                <Show when=move || is_choosing.get()>
                    <Chooser review=review is_open=is_choosing />
                </Show>
                <worktrees::Worktrees review=review door=to_worktrees />
                <pulls::PullRequests review=review door=to_pulls />
                <discard::KeptList review=review door=to_kept />
                <conflicts::Unfinished review=review />
                <conflicts::Apart review=review />
            </Show>
            <Show when=move || has_files.get() && !review.is_merging() fallback=move || view! { <NextStep review=review /> }>
                <CommitForm review=review />
            </Show>
            <div class="changes-outcome" role="status">
                <discard::Outcome review=review />
            </div>
            <div class="changes-body">
                {move || error().map(|error| view! { <p class="error-box" role="alert"><span>{error}<crate::host::OfflineLink /></span></p> })}
                <Show when=move || has_files.get() fallback=move || view! { <p class="left-note">{nothing}</p> }>
                    <ChangedFiles review=review />
                    {move || left_out().map(|note| view! { <p class="changes-note">{note}</p> })}
                </Show>
            </div>
            <Commits review=review />
        </section>
    }
}

/// A path without line breaks or characters that do not show, from the folder on screen.
fn path_in_words(path: &str, within: &str) -> (String, String) {
    let inside = path.strip_prefix(within);
    let inside = inside.and_then(|path| path.strip_prefix('/'));
    let path = inside.filter(|_| !within.is_empty()).unwrap_or(path);
    let path = spelled_out(path).replace('\n', "\\n").replace('\t', "\\t");
    match path.rfind('/') {
        Some(at) => (path[..=at].to_owned(), path[at + 1..].to_owned()),
        None => (String::new(), path),
    }
}

fn find(review: Review, opened: StoredValue<Opened>) -> Memo<Option<ChangedFile>> {
    Memo::new(move |_| {
        opened.with_value(|opened| {
            review.files(opened, |files| {
                files.iter().find(|file| file.path == opened.path).cloned()
            })
        })
    })
}

/// The folders above a file and its name, and what it was called before.
type Words = ((String, String), Option<String>);

fn words_of(review: Review, file: Memo<Option<ChangedFile>>) -> Memo<Words> {
    Memo::new(move |_| {
        let within = review.read(|changes| changes.within.clone());
        file.with(|file| {
            let file = file.as_ref()?;
            let from = file.from.as_ref().map(|from| {
                let (parents, name) = path_in_words(from, &within);
                parents + &name
            });
            Some((path_in_words(&file.path, &within), from))
        })
        .unwrap_or_default()
    })
}

/// What has happened to a file, in a few letters.
#[component]
fn Tags(file: Memo<Option<ChangedFile>>) -> impl IntoView {
    move || {
        file.get().map(|file| {
            let kind = match file.kind {
                ChangeKind::Added => Some("New"),
                ChangeKind::Deleted => Some("Deleted"),
                ChangeKind::Renamed => Some("Renamed"),
                ChangeKind::Modified | ChangeKind::TypeChanged => None,
            };
            let count = |count: Option<u32>| count.filter(|&n| n > 0);
            view! {
                {kind.map(|kind| view! { <span class="tag">{kind}</span> })}
                {file.note.map(|note| view! { <span class="tag">{note}</span> })}
                {file.secret.then(|| view! { <span class="tag is-secret">"May hold secrets"</span> })}
                <span class="diff-size">
                    {count(file.added).map(|n| view! { <span class="is-plus">{format!("+{n}")}</span> })}
                    {count(file.removed).map(|n| view! { <span class="is-minus">{format!("\u{2212}{n}")}</span> })}
                </span>
            }
        })
    }
}

/// The diff of one file, over the chat, which stays as it is behind it.
#[component]
pub fn DiffSection(covered: Signal<bool>) -> impl IntoView {
    let review = use_cockpit().changes;
    let shown = Memo::new(move |_| {
        let opened = review.open.get()?;
        let is_conflict = review.is_in_conflict(&opened);
        Some((opened, is_conflict))
    });
    view! {
        <section class="files" aria-label="Changes of a file" inert=covered>
            {move || shown.get().map(|(opened, is_conflict)| match is_conflict {
                true => view! { <conflicts::ConflictView review=review path=opened.path /> }.into_any(),
                false => view! { <DiffView review=review opened=opened /> }.into_any(),
            })}
        </section>
    }
}

#[component]
fn DiffView(review: Review, opened: Opened) -> impl IntoView {
    let cockpit = use_cockpit();
    let selection = RwSignal::new(None::<String>);
    let commit = opened.commit.clone();
    let is_past = commit.is_some();
    let short = commit
        .as_ref()
        .map(|id| id.get(..7).unwrap_or(id).to_owned());
    let action = match &commit {
        Some(id) => format!("history/{id}/diff"),
        None => "diff".to_owned(),
    };
    let opened = StoredValue::new(opened);
    let file = find(review, opened);
    let words = words_of(review, file);
    let blocked = Memo::new(move |_| file.with(|file| file.as_ref()?.blocked.clone()));
    let diff = RwSignal::new(None::<Result<FileDiff, String>>);
    // The fingerprint of what is shown or on its way. The old diff stays until the new one is
    // there, so that nothing jumps.
    let wanted = StoredValue::new(String::new());
    Effect::new(move || {
        let Some(file) = file.get() else {
            return;
        };
        if file.blocked.is_some() && file.added.is_none() || wanted.get_value() == file.fingerprint
        {
            return;
        }
        wanted.set_value(file.fingerprint.clone());
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        let request = DiffRequest {
            path: file.path.clone(),
            from: file.from,
            fingerprint: file.fingerprint.clone(),
        };
        let json = serde_json::to_string(&request).ok();
        let url = url(&folder, &action);
        spawn_local(async move {
            let settings = cockpit.settings.try_get_value().unwrap_or_default();
            let result: Result<FileDiff, _> =
                api::exchange(&settings, "POST", &url, json, REQUEST_TIMEOUT_MS).await;
            if wanted.try_get_value().as_ref() != Some(&file.fingerprint) {
                return;
            }
            if let Ok(diff) = &result
                && !is_past
            {
                review.tidy_blocks(cockpit, &file.path, diff);
            }
            if result.is_err() {
                // A refresh tries again.
                wanted.set_value(String::new());
            }
            diff.try_set(Some(result.map_err(|failure| match failure {
                Failure::Conflict => {
                    "It has just changed. Refresh to see what is there now.".into()
                }
                failure => failure.message(),
            })));
        });
    });
    let body = move || {
        if let Some(reason) = blocked.get().filter(|_| diff.with(Option::is_none)) {
            return view! { <p class="changes-note">{reason}</p> }.into_any();
        }
        match diff.get() {
            None => view! { <p class="changes-note">"Loading\u{2026}"</p> }.into_any(),
            Some(Err(reason)) => {
                view! { <p class="changes-note" role="alert">{reason}</p> }.into_any()
            }
            Some(Ok(diff)) => {
                let is_same = file.with(|file| file.as_ref().is_some_and(|f| f.from.is_some()));
                let has_note = file.with(|file| file.as_ref().is_some_and(|f| f.note.is_some()));
                let note = match (diff.binary, diff.hunks.is_empty(), diff.cut) {
                    (true, ..) => "A binary file, or a very large one.",
                    (_, true, _) if is_same => "Only the name is different.",
                    (_, true, _) if has_note => "Only the mode is different.",
                    (_, true, _) => "An empty file.",
                    (.., true) if is_past => "Too long to show all of it.",
                    (.., true) => {
                        "Too long to show all of it. Staging the whole file takes what is left out as well."
                    }
                    _ => "",
                };
                let has_lines = !diff.hunks.is_empty();
                let html = Memo::new(move |_| {
                    opened.with_value(|opened| {
                        let buttons = match is_past {
                            true => Vec::new(),
                            false => review.block_buttons(cockpit, &opened.path, &diff),
                        };
                        to_html(&opened.path, &diff, &buttons)
                    })
                });
                view! {
                    {has_lines.then(|| view! {
                        <pre class="diff" tabindex="0" role="region" aria-label="Diff"><code inner_html=html></code></pre>
                    })}
                    {(!note.is_empty()).then(|| view! { <p class="changes-note">{note}</p> })}
                }
                .into_any()
            }
        }
    };
    // The file before or after this one in the list.
    let beside = move |step: i64| {
        opened.with_value(|opened| {
            review.files(opened, |files| {
                let at = files.iter().position(|file| file.path == opened.path)?;
                let at = usize::try_from(at as i64 + step).ok()?;
                Some(Opened {
                    commit: opened.commit.clone(),
                    path: files.get(at)?.path.clone(),
                })
            })
        })
    };
    let go = move |step: i64| {
        if let Some(opened) = untrack(|| beside(step)) {
            review.open(cockpit, opened);
        }
    };
    let on_click = move |event| {
        let shown =
            diff.with_untracked(|diff| diff.as_ref().and_then(|d| d.as_ref().ok()).cloned());
        let is_button = shown
            .filter(|_| !is_past)
            .is_some_and(|shown| review.tap_block(cockpit, &event, file.get_untracked(), &shown));
        if !is_button {
            comments::select(event, opened, selection);
        }
    };
    let can_discard = Memo::new(move |_| {
        !is_past
            && review.discards()
            && file.with(|file| file.as_ref().is_some_and(discard::can_discard))
    });
    let discard = move |_| {
        if let Some(file) = file.get_untracked() {
            review.discard_file(cockpit, &file);
        }
    };
    view! {
        <div class="file-view is-alone">
            <div class="file-head">
                <div class="file-title">
                    <h2>{move || words.with(|((_, name), _)| name.clone())}</h2>
                    <p>
                        {short.map(|short| view! { <code class="diff-commit" title="The commit">{short}</code> })}
                        {move || words.with(|((parents, _), from)| match from {
                            Some(from) => format!("was {from}"),
                            None => parents.trim_end_matches('/').to_owned(),
                        })}
                    </p>
                </div>
                <crate::theme::WrapCode />
                <span class="diff-tags"><Tags file=file /></span>
                <Show when=move || can_discard.get()>
                    <button type="button" class="icon-button" aria-label="Discard the changes in this file" title="Discard the changes in this file" disabled=move || !review.is_ready(cockpit) on:click=discard>
                        <Icon glyph=Glyph::Undo />
                    </button>
                </Show>
                <button type="button" class="icon-button is-up" aria-label="Previous file" title="Previous file" disabled=move || beside(-1).is_none() on:click=move |_| go(-1)>
                    <Icon glyph=Glyph::ArrowDown />
                </button>
                <button type="button" class="icon-button" aria-label="Next file" title="Next file" disabled=move || beside(1).is_none() on:click=move |_| go(1)>
                    <Icon glyph=Glyph::ArrowDown />
                </button>
                <button type="button" class="icon-button" aria-label="Close the changes" title="Close (Esc)" on:click=move |_| review.close()>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            {(!is_past).then(|| view! { <div class="changes-outcome diff-outcome"><discard::Outcome review=review /></div> })}
            <div class="file-body is-diff" on:click=on_click>{body}</div>
            <comments::Notes review=review selection=selection />
        </div>
    }
}

/// One element per line, as text for the browser to parse: much faster than a view for each.
/// `buttons` go before each run of changed lines.
fn to_html(path: &str, diff: &FileDiff, buttons: &[String]) -> String {
    let lang = highlight::file_language(path);
    let lines = || diff.hunks.iter().flat_map(|hunk| &hunk.lines);
    // Worth a mention only where it is not the same everywhere.
    let is_dos = lines().all(|line| line.ends_with('\r') || line.starts_with('\\'));
    let mut html = String::new();
    let mut buttons = buttons.iter();
    for hunk in &diff.hunks {
        let mut is_changed = false;
        let (mut old, mut new) = (hunk.old_start, hunk.new_start);
        html += "<span class=\"hunk\">";
        for line in &hunk.lines {
            let Some(sign) = line.chars().next() else {
                continue;
            };
            if sign != '\\' {
                let was_changed = std::mem::replace(&mut is_changed, sign != ' ');
                if is_changed && !was_changed {
                    html += buttons.next().map_or("", String::as_str);
                }
            }
            let text = &line[sign.len_utf8()..];
            let text = text.strip_suffix('\r').filter(|_| is_dos).unwrap_or(text);
            let text = highlight::to_html(&lang, &spelled_out(text));
            let (class, number) = match sign {
                '+' => (" is-added", new),
                '-' => (" is-removed", old),
                '\\' => {
                    html += &format!("<span class=\"line muted\"><i></i><i></i>{text}\n</span>");
                    continue;
                }
                _ => ("", new),
            };
            old += u32::from(sign != '+');
            new += u32::from(sign != '-');
            html +=
                &format!("<span class=\"line{class}\"><i>{number}</i><i>{sign}</i>{text}\n</span>");
        }
        html += "</span>";
    }
    html
}

fn working_warning(agents: &[protocol::Agent]) -> &'static str {
    use protocol::Agent::*;
    match agents {
        [Claude] => "Claude is working here. Files may change.",
        [Codex] => "Codex is working here. Files may change.",
        [Claude, Codex] | [Codex, Claude] => "Claude and Codex are working here. Files may change.",
        _ => "Work in progress. Files may change.",
    }
}

#[component]
fn CommitForm(review: Review) -> impl IntoView {
    let cockpit = use_cockpit();
    let message = Memo::new(move |_| review.message(cockpit));
    let secrets = Memo::new(move |_| {
        let picked = review.picked(cockpit);
        let names = picked.into_iter().filter(|file| file.secret);
        let names: Vec<_> = names.map(|file| spelled_out(&file.path)).collect();
        names.join(", ")
    });
    let warning = Memo::new(move |_| {
        let name = cockpit.route.with(|r| r.folder.clone())?;
        cockpit.folders.with(|folders| {
            let folder = folders
                .value
                .as_ref()?
                .iter()
                .find(|f| f.name == name && f.running)?;
            Some(working_warning(&folder.working))
        })
    });
    let blocked = Memo::new(move |_| review.read(|changes| changes.blocked.clone()));
    let is_detached = Memo::new(move |_| {
        review.read(|changes| changes.branch.is_none() && changes.head.is_some())
    });
    let field = NodeRef::<html::Textarea>::new();
    let commit = move |then_push: bool| {
        if untrack(|| review.has_message(cockpit)) {
            review.commit(cockpit, then_push, None);
        } else if let Some(field) = field.get_untracked() {
            let _ = field.focus();
        }
    };
    let label = move || {
        if let Some(doing) = review.doing.get() {
            return doing.words().to_owned();
        }
        let count = review.picked(cockpit).len();
        let noun = if review.divided(cockpit).0.is_empty() {
            "file"
        } else {
            "staged file"
        };
        if count == 0 {
            "Commit".into()
        } else {
            format!("Commit {}", plural(count as u32, noun))
        }
    };
    let has_remote = Memo::new(move |_| Step::push(review).is_some());
    let more = Callback::new(move |()| {
        let is_possible = review.can_commit(cockpit);
        let choice = |name: &str, then_push| Choice {
            name: name.to_owned(),
            is_possible,
            act: Callback::new(move |()| commit(then_push)),
        };
        let and_push = match Step::push(review) {
            Some(Step::Publish) => "Commit and publish branch",
            _ => "Commit and push",
        };
        vec![vec![choice("Commit", false), choice(and_push, true)]]
    });
    let on_input = move |event| {
        let text = event_target_value(&event);
        if let Some(folder) = untrack(|| folder_on_screen(cockpit)) {
            review.messages.update(|messages| {
                messages.insert(folder, text);
            });
        }
    };
    let on_key = move |event: ev::KeyboardEvent| {
        if event.key() == "Enter" && (event.meta_key() || event.ctrl_key()) {
            event.prevent_default();
            commit(false);
        }
    };
    view! {
        <form class="changes-foot" aria-label="Commit" on:submit=move |event| { event.prevent_default(); commit(false) }>
            {move || blocked.get().map(|reason| view! { <p class="changes-warning"><Icon glyph=Glyph::Alert />{reason}</p> })}
            {move ||warning.get().map(|message|view!{ <p class="changes-warning"><Icon glyph=Glyph::Alert />{message}</p> })}
            <Show when=move || is_detached.get()>
                <p class="changes-warning"><Icon glyph=Glyph::Alert />"Not on a branch: a commit made here is easily lost."</p>
            </Show>
            <Show when=move || !secrets.with(String::is_empty)>
                <label class="changes-warning">
                    <input type="checkbox" prop:checked=review.allow_secrets on:change=move |event| review.allow_secrets.set(event_target_checked(&event)) />
                    <span>{move || format!("Commit {} too, though it may hold secrets", secrets.get())}</span>
                </label>
            </Show>
            <textarea
                rows="1"
                aria-label="Commit message"
                placeholder="Message"
                node_ref=field
                prop:value=message
                on:input=on_input
                on:keydown=on_key
            ></textarea>
            <div class="git-main">
                <button type="submit" class="button is-primary" disabled=move || !review.can_commit(cockpit)>{label}</button>
                <Show when=move || has_remote.get()>
                    <Menu title="More ways to commit" glyph=Glyph::Chevron class="button is-primary" disabled=Signal::derive(move || !review.can_commit(cockpit)) choices=more />
                </Show>
            </div>
        </form>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::DiffHunk;

    #[test]
    fn paths() {
        let words = |path, within| {
            let (parents, name) = path_in_words(path, within);
            format!("{parents}|{name}")
        };
        assert_eq!(words("apps/web/src/a.rs", "apps/web"), "src/|a.rs");
        assert_eq!(words("a\nb\u{202e}", ""), "|a\\nb[U+202E]");
        assert_eq!(words("/x", ""), "/|x");
    }

    #[test]
    fn warning_tracks_folder_agents() {
        use protocol::Agent::*;
        assert!(working_warning(&[Codex]).starts_with("Codex"));
        assert!(working_warning(&[Claude]).starts_with("Claude"));
        assert!(working_warning(&[Claude, Codex]).contains("and Codex"));
        assert!(!working_warning(&[]).contains("Claude"));
    }

    #[test]
    fn diffs_are_escaped_and_numbered() {
        let diff = |lines: &[&str]| FileDiff {
            hunks: vec![DiffHunk {
                old_start: 3,
                new_start: 7,
                lines: lines.iter().map(|line| (*line).to_owned()).collect(),
            }],
            ..FileDiff::default()
        };
        let buttons = ["[1]".to_owned(), "[2]".to_owned()];
        let html = to_html(
            "x",
            &diff(&[" a", "-<b>", "+c", " d", "+e", "\\ No newline"]),
            &buttons,
        );
        assert!(html.contains("[1]<span class=\"line is-removed"));
        assert!(html.contains("[2]<span class=\"line is-added"));
        for part in [
            "<i>7</i><i> </i>a",
            "is-removed\"><i>4</i><i>-</i>&lt;b&gt;",
            "is-added\"><i>8</i><i>+</i>c",
            "<i>9</i><i> </i>d",
        ] {
            assert!(html.contains(part), "{part} in {html}");
        }
        assert!(!to_html("x", &diff(&[" a\r", "+b\r"]), &[]).contains("000D"));
        assert!(to_html("x", &diff(&["-a\r", "+a"]), &[]).contains("000D"));
    }
}
