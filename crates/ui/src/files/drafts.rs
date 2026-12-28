//! What has been typed into a file and is not saved yet. It is kept on this device, so that
//! closing the file, a reload or a page that iOS throws away loses nothing.

use std::collections::{BTreeSet, HashMap};

use leptos::prelude::*;
use serde::{Deserialize, Serialize};
use web_sys::Storage;

use super::items::{is_within, name_of};
use super::use_files;
use crate::dom::listen;
use crate::filetypes::TypeIcon;

const PREFIX: &str = "cockpit.draft:";
/// Of UTF-16. Safari has room for 2.5 million of these in all.
const MOST: usize = 1_500_000;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Draft {
    /// Of the file that was changed. `None` for one that is not there.
    pub version: Option<String>,
    pub text: String,
}

#[derive(Clone, Copy)]
pub struct Drafts {
    paths: RwSignal<BTreeSet<String>>,
    /// Those that the browser has no room for. They last as long as the page.
    loose: StoredValue<HashMap<String, Draft>>,
}

fn storage() -> Option<Storage> {
    window().local_storage().ok()?
}

fn stored() -> BTreeSet<String> {
    let Some(storage) = storage() else {
        return BTreeSet::new();
    };
    let keys = (0..storage.length().unwrap_or(0)).filter_map(|at| storage.key(at).ok()?);
    keys.filter_map(|key| key.strip_prefix(PREFIX).map(str::to_owned))
        .collect()
}

impl Drafts {
    pub fn new() -> Self {
        let drafts = Self {
            paths: RwSignal::new(stored()),
            loose: StoredValue::default(),
        };
        // Another tab has kept or saved one.
        listen(&window(), "storage", move |_| {
            let mut paths = stored();
            drafts
                .loose
                .with_value(|loose| paths.extend(loose.keys().cloned()));
            drafts.show(paths);
        });
        listen(&window(), "beforeunload", move |event| {
            if drafts.loose.with_value(|loose| !loose.is_empty()) {
                event.prevent_default();
            }
        });
        drafts
    }

    fn show(self, paths: BTreeSet<String>) {
        if self.paths.with_untracked(|shown| *shown != paths) {
            self.paths.set(paths);
        }
    }

    /// Tracks it.
    pub fn has(self, path: &str) -> bool {
        self.paths.with(|paths| paths.contains(path))
    }

    pub fn get(self, path: &str) -> Option<Draft> {
        let loose = self.loose.with_value(|loose| loose.get(path).cloned());
        loose.or_else(|| {
            let text = storage()?.get_item(&format!("{PREFIX}{path}")).ok()??;
            serde_json::from_str(&text).ok()
        })
    }

    /// Tells whether it also outlives the page.
    pub fn keep(self, path: &str, draft: Draft) -> bool {
        let is_stored = draft.text.len() <= MOST
            && serde_json::to_string(&draft).is_ok_and(|text| {
                storage().is_some_and(|s| s.set_item(&format!("{PREFIX}{path}"), &text).is_ok())
            });
        self.loose.update_value(|loose| {
            if is_stored {
                loose.remove(path);
            } else {
                loose.insert(path.to_owned(), draft);
            }
        });
        let mut paths = self.paths.get_untracked();
        paths.insert(path.to_owned());
        self.show(paths);
        is_stored
    }

    pub fn forget(self, path: &str) {
        self.loose.update_value(|loose| {
            loose.remove(path);
        });
        if let Some(storage) = storage() {
            let _ = storage.remove_item(&format!("{PREFIX}{path}"));
        }
        let mut paths = self.paths.get_untracked();
        paths.remove(path);
        self.show(paths);
    }
}

/// The files of a project with something unsaved, also those that are gone meanwhile.
#[component]
pub fn UnsavedFiles(#[prop(into)] root: Signal<Option<String>>) -> impl IntoView {
    let files = use_files();
    let paths = Memo::new(move |_| {
        let Some(root) = root.get() else {
            return Vec::new();
        };
        files.drafts.paths.with(|paths| {
            let inside = paths.iter().filter(|path| is_within(path, &root));
            inside.cloned().collect::<Vec<_>>()
        })
    });
    let row = move |path: String| {
        let name = name_of(&path).to_owned();
        let label = format!("{name}, unsaved changes");
        let folder = root
            .get_untracked()
            .and_then(|root| {
                let inside = path.strip_prefix(&root)?.trim_start_matches('/');
                Some(inside.rsplit_once('/')?.0.to_owned())
            })
            .unwrap_or_default();
        view! {
            <li class="tree-row">
                <button type="button" class="tree-open" title=path.clone() aria-label=label on:click=move |_| files.open_alone(path.clone())>
                    <TypeIcon name=name.clone() is_folder=false />
                    <span class="tree-name">{name}</span>
                    <span class="tree-parents">{folder}</span>
                    <span class="tree-unsaved" aria-hidden="true">"\u{25cf}"</span>
                </button>
            </li>
        }
    };
    view! {
        <Show when=move || paths.with(|paths| !paths.is_empty())>
            <section class="unsaved" aria-label="Files with unsaved changes">
                <h3>"Unsaved"</h3>
                <ul>{move || paths.get().into_iter().map(row).collect_view()}</ul>
            </section>
        </Show>
    }
}
