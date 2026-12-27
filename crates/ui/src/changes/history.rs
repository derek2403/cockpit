//! The commits below the changes, each of which unfolds in place to show what it has changed.

use std::collections::{HashMap, HashSet};

use leptos::prelude::*;
use protocol::{ChangedFile, Changes, History, PastCommit, PastFiles};
use wasm_bindgen_futures::spawn_local;

use super::files::Row as FileRow;
use super::graph::{Graph, Row, rows};
use super::section::Section;
use super::{Opened, Review, folder_on_screen, url};
use crate::api::{self, Failure, REQUEST_TIMEOUT_MS};
use crate::dom::{local_time, media};
use crate::format::{age, age_words};
use crate::state::{Cockpit, Remote, use_cockpit};
use crate::tools::spelled_out;

/// Rows for fingers. As in changes.css.
const LARGE: &str = "(max-width: 800px), (pointer: coarse)";

/// What the list depends on: the last commit, the branch, where all branches are, the upstream,
/// and how far apart they are.
type Point = (String, Option<String>, String, Option<String>, u32, u32);

/// The commits of the folder on screen.
#[derive(Clone, Copy)]
pub struct Past {
    list: RwSignal<Remote<History>>,
    /// What the list was asked for at, so that it is asked for only once.
    point: StoredValue<Option<Point>>,
    /// Counts requests, so that a late answer cannot replace a newer one.
    asked: StoredValue<u32>,
    is_loading: RwSignal<bool>,
    unfolded: RwSignal<HashSet<String>>,
    /// What commits have changed, by id. It stays right for as long as the folder does.
    files: RwSignal<HashMap<String, Result<PastFiles, String>>>,
}

impl Past {
    pub fn new() -> Self {
        Self {
            list: RwSignal::default(),
            point: StoredValue::new(None),
            asked: StoredValue::new(0),
            is_loading: RwSignal::new(false),
            unfolded: RwSignal::default(),
            files: RwSignal::default(),
        }
    }

    /// For another folder.
    pub fn reset(self) {
        self.asked.update_value(|n| *n += 1);
        self.point.set_value(None);
        self.is_loading.set(false);
        self.list.set(Remote::default());
        self.unfolded.update(HashSet::clear);
        self.files.update(HashMap::clear);
    }

    /// The files of a commit, as far as they are known.
    pub fn files_of<T: Default>(self, id: &str, f: impl FnOnce(&[ChangedFile]) -> T) -> T {
        self.files.with(|all| match all.get(id) {
            Some(Ok(past)) => f(&past.files),
            _ => T::default(),
        })
    }

    /// Loads the newest commits, unless that was done for the same changes before.
    fn follow(self, cockpit: Cockpit, changes: &Changes) {
        let push = &changes.push;
        let head = changes.head.clone();
        let point = head.map(|head| {
            let place = (changes.branch.clone(), changes.refs.clone());
            let there = push.upstream.clone();
            (head, place.0, place.1, there, push.ahead, push.behind)
        });
        if point.is_some() && point != self.point.get_value() {
            self.point.set_value(point);
            self.load(cockpit, 0);
        }
    }

    fn load_older(self, cockpit: Cockpit) {
        if !self.is_loading.get_untracked() {
            let list = |list: &Remote<History>| list.value.as_ref().map(|list| list.commits.len());
            let skip = self.list.with_untracked(list).unwrap_or(0);
            self.load(cockpit, skip);
        }
    }

    fn load(self, cockpit: Cockpit, skip: usize) {
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        self.asked.update_value(|n| *n += 1);
        let ask = self.asked.get_value();
        self.is_loading.set(true);
        spawn_local(async move {
            let settings = cockpit.settings.try_get_value().unwrap_or_default();
            let path = url(&folder, &format!("history?skip={skip}"));
            let result = api::exchange(&settings, "GET", &path, None, REQUEST_TIMEOUT_MS).await;
            if self.asked.try_get_value() != Some(ask) {
                return;
            }
            self.is_loading.set(false);
            match result {
                Ok(page) => self.list.update(|list| {
                    let before = list.value.take().filter(|_| skip > 0);
                    list.value = Some(joined(before.unwrap_or_default(), page));
                    list.error = None;
                }),
                // A daemon that predates this.
                Err(Failure::NotFound) => self.list.set(Remote::default()),
                Err(failure) => {
                    cockpit.check(&failure);
                    if skip == 0 {
                        // The next refresh tries again.
                        self.point.set_value(None);
                    }
                    self.list
                        .update(|list| list.error = Some(failure.message()));
                }
            }
        });
    }

    fn toggle(self, cockpit: Cockpit, id: &str) {
        let is_open = self.unfolded.try_update(|open| {
            let is_open = !open.remove(id);
            if is_open {
                open.insert(id.to_owned());
            }
            is_open
        });
        let is_known = self
            .files
            .with_untracked(|files| matches!(files.get(id), Some(Ok(_))));
        if is_open == Some(true) && !is_known {
            self.load_files(cockpit, id.to_owned());
        }
    }

    fn load_files(self, cockpit: Cockpit, id: String) {
        let Some(folder) = untrack(|| folder_on_screen(cockpit)) else {
            return;
        };
        self.files.update(|files| {
            files.remove(&id);
        });
        spawn_local(async move {
            let settings = cockpit.settings.try_get_value().unwrap_or_default();
            let path = url(&folder, &format!("history/{id}"));
            let result: Result<PastFiles, _> =
                api::exchange(&settings, "GET", &path, None, REQUEST_TIMEOUT_MS).await;
            if untrack(|| folder_on_screen(cockpit)).as_ref() != Some(&folder) {
                return;
            }
            let result = result.map_err(|failure| {
                cockpit.check(&failure);
                failure.message()
            });
            let result = result.map(|mut past| {
                for file in &mut past.files {
                    // Nothing about it can change any more.
                    file.fingerprint.clone_from(&id);
                }
                past
            });
            self.files.update(|files| {
                files.insert(id, result);
            });
        });
    }
}

/// With the commits of the next page that are not there yet: a new one shifts the pages.
fn joined(mut list: History, page: History) -> History {
    let known: HashSet<_> = list
        .commits
        .iter()
        .map(|commit| commit.id.clone())
        .collect();
    let news = page.commits.into_iter();
    list.commits
        .extend(news.filter(|commit| !known.contains(&commit.id)));
    list.more = page.more;
    list
}

#[component]
pub fn Commits(review: Review) -> impl IntoView {
    let cockpit = use_cockpit();
    let past = review.past;
    // Each answer about the changes comes by here, so there is nothing to poll.
    Effect::new(move || {
        review.shown.with(|shown| {
            if let Some(changes) = &shown.value {
                past.follow(cockpit, changes);
            }
        });
    });
    let head = Memo::new(move |_| review.read(|changes| changes.head.clone()));
    let commits = Memo::new(move |_| {
        past.list.with(|list| {
            let commits = list.value.as_ref().map(|list| &list.commits[..]);
            let commits = commits.unwrap_or_default();
            let rows = head.with(|head| rows(commits, head.as_deref()));
            commits.iter().cloned().zip(rows).collect::<Vec<_>>()
        })
    });
    let has_more = Memo::new(move |_| {
        past.list
            .with(|list| list.value.as_ref().is_some_and(|list| list.more))
    });
    let error = Memo::new(move |_| past.list.with(|list| list.error.clone()));
    let height = if media(LARGE) { 34 } else { 24 };
    let is_there = Memo::new(move |_| {
        let has_some = |list: &History| !list.commits.is_empty();
        let has_head = review.read(|changes| changes.head.is_some());
        has_head
            && past
                .list
                .with(|list| list.error.is_some() || list.value.as_ref().is_some_and(has_some))
    });
    view! {
        <Show when=move || is_there.get()>
            <Section review=review id="commits" title="Commits">
                <div class="past-scroll">
                <ul class="past-list">
                    // The labels move from one commit to another, and so do the lines.
                    <For
                        each=move || commits.get()
                        key=|(commit, row)| (commit.id.clone(), commit.refs.clone(), row.clone())
                        let((commit, row))
                    >
                        <CommitRow review=review commit=commit row=row height=height />
                    </For>
                </ul>
                {move || error.get().map(|error| view! { <p class="error-box" role="alert"><span>{error}</span></p> })}
                <Show when=move || has_more.get()>
                    <button
                        type="button"
                        class="past-more"
                        disabled=past.is_loading
                        on:click=move |_| past.load_older(cockpit)
                    >
                        {move || if past.is_loading.get() { "Loading\u{2026}" } else { "Show older commits" }}
                    </button>
                </Show>
                </div>
            </Section>
        </Show>
    }
}

#[component]
fn CommitRow(review: Review, commit: PastCommit, row: Row, height: usize) -> impl IntoView {
    let cockpit = use_cockpit();
    let past = review.past;
    let PastCommit {
        id,
        short,
        author,
        time_ms,
        refs,
        subject,
        parents: _,
    } = commit;
    let id = StoredValue::new(id);
    let subject = spelled_out(&subject);
    let author = spelled_out(&author);
    let is_open = Memo::new(move |_| {
        past.unfolded
            .with(|open| id.with_value(|id| open.contains(id)))
    });
    let is_local = {
        let short = short.clone();
        Memo::new(move |_| {
            review.read(|changes| changes.push.commits.iter().any(|commit| commit.id == short))
        })
    };
    let title = {
        let about = format!("{subject}\n{short} by {author}, {}", local_time(time_ms));
        move || {
            let state = if is_local.get() {
                "\nNot pushed yet"
            } else {
                ""
            };
            format!("{about}{state}")
        }
    };
    let refs = StoredValue::new(refs);
    let author = StoredValue::new(author);
    let short = StoredValue::new(short);
    let here = Memo::new(move |_| review.read(|changes| changes.branch.clone()));
    // One line has room for one of them, and the others are there once it is unfolded.
    let label = move || {
        let (first, more) = refs.with_value(|refs| foremost(refs, here.get().as_deref()))?;
        Some(view! {
            <Label name=first />
            {(more > 0).then(|| view! { <span class="past-more-labels">{format!("+{more}")}</span> })}
        })
    };
    let place = format!(
        "--graph:{}px;--height:{height}px;--lane:var(--lane-{})",
        row.width(),
        row.colour()
    );
    view! {
        <li style=place>
            <Graph row=row height=height is_local=is_local />
            <button
                type="button"
                class="past-commit"
                class:is-local=is_local
                title=title
                aria-expanded=move || is_open.get().to_string()
                on:click=move |_| id.with_value(|id| past.toggle(cockpit, id))
            >
                <span class="past-subject">{subject}</span>
                {label}
                <span class="past-age">{move || age(cockpit.now.get(), time_ms)}</span>
                {move || is_local.get().then(|| view! { <span class="visually-hidden">"Not pushed yet"</span> })}
            </button>
            <Show when=move || is_open.get()>
                <p class="past-about">
                    {author.get_value()}" \u{b7} "{move || age_words(cockpit.now.get(), time_ms)}" \u{b7} "
                    <code>{short.get_value()}</code>
                    {refs.get_value().into_iter().map(|name| view! { " "<Label name=name /> }).collect_view()}
                </p>
                <CommitFiles review=review id=id />
            </Show>
        </li>
    }
}

/// The name that says most about a commit, and how many others it has. A branch of the remote
/// that is where its own is here says nothing new.
fn foremost(refs: &[String], here: Option<&str>) -> Option<(String, usize)> {
    let is_same = |name: &str| {
        let name = name.split_once('/').map(|(_, name)| name);
        name.is_some_and(|name| refs.iter().any(|other| other == name))
    };
    let mut names: Vec<&String> = refs.iter().filter(|name| !is_same(name)).collect();
    names.sort_by_key(|name| Some(name.as_str()) != here);
    let first = names.first()?;
    Some(((*first).clone(), names.len() - 1))
}

/// A branch or a tag.
#[component]
fn Label(name: String) -> impl IntoView {
    let (name, is_tag) = match name.strip_prefix("tag: ") {
        Some(tag) => (spelled_out(tag), true),
        None => (spelled_out(&name), false),
    };
    let title = format!("{} {name}", if is_tag { "Tag" } else { "Branch" });
    view! { <span class="past-label" class:is-tag=is_tag title=title>{name}</span> }
}

/// The rest of the message, and the files.
#[component]
fn CommitFiles(review: Review, id: StoredValue<String>) -> impl IntoView {
    let found = move || {
        let files = review.past.files;
        files.with(|files| id.with_value(|id| files.get(id).cloned()))
    };
    let content = move |past: PastFiles| {
        let more = past.total.saturating_sub(past.files.len() as u32);
        let message = spelled_out(&past.message);
        let is_empty = past.files.is_empty();
        let files = past.files.into_iter().map(|file| {
            let opened = Opened {
                commit: Some(id.get_value()),
                path: file.path,
            };
            view! { <FileRow review=review opened=opened /> }
        });
        view! {
            {(!message.is_empty()).then(|| view! { <p class="past-message">{message}</p> })}
            {is_empty.then(|| view! { <p class="changes-note">"No file is different."</p> })}
            <ul>{files.map(|file| view! { <li>{file}</li> }).collect_view()}</ul>
            {(more > 0).then(|| view! { <p class="changes-note">{format!("and {more} more")}</p> })}
        }
    };
    view! {
        <div class="past-files">
            {move || match found() {
                None => view! { <p class="changes-note" role="status">"Loading\u{2026}"</p> }.into_any(),
                Some(Err(error)) => view! { <p class="error-box" role="alert"><span>{error}</span></p> }.into_any(),
                Some(Ok(past)) => content(past).into_any(),
            }}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_label_for_a_line() {
        let of = |refs: &[&str]| {
            let refs: Vec<_> = refs.iter().map(|name| (*name).to_owned()).collect();
            foremost(&refs, Some("main"))
        };
        assert_eq!(of(&["main", "origin/main"]), Some(("main".into(), 0)));
        assert_eq!(of(&["origin/main"]), Some(("origin/main".into(), 0)));
        assert_eq!(of(&["fix/a", "tag: v1", "main"]), Some(("main".into(), 2)));
        assert_eq!(of(&["fix/a", "origin/fix/a"]), Some(("fix/a".into(), 0)));
        assert_eq!(of(&[]), None);
    }

    #[test]
    fn pages_that_overlap() {
        let page = |ids: &[&str], more| History {
            commits: ids
                .iter()
                .map(|id| PastCommit {
                    id: (*id).into(),
                    short: (*id).into(),
                    author: String::new(),
                    time_ms: 0,
                    refs: Vec::new(),
                    subject: String::new(),
                    parents: Vec::new(),
                })
                .collect(),
            more,
        };
        let all = joined(page(&["c", "b"], true), page(&["b", "a"], false));
        assert_eq!(all, page(&["c", "b", "a"], false));
    }
}
