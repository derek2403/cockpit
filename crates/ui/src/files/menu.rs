//! The context menu of the Finder, and its question before the Trash.

use leptos::html;
use leptos::prelude::*;
use protocol::FileKind;

use super::items::name_of;
use super::window::is_phone;
use super::{Files, View, focus_view, use_files};
use crate::dom::copy_text;

/// Where it opens, within the section.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Menu {
    pub x: f64,
    pub y: f64,
}

type Act = Box<dyn Fn(Files)>;

/// What fits the selection, in groups.
fn choices(files: Files) -> Vec<Vec<(&'static str, Act)>> {
    let chosen = files.chosen();
    let into = files.target().unwrap_or_default();
    let paste = || -> Option<(&'static str, Act)> {
        let has_some = files.copied.with(|copied| !copied.is_empty());
        has_some.then(|| ("Paste", Box::new(|files: Files| files.paste(false)) as Act))
    };
    if chosen.is_empty() {
        let hidden = files.hidden.get();
        let mut first: Vec<(&'static str, Act)> = vec![
            ("New Folder", Box::new(|files| files.new_folder())),
            (
                "Upload Here\u{2026}",
                Box::new(|files| files.choose_uploads(None)),
            ),
        ];
        first.extend(paste());
        // Elsewhere the toolbar has them.
        let mut views: Vec<(&'static str, Act)> = Vec::new();
        if is_phone() {
            views.push(match files.view.get() {
                View::Icons => ("Show as List", Box::new(|files| files.set_view(View::List))),
                _ => (
                    "Show as Icons",
                    Box::new(|files| files.set_view(View::Icons)),
                ),
            });
        }
        return vec![
            first,
            views,
            vec![
                (
                    if hidden {
                        "Hide Hidden Files"
                    } else {
                        "Show Hidden Files"
                    },
                    Box::new(move |files| files.show_hidden(!hidden)),
                ),
                (
                    "Copy Path",
                    Box::new(move |files| copy_path(files, into.clone())),
                ),
            ],
        ];
    }

    let single = match &chosen[..] {
        [item] => Some(item.clone()),
        _ => None,
    };
    let are_files = chosen.iter().all(|item| item.entry.kind == FileKind::File);
    let paths: Vec<_> = chosen.into_iter().map(|item| item.path).collect();
    let mut open: Vec<(&'static str, Act)> = Vec::new();
    if let Some(item) = single.clone().filter(|i| i.entry.kind != FileKind::Other) {
        open.push(("Open", Box::new(move |files| files.open(&item))));
    }
    if are_files {
        let paths = paths.clone();
        open.push((
            "Download",
            Box::new(move |files| files.download(paths.clone())),
        ));
    }
    if let Some(item) = single.clone().filter(|i| i.entry.kind == FileKind::Folder) {
        open.push((
            "Upload Here\u{2026}",
            Box::new(move |files| files.choose_uploads(Some(item.path.clone()))),
        ));
    }
    let mut change: Vec<(&'static str, Act)> = Vec::new();
    if single.is_some() {
        change.push(("Rename", Box::new(|files| files.start_rename())));
    }
    change.push(("Duplicate", Box::new(|files| files.duplicate())));
    let text = paths.join("\n");
    let mut copy: Vec<(&'static str, Act)> = vec![("Copy", Box::new(|files| files.copy()))];
    copy.extend(paste());
    copy.push((
        if single.is_some() {
            "Copy Path"
        } else {
            "Copy Paths"
        },
        Box::new(move |files| copy_path(files, text.clone())),
    ));
    vec![
        open,
        change,
        copy,
        vec![("New Folder", Box::new(|files| files.new_folder()))],
        vec![("Move to Trash", Box::new(|files| files.ask_trash()))],
    ]
}

fn copy_path(files: Files, text: String) {
    copy_text(text, move |done| {
        if !done {
            files
                .error
                .try_set(Some("The path could not be copied.".into()));
        }
    });
}

#[component]
pub fn MenuView(menu: Menu, swallow: StoredValue<bool>) -> impl IntoView {
    let files = use_files();
    let list = NodeRef::<html::Div>::new();
    let place = RwSignal::new((menu.x, menu.y));
    // Back into the section, if it would reach over its edge.
    Effect::new(move || {
        let Some(list) = list.get() else { return };
        if let Some(section) = list.closest(".files").ok().flatten() {
            let most = |all: i32, own: i32| f64::from(all - own - 8).max(8.0);
            place.set((
                menu.x
                    .min(most(section.client_width(), list.offset_width())),
                menu.y
                    .min(most(section.client_height(), list.offset_height())),
            ));
        }
        let _ = list.focus();
    });
    let groups = untrack(|| choices(files));
    let close = move || {
        files.menu.set(None);
        focus_view();
    };
    view! {
        // The finger of a long press is still on the screen, and its click is not meant.
        <div class="finder-veil" on:click=move |_| if swallow.get_value() { swallow.set_value(false) } else { close() } on:contextmenu=move |event| event.prevent_default()></div>
        <div
            class="finder-menu"
            role="menu"
            tabindex="-1"
            node_ref=list
            style:left=move || format!("{}px", place.get().0)
            style:top=move || format!("{}px", place.get().1)
            on:contextmenu=move |event| event.prevent_default()
        >
            {groups.into_iter().filter(|group| !group.is_empty()).map(|group| view! {
                <div role="group">
                    {group.into_iter().map(|(name, act)| view! {
                        <button type="button" role="menuitem" on:click=move |_| {
                            if swallow.get_value() {
                                swallow.set_value(false);
                                return;
                            }
                            close();
                            act(files);
                        }>
                            {name}
                        </button>
                    }).collect_view()}
                </div>
            }).collect_view()}
        </div>
    }
}

#[component]
pub fn AskTrash(paths: Vec<String>) -> impl IntoView {
    let files = use_files();
    let confirm = NodeRef::<html::Button>::new();
    Effect::new(move || {
        if let Some(button) = confirm.get() {
            let _ = button.focus();
        }
    });
    let them = if paths.len() == 1 { "it" } else { "them" };
    let question = match &paths[..] {
        [path] => format!("Move \u{201c}{}\u{201d} to the Trash?", name_of(path)),
        all => format!("Move {} items to the Trash?", all.len()),
    };
    view! {
        <div class="finder-veil is-dark"></div>
        <div class="finder-ask" role="alertdialog" aria-modal="true" aria-labelledby="finder-ask">
            <p id="finder-ask">{question}</p>
            <p class="muted">{if crate::host::is_mac() {
                format!("You can put {them} back in the Finder of {}.", crate::host::current().name)
            } else {
                format!("You can restore {them} from ~/.Trash on {}.", crate::host::current().name)
            }}</p>
            <div>
                <button type="button" class="button" on:click=move |_| files.escape()>"Cancel"</button>
                <button type="button" class="button is-primary" node_ref=confirm on:click=move |_| files.trash(paths.clone())>"Move to Trash"</button>
            </div>
        </div>
    }
}
