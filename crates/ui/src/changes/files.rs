//! The changed files as thin rows: those that the next commit takes, and all others.
//!
//! What is staged here is only a choice of this page. git's own index stays as it is, and a
//! commit takes a file as it is by then.

use std::collections::HashMap;

use leptos::prelude::*;
use protocol::{ChangeKind, ChangedFile};

use super::section::Section;
use super::{Opened, Review, find, folder_on_screen, words_of};
use crate::files::use_files;
use crate::icons::{Glyph, Icon};
use crate::state::{Cockpit, use_cockpit};

/// What has happened to a file: a letter as in other editors, and the word for it.
fn mark(kind: ChangeKind, is_past: bool) -> (&'static str, &'static str) {
    match kind {
        ChangeKind::Added if is_past => ("A", "Added"),
        ChangeKind::Added => ("U", "New"),
        ChangeKind::Deleted => ("D", "Deleted"),
        ChangeKind::Renamed => ("R", "Renamed"),
        ChangeKind::Modified => ("M", "Modified"),
        ChangeKind::TypeChanged => ("T", "Of another type"),
    }
}

/// Where a file of the repository is on the Mac, for a folder that is `within` it.
fn on_disk(folder: &str, within: &str, path: &str) -> String {
    let top = folder.strip_suffix(within).unwrap_or(folder);
    format!("{}/{path}", top.trim_end_matches('/'))
}

/// The letters of the changed files by their place on the Mac, and `M` or `U` for each folder
/// above them.
pub fn marks(cockpit: Cockpit) -> HashMap<String, &'static str> {
    let Some(folder) = folder_path(cockpit) else {
        return HashMap::new();
    };
    cockpit
        .changes
        .read(|changes| marks_below(&folder, &changes.within, &changes.files))
}

fn marks_below(folder: &str, within: &str, files: &[ChangedFile]) -> HashMap<String, &'static str> {
    let mut marks = HashMap::new();
    for file in files {
        let path = on_disk(folder, within, &file.path);
        let letter = mark(file.kind, false).0;
        let mut above = path.as_str();
        while let Some((parent, _)) = above.rsplit_once('/') {
            if parent.len() <= folder.len() {
                break;
            }
            let of_folder = marks.entry(parent.to_owned()).or_insert("U");
            if letter != "U" {
                *of_folder = "M";
            }
            above = parent;
        }
        marks.insert(path, letter);
    }
    marks
}

fn folder_path(cockpit: Cockpit) -> Option<String> {
    let name = folder_on_screen(cockpit)?;
    cockpit.folders.with(|folders| {
        let mut list = folders.value.iter().flatten();
        let folder = list.find(|folder| folder.name == name)?;
        Some(folder.path.clone())
    })
}

#[component]
pub fn ChangedFiles(review: Review) -> impl IntoView {
    let cockpit = use_cockpit();
    let paths = |files: Vec<ChangedFile>| files.into_iter().map(|f| f.path).collect::<Vec<_>>();
    let lists = Memo::new(move |_| {
        let (staged, others) = review.divided(cockpit);
        (paths(staged), paths(others))
    });
    let staged = move || lists.with(|lists| lists.0.clone());
    let others = move || lists.with(|lists| lists.1.clone());
    let has_staged = Memo::new(move |_| lists.with(|lists| !lists.0.is_empty()));
    let has_others = Memo::new(move |_| lists.with(|lists| !lists.1.is_empty()));
    let staged_count = Signal::derive(move || lists.with(|lists| lists.0.len() as u32));
    // With those that are too many to list.
    let other_count = Signal::derive(move || review.count().saturating_sub(staged_count.get()));
    view! {
        <Show when=move || has_staged.get()>
            <Section review=review id="staged" title="Staged" count=staged_count action=move || view! {
                <button type="button" class="icon-button" aria-label="Unstage all" title="Unstage all" on:click=move |_| review.stage_all(cockpit, false)>
                    <Icon glyph=Glyph::Minus />
                </button>
            }>
                <ul class="git-files">
                    <For each=staged key=|path| path.clone() let:path>
                        <li><Row review=review opened=Opened { commit: None, path } is_staged=true /></li>
                    </For>
                </ul>
            </Section>
        </Show>
        <Show when=move || has_others.get()>
            <Section review=review id="changes" title="Changes" count=other_count action=move || view! {
                <button type="button" class="icon-button" aria-label="Stage all" title="Stage all" on:click=move |_| review.stage_all(cockpit, true)>
                    <Icon glyph=Glyph::Plus />
                </button>
            }>
                <ul class="git-files">
                    <For each=others key=|path| path.clone() let:path>
                        <li><Row review=review opened=Opened { commit: None, path } /></li>
                    </For>
                </ul>
            </Section>
        </Show>
    }
}

/// One file, which opens its diff.
#[component]
pub fn Row(review: Review, opened: Opened, #[prop(optional)] is_staged: bool) -> impl IntoView {
    let cockpit = use_cockpit();
    let files = use_files();
    let is_past = opened.commit.is_some();
    let opened = StoredValue::new(opened);
    let file = find(review, opened);
    let words = words_of(review, file);
    let is_shown = Memo::new(move |_| {
        review
            .open
            .with(|open| opened.with_value(|opened| open.as_ref() == Some(opened)))
    });
    let read = move |f: fn(&ChangedFile) -> bool| file.with(|file| file.as_ref().is_some_and(f));
    let is_deleted = Memo::new(move |_| read(|file| file.kind == ChangeKind::Deleted));
    let is_blocked = Memo::new(move |_| read(|file| file.blocked.is_some()));
    let is_secret = Memo::new(move |_| !is_past && read(|file| file.secret));
    let kind = Memo::new(move |_| file.with(|file| file.as_ref().map(|file| file.kind)));
    let name = move || words.with(|((parents, name), _)| format!("{parents}{name}"));
    let title = move || {
        let mut title = match words.with(|(_, from)| from.clone()) {
            Some(from) => format!("{from} \u{2192} {}", name()),
            None => name(),
        };
        file.with(|file| {
            let Some(file) = file else { return };
            title += "\n";
            title += mark(file.kind, is_past).1;
            for (sign, count) in [('+', file.added), ('\u{2212}', file.removed)] {
                if let Some(count) = count.filter(|&count| count > 0) {
                    title += &format!(" {sign}{count}");
                }
            }
            for more in [&file.note, &file.blocked].into_iter().flatten() {
                title += &format!("\n{more}");
            }
            if file.secret && !is_past {
                title += "\nMay hold secrets, so it is only committed if you stage it";
            }
        });
        title
    };
    let show_file = move |_| {
        let Some(folder) = untrack(|| folder_path(cockpit)) else {
            return;
        };
        let within = untrack(|| review.read(|changes| changes.within.clone()));
        review.close();
        files.open_alone(opened.with_value(|opened| on_disk(&folder, &within, &opened.path)));
    };
    let stage = move |_| {
        let path = opened.with_value(|opened| opened.path.clone());
        review.stage(cockpit, path, !is_staged);
    };
    let is_part = Memo::new(move |_| {
        is_staged && opened.with_value(|opened| review.part(cockpit, &opened.path).is_some())
    });
    let can_discard = Memo::new(move |_| {
        !is_past && !is_staged && review.discards() && read(super::discard::can_discard)
    });
    let discard = move |_| {
        if let Some(file) = file.get_untracked() {
            review.discard_file(cockpit, &file);
        }
    };
    let word = if is_staged { "Unstage" } else { "Stage" };
    view! {
        <div class="git-file" class:is-shown=is_shown class:is-deleted=is_deleted class:is-blocked=is_blocked>
            <button
                type="button"
                class="git-open"
                title=title
                aria-current=move || is_shown.get().then_some("true")
                on:click=move |_| review.open(cockpit, opened.get_value())
            >
                <b>{move || words.with(|((_, name), _)| name.clone())}</b>
                <span>{move || words.with(|((parents, _), _)| parents.trim_end_matches('/').to_owned())}</span>
            </button>
            <Show when=move || is_secret.get()>
                <span class="git-secret" role="img" aria-label="May hold secrets"><Icon glyph=Glyph::Alert /></span>
            </Show>
            <Show when=move || is_part.get()>
                <span class="tag git-part" title="Only some of its changes are staged">"part"</span>
            </Show>
            {(!is_past).then(|| view! {
                <Show when=move || !is_deleted.get()>
                    <button type="button" class="icon-button is-extra" aria-label=move || format!("Open {}", name()) title="Open the file" on:click=show_file>
                        <Icon glyph=Glyph::File />
                    </button>
                </Show>
                <Show when=move || can_discard.get()>
                    <button type="button" class="icon-button" aria-label=move || format!("Discard changes in {}", name()) title="Discard changes" disabled=move || !review.is_ready(cockpit) on:click=discard>
                        <Icon glyph=Glyph::Undo />
                    </button>
                </Show>
                <Show when=move || !is_blocked.get()>
                    <button type="button" class="icon-button" aria-label=move || format!("{word} {}", name()) title=word on:click=stage>
                        <Icon glyph=if is_staged { Glyph::Minus } else { Glyph::Plus } />
                    </button>
                </Show>
            })}
            {move || kind.get().map(|kind| {
                let (letter, word) = mark(kind, is_past);
                view! { <span class=format!("git-mark is-{letter}") role="img" aria-label=word>{letter}</span> }
            })}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_of_a_part_of_a_repository() {
        assert_eq!(on_disk("/a/app", "", "src/x"), "/a/app/src/x");
        assert_eq!(on_disk("/a/app/web", "web", "src/x"), "/a/app/src/x");
        assert_eq!(on_disk("/a/app/p/web", "p/web", "x"), "/a/app/x");
    }

    #[test]
    fn folders_show_what_is_below_them() {
        let file = |path: &str, kind| ChangedFile {
            path: path.into(),
            from: None,
            kind,
            added: None,
            removed: None,
            note: None,
            secret: false,
            blocked: None,
            fingerprint: String::new(),
        };
        let files = [
            file("web/src/new.rs", ChangeKind::Added),
            file("web/src/ui/old.rs", ChangeKind::Modified),
            file("web/docs/a.md", ChangeKind::Added),
        ];
        let marks = marks_below("/h/shop/web", "web", &files);
        let of = |path: &str| marks.get(path).copied();
        assert_eq!(of("/h/shop/web/src/new.rs"), Some("U"));
        assert_eq!(of("/h/shop/web/src/ui"), Some("M"));
        assert_eq!(of("/h/shop/web/src"), Some("M"));
        assert_eq!(of("/h/shop/web/docs"), Some("U"));
        assert_eq!(of("/h/shop/web"), None);
    }

    #[test]
    fn letters() {
        assert_eq!(mark(ChangeKind::Added, false).0, "U");
        assert_eq!(mark(ChangeKind::Added, true).0, "A");
        assert_eq!(mark(ChangeKind::Deleted, true).0, "D");
    }
}
