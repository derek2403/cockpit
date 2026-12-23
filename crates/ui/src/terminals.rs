//! The list of the terminals that run on the Mac, whichever device started them.

use leptos::html;
use leptos::prelude::*;
use protocol::TerminalInfo;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, Failure};
use crate::format::age;
use crate::icons::{Glyph, Icon};
use crate::state::{Cockpit, Drawer, use_cockpit};

/// Kept up to date while the drawer is there.
#[derive(Clone, Copy)]
pub struct Terminals {
    /// `None` until known, and with a daemon that has no such list.
    list: RwSignal<Option<Vec<TerminalInfo>>>,
    error: RwSignal<Option<String>>,
    /// Counts requests, as only the answer to the latest one matters.
    turn: StoredValue<u32>,
}

impl Terminals {
    pub fn new() -> Self {
        Self {
            list: RwSignal::new(None),
            error: RwSignal::new(None),
            turn: StoredValue::new(0),
        }
    }

    pub fn refresh(self, cockpit: Cockpit) {
        // Nothing is left to update once the dashboard has gone.
        let drawer = cockpit.drawer.try_get_untracked();
        if drawer.is_some_and(|drawer| drawer != Drawer::Closed) {
            spawn_local(self.request(cockpit, None));
        }
    }

    fn end(self, cockpit: Cockpit, id: String) {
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
            Ok(list) if self.turn.get_value() == turn => {
                self.error.set(None);
                self.list.set(Some(list));
            }
            Ok(_) | Err(Failure::NotFound) => {}
            Err(failure) => {
                cockpit.check(&failure);
                if end.is_some() {
                    self.error.set(Some(failure.message()));
                }
            }
        }
    }
}

fn describe(terminal: &TerminalInfo, now_ms: u64, here: bool) -> String {
    let open = match age(now_ms, terminal.opened_at_ms).as_str() {
        "now" => "Just opened".into(),
        age => format!("Open for {age}"),
    };
    let shown = match (here, terminal.attached) {
        (true, _) => "shown here",
        (_, true) => "in use on another device or tab",
        _ => "no device attached",
    };
    format!("{open}, {shown}")
}

/// The button in the header of the drawer, and the list it opens. `current` is the terminal
/// on screen.
#[component]
pub fn TerminalList(
    current: Signal<Option<String>>,
    #[prop(into)] on_open: Callback<TerminalInfo>,
) -> impl IntoView {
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
    let show = move |_| {
        terminals.error.set(None);
        terminals.refresh(cockpit);
        if let Some(dialog) = dialog.get_untracked() {
            let _ = dialog.show_modal();
        }
    };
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
        let here = Memo::new(move |_| current.get() == Some(id.get_value()));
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
                    <strong>{place}</strong>
                    <span>{state}</span>
                </div>
                <Show when=move || !here.get()>
                    <button type="button" class="button is-small" aria-label=open_label.clone()
                        on:click=move |_| {
                            close();
                            if let Some(terminal) = latest.get_untracked() {
                                on_open.run(terminal);
                            }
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
            <button type="button" class="icon-button" aria-label="Open terminals" title="All terminals on the Mac"
                aria-haspopup="dialog" on:click=show
            >
                <Icon glyph=Glyph::Windows />
            </button>
        </Show>
        <dialog class="dialog" node_ref=dialog aria-labelledby="terminals-title">
            <div class="dialog-head">
                <h2 id="terminals-title">"Terminals on the Mac"</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| close()>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <Show when=move || terminals.error.with(Option::is_some)>
                <div class="error-box" role="alert">
                    <Icon glyph=Glyph::Alert />
                    <span>{move || terminals.error.get()}</span>
                </div>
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
            (0, true, true, "Just opened, shown here"),
            (
                12,
                true,
                false,
                "Open for 12m, in use on another device or tab",
            ),
            (185, false, false, "Open for 3h, no device attached"),
        ] {
            let terminal = TerminalInfo {
                id: "x".into(),
                folder: None,
                opened_at_ms: minute,
                attached,
            };
            assert_eq!(describe(&terminal, minute + minutes * minute, here), wanted);
        }
    }
}
