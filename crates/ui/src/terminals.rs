//! The list of the terminals that run on the Mac, whichever device started them.

use leptos::html;
use leptos::prelude::*;
use protocol::{MAX_TERMINALS, TerminalInfo};
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, Failure};
use crate::format::age;
use crate::icons::{Glyph, Icon};
use crate::state::{Cockpit, Drawer, use_cockpit};
use crate::tabs::{State, Tab, name};

/// Kept up to date while the drawer is there.
#[derive(Clone, Copy)]
pub struct Terminals {
    /// `None` until known, and with a daemon that has no such list.
    list: RwSignal<Option<Vec<TerminalInfo>>>,
    error: RwSignal<Option<String>>,
    /// Counts requests, as only the answer to the latest one matters.
    turn: StoredValue<u32>,
    /// Counts the times that something other than its button opened the list.
    asked: RwSignal<u32>,
}

impl Terminals {
    pub fn new() -> Self {
        Self {
            list: RwSignal::new(None),
            error: RwSignal::new(None),
            turn: StoredValue::new(0),
            asked: RwSignal::new(0),
        }
    }

    pub fn list(self) -> Option<Vec<TerminalInfo>> {
        self.list.get()
    }

    pub fn count(self) -> usize {
        self.list.with(|list| list.as_ref().map_or(0, Vec::len))
    }

    /// Drops a list that was not kept up to date.
    pub fn forget(self) {
        self.list.set(None);
    }

    /// Opens the list, for somebody who has to end a terminal first.
    pub fn show(self) {
        self.asked.update(|asked| *asked += 1);
    }

    pub fn refresh(self, cockpit: Cockpit) {
        // Nothing is left to update once the dashboard has gone.
        let drawer = cockpit.drawer.try_get_untracked();
        if drawer.is_some_and(|drawer| drawer != Drawer::Closed) {
            spawn_local(self.request(cockpit, None));
        }
    }

    pub fn end(self, cockpit: Cockpit, id: String) {
        spawn_local(async move {
            self.request(cockpit, Some(id)).await;
            // It may have been gone already, or an event may have overtaken the answer.
            self.refresh(cockpit);
        });
    }

    /// Fetches the list, after ending the terminal `end`.
    async fn request(self, cockpit: Cockpit, end: Option<String>) {
        let Some(settings) = cockpit.settings.try_get_value() else {
            return;
        };
        self.turn.update_value(|turn| *turn += 1);
        let turn = self.turn.get_value();
        let result = match &end {
            Some(id) => api::end_terminal(&settings, id).await,
            None => api::terminals(&settings).await,
        };
        if self.turn.try_get_value().is_none() {
            return;
        }
        match result {
            Ok(list) => {
                if self.turn.get_value() == turn {
                    self.error.set(None);
                    self.list.set(Some(list));
                }
                if let Some(id) = end {
                    cockpit.tabs.close_ended(cockpit, &id);
                }
            }
            // A daemon without the list. Its terminals open, but cannot be found again.
            Err(Failure::NotFound) if end.is_none() => self.list.set(Some(Vec::new())),
            Err(Failure::NotFound) => {}
            Err(failure) => {
                cockpit.check(&failure);
                if let Some(id) = end {
                    cockpit.tabs.not_ended(&id);
                    self.error.set(Some(failure.message()));
                    self.show();
                }
            }
        }
    }
}

/// How this page has a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Here {
    Shown,
    Tab,
    No,
}

fn describe(terminal: &TerminalInfo, now_ms: u64, here: Here) -> String {
    let open = match age(now_ms, terminal.opened_at_ms).as_str() {
        "now" => "Just opened".into(),
        age => format!("Open for {age}"),
    };
    let shown = match (here, terminal.attached) {
        (Here::Shown, _) => "shown here",
        (Here::Tab, _) => "in another tab here",
        (_, true) => "in use on another device or tab",
        _ => "no device attached",
    };
    format!("{open}, {shown}")
}

/// The button in the header of the drawer, and the list it opens.
#[component]
pub fn TerminalList() -> impl IntoView {
    let cockpit = use_cockpit();
    let terminals = cockpit.terminals;
    terminals.refresh(cockpit);
    let dialog = NodeRef::<html::Dialog>::new();
    let close = move || {
        if let Some(dialog) = dialog.get_untracked() {
            dialog.close();
        }
    };
    // The shortcut can hide the drawer around the open list, which would block the page unseen.
    Effect::new(move || {
        if cockpit.drawer.get() != Drawer::Open {
            close();
        }
    });
    let open = move || {
        terminals.refresh(cockpit);
        if let Some(dialog) = dialog.get_untracked().filter(|dialog| !dialog.open()) {
            crate::dom::show_modal(&dialog);
        }
    };
    let show = move |_| {
        terminals.error.set(None);
        open();
    };
    Effect::new(move |before: Option<u32>| {
        let asked = terminals.asked.get();
        if before.is_some_and(|before| before != asked) {
            open();
        }
        asked
    });
    let row = move |terminal: TerminalInfo| {
        let id = StoredValue::new(terminal.id.clone());
        let place = terminal
            .folder
            .clone()
            .unwrap_or_else(|| "All projects".into());
        // The row stays while its terminal does, so that the focus stays too.
        let latest = Memo::new(move |_| {
            terminals.list.with(|list| {
                let mut list = list.iter().flatten();
                list.find(|t| id.with_value(|id| t.id == *id)).cloned()
            })
        });
        let here = Memo::new(move |_| {
            let tabs = cockpit.tabs;
            let is_it = |tab: &Tab| {
                tab.id
                    .with(|own| id.with_value(|id| own.as_ref() == Some(id)))
            };
            if tabs.front(cockpit).as_ref().is_some_and(is_it) {
                Here::Shown
            } else if tabs
                .all()
                .iter()
                .any(|tab| is_it(tab) && tab.state.with(State::is_held))
            {
                Here::Tab
            } else {
                Here::No
            }
        });
        let title = move || {
            let name = latest.with(|latest| latest.as_ref().map(name));
            name.map(|name| format!("{name} \u{b7} "))
        };
        let state = move || {
            latest.with(|latest| {
                latest
                    .as_ref()
                    .map(|t| describe(t, cockpit.now.get(), here.get()))
            })
        };
        let open_label = format!("Open the terminal in {place}");
        let end_label = format!("End the terminal in {place}");
        view! {
            <li>
                <div>
                    <strong>{title} {place}</strong>
                    <span>{state}</span>
                </div>
                <Show when=move || here.get() != Here::Shown>
                    <button type="button" class="button is-small" aria-label=open_label.clone()
                        on:click=move |_| {
                            close();
                            id.with_value(|id| cockpit.tabs.show(cockpit, id));
                        }
                    >
                        "Open"
                    </button>
                </Show>
                <button type="button" class="button is-small" aria-label=end_label
                    title="Ends the shell and whatever runs in it"
                    on:click=move |_| terminals.end(cockpit, id.get_value())
                >
                    "End"
                </button>
            </li>
        }
    };
    view! {
        <Show when=move || terminals.list.with(Option::is_some)>
            <button type="button" class="icon-button" aria-label="Open terminals" title=format!("All terminals on {}", crate::host::current().name)
                aria-haspopup="dialog" on:click=show
            >
                <Icon glyph=Glyph::Windows />
            </button>
        </Show>
        <dialog class="dialog" node_ref=dialog aria-labelledby="terminals-title">
            <div class="dialog-head">
                <h2 id="terminals-title">{format!("Terminals on {}", crate::host::current().name)}</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| close()>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <Show when=move || terminals.error.with(Option::is_some)>
                <div class="error-box" role="alert">
                    <Icon glyph=Glyph::Alert />
                    <span>{move || terminals.error.get()}<crate::host::OfflineLink /></span>
                </div>
            </Show>
            <Show when=move || cockpit.tabs.is_full(cockpit)>
                <p class="terminals-full" role="status">
                    {format!("{MAX_TERMINALS} terminals are open, and {} allows no more. End one to open another.", crate::host::current().name)}
                </p>
            </Show>
            <ul class="terminals">
                <For each=move || terminals.list.get().unwrap_or_default() key=|t| t.id.clone() children=row />
            </ul>
            <Show when=move || terminals.list.with(|list| list.as_ref().is_some_and(Vec::is_empty))>
                <p class="muted">"No terminal is open."</p>
            </Show>
        </dialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions() {
        let minute = 60_000;
        for (minutes, attached, here, wanted) in [
            (0, true, Here::Shown, "Just opened, shown here"),
            (5, true, Here::Tab, "Open for 5m, in another tab here"),
            (
                12,
                true,
                Here::No,
                "Open for 12m, in use on another device or tab",
            ),
            (185, false, Here::No, "Open for 3h, no device attached"),
        ] {
            let terminal = TerminalInfo {
                id: "x".into(),
                folder: None,
                opened_at_ms: minute,
                attached,
                number: 1,
                program: None,
                command: None,
            };
            assert_eq!(describe(&terminal, minute + minutes * minute, here), wanted);
        }
    }
}
