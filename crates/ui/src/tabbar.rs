//! The row of tabs in the header of the terminal drawer, and what stands in for a terminal
//! that cannot be used right now.

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::MAX_TERMINALS;
use web_sys::HtmlElement;

use crate::dom::on_resize;
use crate::icons::{Glyph, Icon};
use crate::state::{Connection, Drawer, use_cockpit};
use crate::tabs::{State, Tab, Want};

/// The id of the element that shows the terminal of the tab in front.
pub const PANEL: &str = "terminal-panel";

/// What a tab says besides its name, for everybody and in full.
fn note(state: &State, news: bool) -> Option<&'static str> {
    match state {
        State::Ended(_) => Some("ended"),
        State::Elsewhere => Some("in use on another device or tab"),
        State::Reconnecting => Some("reconnecting"),
        _ if news => Some("new output"),
        _ => None,
    }
}

/// How far the row has to scroll until its tab in front is in view.
fn way_to_front(row: &HtmlElement) -> i32 {
    let Ok(Some(tab)) = row.query_selector(".is-front") else {
        return 0;
    };
    let (outer, inner) = (
        row.get_bounding_client_rect(),
        tab.get_bounding_client_rect(),
    );
    let by = if inner.left() < outer.left() {
        inner.left() - outer.left()
    } else {
        (inner.right() - outer.right()).max(0.0)
    };
    by.round() as i32
}

/// Scrolls the row, and nothing around it.
fn bring_front_into_view(row: &HtmlElement) {
    match way_to_front(row) {
        0 => {}
        by => row.set_scroll_left(row.scroll_left() + by),
    }
}

#[component]
pub fn TabBar(front: Memo<Option<Tab>>) -> impl IntoView {
    let cockpit = use_cockpit();
    let tabs = cockpit.tabs;
    let row = NodeRef::<html::Div>::new();
    // Names and marks change the size of tabs. That must not push the one in front out of view,
    // unless the user has scrolled away from it.
    let follows = StoredValue::new(true);
    // Where the row was put last. The event about that comes later, when a tab may have grown.
    let placed = StoredValue::new(0);
    let on_scroll = move |_| {
        let row = row.get_untracked();
        if let Some(row) = row.filter(|row| row.scroll_left() != placed.get_value()) {
            follows.set_value(way_to_front(&row).abs() <= 1);
        }
    };
    let on_change = Callback::new(move |()| {
        if let Some(row) = row.get_untracked().filter(|_| follows.get_value()) {
            bring_front_into_view(&row);
            placed.set_value(row.scroll_left());
        }
    });
    Effect::new(move || {
        front.track();
        follows.set_value(true);
        on_change.run(());
        if let Some(row) = row.get() {
            on_resize(&[&row], move || on_change.run(()));
        }
    });
    let on_key = move |event: ev::KeyboardEvent| {
        if event.ctrl_key() || event.alt_key() || event.meta_key() {
            return;
        }
        let bar = untrack(|| tabs.bar(cockpit));
        tabs.focus.set_value(false);
        match event.key().as_str() {
            "ArrowLeft" => tabs.step(cockpit, -1),
            "ArrowRight" => tabs.step(cockpit, 1),
            "Home" | "End" => {
                let first = event.key() == "Home";
                let tab = if first { bar.first() } else { bar.last() };
                if let Some(tab) = tab {
                    tabs.select(cockpit, tab);
                }
            }
            "Delete" => {
                if let Some(tab) = front.get_untracked() {
                    tabs.ask_to_close(cockpit, &tab);
                }
            }
            _ => return,
        }
        event.prevent_default();
        // The focus goes along, once the attributes have changed.
        wasm_bindgen_futures::spawn_local(async move {
            leptos::task::tick().await;
            let chosen = row.try_get_untracked().flatten().and_then(|row| {
                let chosen = row.query_selector("[role=tab][aria-selected=true]");
                chosen.ok().flatten()
            });
            if let Some(chosen) = chosen {
                let _ = wasm_bindgen::JsCast::unchecked_into::<HtmlElement>(chosen).focus();
            }
        });
    };
    let full = move || tabs.is_full(cockpit);
    let new_title = move || {
        if full() {
            format!(
                "{MAX_TERMINALS} terminals are open, and {} allows no more",
                crate::host::current().name
            )
        } else {
            "New terminal (Ctrl Shift `)".to_owned()
        }
    };
    view! {
        <div class="term-tabs" role="tablist" aria-label="Terminals of this folder" node_ref=row on:keydown=on_key on:scroll=on_scroll>
            <For each=move || tabs.bar(cockpit) key=|tab| tab.key children=move |tab| view! { <TabItem tab=tab front=front on_size=on_change /> } />
        </div>
        <button type="button" class="icon-button term-new" aria-label="New terminal" title=new_title
            class:is-full=full
            on:mousedown=|event| event.prevent_default()
            on:click=move |_| {
                tabs.start(cockpit);
                tabs.focus_after_press();
            }
        >
            <Icon glyph=Glyph::Plus />
        </button>
        <span class="spacer"></span>
    }
}

#[component]
fn TabItem(
    tab: Tab,
    front: Memo<Option<Tab>>,
    /// Called when the size of the tab has changed.
    on_size: Callback<()>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let tabs = cockpit.tabs;
    let item = NodeRef::<html::Div>::new();
    let key = tab.key;
    let is_front = Memo::new(move |_| front.with(|tab| tab.as_ref().is_some_and(|t| t.key == key)));
    let tab = StoredValue::new(tab);
    // A guest says where it comes from.
    let folder = tab.with_value(|tab| tab.folder.clone());
    let guest = {
        let folder = folder.clone();
        move || {
            let away = cockpit.route.with(|route| route.folder != folder);
            away.then(|| folder.clone().unwrap_or_else(|| "All projects".into()))
        }
    };
    let name = move || tab.with_value(Tab::name);
    let state = move || tab.with_value(|tab| tab.state.get());
    let news = move || tab.with_value(|tab| tab.news.get());
    let title = {
        let guest = guest.clone();
        move || {
            let place = guest().map(|folder| format!(" in {folder}"));
            let note = note(&state(), news()).map(|note| format!(", {note}"));
            name() + &place.unwrap_or_default() + &note.unwrap_or_default()
        }
    };
    let label = title.clone();
    Effect::new(move || {
        if let Some(item) = item.get() {
            on_resize(&[&item], move || on_size.run(()));
        }
    });
    view! {
        <div class="term-tab" role="presentation" node_ref=item
            class:is-front=is_front
            class:has-ended=move || matches!(state(), State::Ended(_))
        >
            <button type="button" role="tab" aria-controls=PANEL title=title aria-label=label
                aria-selected=move || is_front.get().to_string()
                tabindex=move || if is_front.get() { "0" } else { "-1" }
                on:mousedown=|event| event.prevent_default()
                on:click=move |_| {
                    tabs.focus_after_press();
                    tab.with_value(|tab| tabs.select(cockpit, tab));
                }
                // With the middle button, as in browsers and editors.
                on:auxclick=move |event| if event.button() == 1 {
                    event.prevent_default();
                    tab.with_value(|tab| tabs.ask_to_close(cockpit, tab));
                }
            >
                {move || (state() == State::Elsewhere).then(|| view! { <Icon glyph=Glyph::Windows /> })}
                <span class="term-name">{name}</span>
                {move || guest().map(|folder| view! { <small>{folder}</small> })}
                {move || matches!(state(), State::Ended(_)).then(|| view! { <small>"ended"</small> })}
                <Show when=move || news() && !matches!(state(), State::Ended(_))>
                    <i class="term-news" aria-hidden="true"></i>
                </Show>
            </button>
            <button type="button" class="term-close" title="Close and end the shell" tabindex="-1"
                aria-label=move || format!("Close {}", name())
                on:mousedown=|event| event.prevent_default()
                on:click=move |_| {
                    tabs.focus_after_press();
                    tab.with_value(|tab| tabs.ask_to_close(cockpit, tab));
                }
            >
                <Icon glyph=Glyph::Close />
            </button>
        </div>
    }
}

/// Covers the bottom of a terminal that is not running here.
#[component]
pub fn Notice(tab: Tab) -> impl IntoView {
    let cockpit = use_cockpit();
    let tabs = cockpit.tabs;
    let tab = StoredValue::new(tab);
    let state = move || tab.with_value(|tab| tab.state.get());
    let use_here = move |text: String| {
        view! {
            <div class="ended" role="status">
                <span>{text}</span>
                <button type="button" class="button is-primary" on:click=move |_| {
                    tabs.focus_after_press();
                    tab.with_value(|tab| tab.connect(Want::Return { take: true }));
                }>
                    "Use it here"
                </button>
            </div>
        }
    };
    move || {
        match state() {
        State::Ended(reason) if tab.with_value(|tab| tab.command().is_some()) => view! {
            <div class="ended" role="status">
                <span>{reason}</span>
                <RunAgain tab=tab.get_value() />
            </div>
        }
        .into_any(),
        State::Ended(reason) => view! {
            <div class="ended" role="status">
                <span>{reason}</span>
                <button type="button" class="button is-primary" on:click=move |_| {
                    tab.with_value(|tab| tabs.restart(cockpit, tab));
                }>
                    <Icon glyph=Glyph::Restart /> "Restart"
                </button>
            </div>
        }
        .into_any(),
        State::Reconnecting => view! {
            <div class="ended" role="status">
                <span>"The connection was lost. The shell keeps running while this page reconnects."</span>
            </div>
        }
        .into_any(),
        State::Elsewhere => {
            use_here("This terminal is in use on another device or in another browser tab.".into())
                .into_any()
        }
        State::Free => use_here(format!("This terminal runs on {}, and no device shows it now.", crate::host::current().name)).into_any(),
        State::NotLoaded => view! {
            <div class="ended" role="status">
                <span>"The terminal could not be loaded. Your sign-in may have expired: reload the page to sign in again."</span>
                <button type="button" class="button" on:click=move |_| tab.with_value(Tab::retry)>
                    "Try again"
                </button>
                <button type="button" class="button is-primary" on:click=|_| { let _ = window().location().reload(); }>
                    <Icon glyph=Glyph::Restart /> "Reload page"
                </button>
            </div>
        }
        .into_any(),
        State::Starting | State::Running => ().into_any(),
    }
    }
}

/// For the output of a saved command, as long as that is saved.
#[component]
fn RunAgain(tab: Tab) -> impl IntoView {
    let cockpit = use_cockpit();
    let runs = cockpit.runs;
    let tab = StoredValue::new(tab);
    let is_saved = move || tab.with_value(|tab| runs.can_run_again(cockpit, tab));
    view! {
        <Show when=is_saved>
            <button type="button" class="button is-primary" on:click=move |_| {
                tab.with_value(|tab| runs.run_again(cockpit, tab));
            }>
                <Icon glyph=Glyph::Restart /> "Run again"
            </button>
        </Show>
    }
}

/// In place of a terminal in a folder that has none.
#[component]
pub fn NoTerminal() -> impl IntoView {
    let cockpit = use_cockpit();
    let tabs = cockpit.tabs;
    let place = move || {
        let folder = cockpit.route.with(|route| route.folder.clone());
        folder.unwrap_or_else(|| "the directory of all projects".into())
    };
    move || {
        if cockpit.terminals.list().is_none() {
            let text = match cockpit.connection.get() {
                Connection::Offline => format!(
                    "{} is not answering. This page keeps trying.",
                    crate::host::current().subject
                ),
                _ => format!(
                    "Looking for terminals on {}\u{2026}",
                    crate::host::current().name
                ),
            };
            return view! {
                <div class="term-none">
                    <p role="status">{text}</p>
                    {(cockpit.connection.get() == Connection::Offline).then(|| view! { <crate::host::PeerLink /> })}
                </div>
            }.into_any();
        }
        if tabs.is_full(cockpit) {
            return view! {
                <div class="term-none">
                    <p>{move || format!("No terminal is open in {}. {MAX_TERMINALS} are open in other folders, and {} allows no more.", place(), crate::host::current().name)}</p>
                    <button type="button" class="button" on:click=move |_| cockpit.terminals.show()>"Show them"</button>
                </div>
            }
            .into_any();
        }
        view! {
            <div class="term-none">
                <p>{move || format!("No terminal is open in {}.", place())}</p>
                <button type="button" class="button" on:click=move |_| tabs.start(cockpit)>
                    <Icon glyph=Glyph::Plus /> "New terminal"
                </button>
            </div>
        }
        .into_any()
    }
}

/// Asks before a tab is closed whose shell is busy, as that cannot be undone.
#[component]
pub fn ConfirmClose() -> impl IntoView {
    let cockpit = use_cockpit();
    let tabs = cockpit.tabs;
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        // The shortcut can hide the drawer around it.
        let wanted = tabs.closing.with(Option::is_some) && cockpit.drawer.get() == Drawer::Open;
        if wanted && !dialog.open() {
            crate::dom::show_modal(&dialog);
        } else if !wanted && dialog.open() {
            dialog.close();
        }
    });
    let question = move || {
        let tab = tabs.closing.get()?;
        let place = tab.folder.clone().unwrap_or_else(|| "All projects".into());
        Some(match tab.state.get() {
            State::Elsewhere => format!(
                "{} in {place} is in use on another device or in another browser tab. Closing it ends the shell and whatever runs in it.",
                tab.name()
            ),
            _ => format!(
                "{} in {place} is still running. Closing the tab ends it.",
                tab.name()
            ),
        })
    };
    view! {
        <dialog class="dialog" node_ref=dialog aria-labelledby="close-terminal-title" on:close=move |_| tabs.closing.set(None)>
            <div class="dialog-head">
                <h2 id="close-terminal-title">"Close this terminal?"</h2>
                <button type="button" class="icon-button" aria-label="Cancel" on:click=move |_| tabs.closing.set(None)>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <p class="term-question">{question}</p>
            <button type="button" class="button is-primary" on:click=move |_| {
                if let Some(tab) = tabs.closing.get_untracked() {
                    tabs.closing.set(None);
                    tabs.close(cockpit, &tab);
                }
            }>
                "End it"
            </button>
        </dialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tab_tells_the_most_important_thing() {
        assert_eq!(note(&State::Running, false), None);
        assert_eq!(note(&State::Running, true), Some("new output"));
        assert_eq!(note(&State::Ended("x".into()), true), Some("ended"));
        assert!(
            note(&State::Elsewhere, false)
                .unwrap()
                .contains("another device")
        );
    }
}
