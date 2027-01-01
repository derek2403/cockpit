//! Undoing changes: a file, a block of a diff or everything. The daemon keeps what was there, so
//! each can be undone in its turn, right away or later from a list.

use leptos::{html, prelude::*};
use protocol::{
    BringBack, BroughtBack, ChangeKind, ChangedFile, DiscardRequest, Discarding, Kept, KeptWhen,
    PickedFile,
};
use wasm_bindgen_futures::spawn_local;

use super::menu::{Choice, Door};
use super::{Doing, Review, folder_on_screen, url};
use crate::api::{self, REQUEST_TIMEOUT_MS};
use crate::dom::media;
use crate::format::{age_words, plural};
use crate::icons::{Glyph, Icon};
use crate::state::{Cockpit, use_cockpit};
use crate::tools::spelled_out;

pub fn ask(question: &str) -> bool {
    window().confirm_with_message(question).unwrap_or(false)
}

/// Such as `cart.rs and 2 more files`.
fn in_short(files: &[String], total: u32) -> String {
    let first = files.first().map(|path| spelled_out(path));
    let name = first.as_deref().unwrap_or_default();
    let name = name.rsplit('/').next().unwrap_or(name).to_owned();
    match total {
        0 | 1 => name,
        n => format!("{name} and {}", plural(n - 1, "more file")),
    }
}

fn question(file: &ChangedFile) -> String {
    let path = spelled_out(&file.path);
    match file.kind {
        ChangeKind::Added => format!("Discard {path}?\nThis is a new file, so it is removed."),
        ChangeKind::Deleted => format!("Bring back {path}?\nIt was deleted since the last commit."),
        ChangeKind::Renamed => {
            let from = file.from.as_deref().unwrap_or_default();
            format!(
                "Discard the changes in {path}?\nIt is {} again, as in the last commit.",
                spelled_out(from)
            )
        }
        _ => format!("Discard all changes in {path}?\nIt goes back to the last commit."),
    }
}

/// A repository inside this one is not for the daemon to change.
pub fn can_discard(file: &ChangedFile) -> bool {
    file.blocked.is_none() && file.note.as_deref() != Some("submodule")
}

impl Review {
    pub(super) fn discards(self) -> bool {
        self.read(|changes| changes.can_discard) && !self.is_merging()
    }

    pub(super) fn discard_file(self, cockpit: Cockpit, file: &ChangedFile) {
        if ask(&question(file)) {
            self.discard(cockpit, vec![pick(file, None)]);
        }
    }

    pub(super) fn discard_block(self, cockpit: Cockpit, file: &ChangedFile, id: String) {
        let path = spelled_out(&file.path);
        let whole = matches!(file.kind, ChangeKind::Added | ChangeKind::Deleted);
        let question = match whole {
            true => question(file),
            false => format!("Discard this change in {path}?\nThe rest of the file stays."),
        };
        if ask(&question) {
            self.discard(cockpit, vec![pick(file, Some(vec![id]))]);
        }
    }

    fn discard_all(self, cockpit: Cockpit) {
        let files = untrack(|| self.read(|changes| changes.files.clone()));
        let files: Vec<_> = files.into_iter().filter(can_discard).collect();
        if files.is_empty() {
            return;
        }
        let new = files.iter().filter(|file| file.kind == ChangeKind::Added);
        let new = match new.count() as u32 {
            0 => String::new(),
            1 => "\nOne of them is new and is removed.".into(),
            n => format!("\n{n} of them are new and are removed."),
        };
        let count = plural(files.len() as u32, "file");
        if ask(&format!(
            "Discard all changes in {count}?\nEverything goes back to the last commit.{new}"
        )) {
            self.discard(cockpit, files.iter().map(|file| pick(file, None)).collect());
        }
    }

    fn discard(self, cockpit: Cockpit, files: Vec<PickedFile>) {
        if !untrack(|| self.is_ready(cockpit)) {
            return;
        }
        let shown = self.shown.with_untracked(|shown| shown.value.clone());
        let Some(shown) = shown else { return };
        let names: Vec<String> = files.iter().map(|file| file.path.clone()).collect();
        let what = in_short(&names, names.len() as u32);
        let words = match files.iter().any(|file| file.blocks.is_some()) {
            true => format!("Discarded a change in {what}."),
            false => format!("Discarded {what}."),
        };
        let wanted = DiscardRequest {
            branch: shown.branch,
            head: shown.head,
            files,
        };
        self.act(
            cockpit,
            Doing::Discard,
            wanted,
            move |folder, done: Discarding| {
                self.done(cockpit, folder, &done, &names);
                let warning = done.warning.map(|warning| format!("\n{warning}"));
                (words + &warning.unwrap_or_default(), done.changes)
            },
        );
    }

    /// Offers the way back. On a phone the page is behind the file, which may be gone now.
    pub(super) fn done(self, cockpit: Cockpit, folder: &str, done: &Discarding, paths: &[String]) {
        if untrack(|| folder_on_screen(cockpit)).as_deref() != Some(folder) {
            return;
        }
        self.undo.set(done.id.clone());
        let is_gone = |path: &String| !done.changes.files.iter().any(|file| file.path == *path);
        let was_open = self.open.with_untracked(|open| {
            let open = open.as_ref().filter(|open| open.commit.is_none());
            open.is_some_and(|open| paths.contains(&open.path) && is_gone(&open.path))
        });
        if was_open {
            self.back_to_page(cockpit);
        }
    }

    pub(super) fn back_to_page(self, cockpit: Cockpit) {
        self.close();
        if media("(max-width: 800px)") {
            cockpit.sidebar_open.set(true);
        }
    }

    fn bring_back(self, cockpit: Cockpit, id: String, replace: bool) {
        if !untrack(|| self.is_ready(cockpit)) {
            return;
        }
        let wanted = BringBack {
            id: id.clone(),
            replace,
        };
        self.act(
            cockpit,
            Doing::BringBack,
            wanted,
            move |_, done: BroughtBack| {
                let words = if !done.newer.is_empty() {
                    let names = in_short(&done.newer, done.newer.len() as u32);
                    spawn_local(async move {
                        let question = format!(
                            "{names} has changed since.\nPut the earlier version in its place? \
                             The present one is kept under Discarded changes."
                        );
                        if ask(&question) {
                            self.bring_back(cockpit, id, true);
                        }
                    });
                    "Nothing was brought back, as there are newer changes."
                } else if replace {
                    "Brought back. What was there is under Discarded changes."
                } else {
                    "Brought back."
                };
                (words.to_owned(), done.changes)
            },
        );
    }
}

fn pick(file: &ChangedFile, blocks: Option<Vec<String>>) -> PickedFile {
    PickedFile {
        path: file.path.clone(),
        fingerprint: file.fingerprint.clone(),
        blocks,
    }
}

pub fn choices(review: Review, cockpit: Cockpit, list: Door) -> Vec<Choice> {
    if !review.read(|changes| changes.can_discard) {
        return Vec::new();
    }
    let has_any = review.read(|changes| changes.files.iter().any(can_discard));
    vec![
        Choice {
            name: "Discard all changes\u{2026}".into(),
            is_possible: has_any && review.discards() && review.is_ready(cockpit),
            act: Callback::new(move |()| review.discard_all(cockpit)),
        },
        list.choice("Discarded changes\u{2026}"),
    ]
}

/// How the last action went, with the way back if there is one.
#[component]
pub fn Outcome(review: Review) -> impl IntoView {
    let cockpit = use_cockpit();
    let undo = move |_| {
        if let Some(id) = review.undo.get_untracked() {
            review.bring_back(cockpit, id, false);
        }
    };
    move || {
        if let Some(stopped) = review.stopped.get() {
            return Some(
                view! { <super::secrets::Found review=review stopped=stopped /> }.into_any(),
            );
        }
        review.outcome.get().map(|outcome| match outcome {
            Ok(words) => view! {
                <p class="changes-done">
                    <Icon glyph=Glyph::Check />
                    <span>{words}</span>
                    <Show when=move || review.undo.with(Option::is_some)>
                        <button type="button" class="button is-small" on:click=undo>"Undo"</button>
                    </Show>
                </p>
            }
            .into_any(),
            Err(words) => view! {
                <div class="error-box" tabindex="0"><span>{words}<crate::host::OfflineLink /></span></div>
            }
            .into_any(),
        })
    }
}

/// What was replaced before, to be brought back.
#[component]
pub fn KeptList(review: Review, door: Door) -> impl IntoView {
    let cockpit = use_cockpit();
    let dialog = NodeRef::<html::Dialog>::new();
    let list = RwSignal::new(None::<Result<Vec<Kept>, String>>);
    let close = move || {
        if let Some(dialog) = dialog.get_untracked() {
            dialog.close();
        }
    };
    let open = Callback::new(move |()| {
        let (Some(dialog), Some(folder)) = (
            dialog.get_untracked(),
            untrack(|| folder_on_screen(cockpit)),
        ) else {
            return;
        };
        list.set(None);
        crate::dom::show_modal(&dialog);
        spawn_local(async move {
            let settings = cockpit.settings.try_get_value().unwrap_or_default();
            let path = url(&folder, "discarded");
            let kept = api::exchange(&settings, "GET", &path, None, REQUEST_TIMEOUT_MS).await;
            if untrack(|| folder_on_screen(cockpit)) == Some(folder) {
                list.try_set(Some(kept.map_err(|failure| {
                    cockpit.check(&failure);
                    failure.message()
                })));
            }
        });
    });
    door.leads_to(
        move || review.read(|changes| changes.can_discard) && review.is_ready(cockpit),
        open,
    );
    // It is of one folder.
    Effect::new(move |before: Option<Option<String>>| {
        let folder = folder_on_screen(cockpit);
        if before.is_some_and(|before| before != folder) {
            close();
        }
        folder
    });
    let row = move |kept: Kept| {
        let when = match kept.when {
            KeptWhen::Discarded => "Discarded",
            KeptWhen::Solved => "Before a conflict was solved",
            KeptWhen::Stopped => "Before a merge was stopped",
            KeptWhen::Replaced => "Replaced by an earlier version",
        };
        let time = kept.time_ms;
        let mut title = kept
            .files
            .iter()
            .map(|f| spelled_out(f))
            .collect::<Vec<_>>();
        if kept.total as usize > kept.files.len() {
            title.push("\u{2026}".into());
        }
        let name = in_short(&kept.files, kept.total);
        let label = format!("Bring back {name}");
        let id = kept.id;
        view! {
            <li class="kept-row">
                <div class="tree-info" title=title.join("\n")>
                    <strong>{name}</strong>
                    <span>{when}" \u{b7} "{move || age_words(cockpit.now.get(), time)}</span>
                </div>
                <button type="button" class="button" aria-label=label disabled=move || !review.is_ready(cockpit)
                    on:click=move |_| { close(); review.bring_back(cockpit, id.clone(), false) }>"Bring back"</button>
            </li>
        }
    };
    let rows = move || {
        match list.get() {
        None => view! { <p class="tree-empty">"Loading\u{2026}"</p> }.into_any(),
        Some(Err(reason)) => {
            view! { <div class="error-box" role="alert">{reason}</div> }.into_any()
        }
        Some(Ok(kept)) if kept.is_empty() => view! {
            <p class="tree-empty">"Nothing here. What you discard is kept in this list, up to the last 30 times."</p>
        }
        .into_any(),
        Some(Ok(kept)) => {
            view! { <ul>{kept.into_iter().map(row).collect_view()}</ul> }.into_any()
        }
    }
    };
    view! {
        <dialog class="dialog worktree-dialog" node_ref=dialog aria-label="Discarded changes">
            <div class="dialog-head">
                <h2>"Discarded changes"</h2>
                <button type="button" class="icon-button" title="Close" aria-label="Close discarded changes" on:click=move |_| close()>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <div class="tree-body">{rows}</div>
        </dialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_files_in_short() {
        let files = ["src/a.rs".to_owned(), "b".to_owned()];
        assert_eq!(in_short(&files[..1], 1), "a.rs");
        assert_eq!(in_short(&files, 2), "a.rs and 1 more file");
    }
}
