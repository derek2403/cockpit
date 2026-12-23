//! Page layout and everything that spans components.

use leptos::prelude::*;
use wasm_bindgen::JsCast;

use crate::chat::ChatView;
use crate::connect::{ConnectScreen, SettingsDialog};
use crate::dom::{fragment, is_hidden, listen, media, now_ms, set_fragment, sleep};
use crate::header::Header;
use crate::picker::ChatBar;
use crate::route::{Route, token_from};
use crate::settings::{Settings, check_token};
use crate::sidebar::Sidebar;
use crate::state::{Connection, Deck, Drawer, Gate};
use crate::terminal::{TerminalDrawer, is_toggle};

const NARROW: &str = "(max-width: 800px)";

/// Stores the token of a sign-in link and removes it from the address bar and history.
fn take_token() -> bool {
    let Some(token) = token_from(&fragment()) else {
        return false;
    };
    set_fragment("#/", true);
    if check_token(&token).is_err() {
        return false;
    }
    Settings {
        token,
        ..Settings::load()
    }
    .save();
    true
}

#[component]
pub fn App() -> impl IntoView {
    take_token();
    let initial = if Settings::load().token.is_empty() {
        Gate::SignIn
    } else {
        Gate::Ready
    };
    let gate = RwSignal::new(initial);
    listen(&window(), "hashchange", move |_| {
        if take_token() {
            gate.set(Gate::Ready);
        }
    });
    let on_change = Callback::new(move |settings: Settings| {
        gate.set(if settings.token.is_empty() {
            Gate::SignIn
        } else {
            Gate::Ready
        });
    });
    fit_to_keyboard();

    move || match gate.get() {
        Gate::Ready => view! { <Dashboard gate=gate on_change=on_change /> }.into_any(),
        gate => view! { <ConnectScreen gate=gate on_change=on_change /> }.into_any(),
    }
}

/// Height of the visible part of the page while an on-screen keyboard covers the rest.
/// Zooming in shrinks the visual viewport as well, which `scale` undoes.
fn height_above_keyboard(layout: f64, visible: f64, scale: f64) -> Option<f64> {
    let visible = visible * scale;
    (layout - visible > 120.0).then_some(visible)
}

/// iOS lays the page out behind the on-screen keyboard. Shrinking the page to the
/// visible part keeps the composer and the terminal above it.
fn fit_to_keyboard() {
    let Some(viewport) = window().visual_viewport() else {
        return;
    };
    let update = {
        let viewport = viewport.clone();
        move |_| {
            let Some(root) = document().document_element() else {
                return;
            };
            let root: web_sys::HtmlElement = root.unchecked_into();
            let scale = viewport.scale();
            let height =
                height_above_keyboard(root.client_height().into(), viewport.height(), scale);
            let _ = root
                .class_list()
                .toggle_with_force("has-keyboard", height.is_some());
            let style = web_sys::HtmlElement::style(&root);
            if let Some(height) = height {
                let _ = style.set_property("--page-height", &format!("{height}px"));
                // Somebody who zoomed in is panning around; leave that alone.
                if scale < 1.01 {
                    window().scroll_to_with_x_and_y(0.0, 0.0);
                }
            } else {
                let _ = style.remove_property("--page-height");
            }
        }
    };
    listen(&viewport, "resize", update.clone());
    listen(&viewport, "scroll", update);
}

#[component]
fn Dashboard(gate: RwSignal<Gate>, on_change: Callback<Settings>) -> impl IntoView {
    let deck = Deck::new(gate, Settings::load());
    provide_context(deck);
    deck.start();

    listen(&window(), "popstate", move |_| {
        let route = Route::parse(&fragment());
        if token_from(&fragment()).is_none()
            && deck.route.with_untracked(|current| *current != route)
        {
            deck.sidebar_open.set(false);
            deck.route.set(route);
        }
    });
    listen(&window(), "keydown", move |event| {
        let event: web_sys::KeyboardEvent = event.unchecked_into();
        if is_toggle(&event) {
            event.prevent_default();
            deck.toggle_drawer();
        } else if event.key() == "Escape" && deck.sidebar_open.get_untracked() {
            deck.sidebar_open.set(false);
        }
    });
    wasm_bindgen_futures::spawn_local(async move {
        loop {
            sleep(1_000).await;
            if deck.now.try_get_untracked().is_none() {
                break;
            }
            if !is_hidden() {
                deck.now.set(now_ms());
            }
        }
    });

    let narrow = RwSignal::new(media(NARROW));
    if let Ok(Some(query)) = window().match_media(NARROW) {
        listen(&query, "change", move |_| narrow.set(media(NARROW)));
    }
    if narrow.get_untracked() && deck.route.with_untracked(|route| route.folder.is_none()) {
        deck.sidebar_open.set(true);
    }
    let covered = move || narrow.get() && deck.sidebar_open.get();

    let settings_open = RwSignal::new(false);
    let session = Memo::new(move |_| {
        deck.route
            .with(|r| Some((r.folder.clone()?, r.session.clone()?)))
    });
    let has_folder = Memo::new(move |_| deck.route.with(|route| route.folder.is_some()));
    let unreachable = move || {
        deck.connection.get() == Connection::Offline
            && deck.folders.with(|folders| folders.value.is_none())
    };
    let sessions_error = move || {
        deck.sessions
            .with(|sessions| sessions.error.clone().filter(|_| sessions.value.is_none()))
    };

    view! {
        <div class="app" class:has-sidebar=move || deck.sidebar_open.get()>
            <Header on_settings=move |()| settings_open.set(true) />
            <div class="body">
                <Sidebar />
                <div class="scrim" on:click=move |_| deck.sidebar_open.set(false)></div>
                <main class="stage" inert=covered>
                    <Show
                        when=move || has_folder.get()
                        fallback=move || view! {
                            <div class="empty is-page">
                                {move || if unreachable() {
                                    view! {
                                        <h2>"The Mac is not answering"</h2>
                                        <p>"Check that it is awake, that the daemon is running and that Tailscale is connected. This page keeps trying."</p>
                                        <button type="button" class="button" on:click=move |_| settings_open.set(true)>"Connection settings"</button>
                                    }.into_any()
                                } else {
                                    view! {
                                        <h2>"Choose a folder"</h2>
                                        <p>"Its most recent chat opens, ready to continue."</p>
                                        <button type="button" class="button only-narrow" on:click=move |_| deck.sidebar_open.set(true)>"Show folders"</button>
                                    }.into_any()
                                }}
                            </div>
                        }
                    >
                        <ChatBar />
                        {move || match session.get() {
                            Some((folder, session)) => view! { <ChatView folder=folder session=session /> }.into_any(),
                            None => view! {
                                <div class="empty is-page">
                                    {move || sessions_error().map(|error| view! {
                                        <h2>"The chats could not be loaded"</h2>
                                        <p>{error}</p>
                                        <button type="button" class="button" on:click=move |_| deck.load_sessions()>"Try again"</button>
                                    })}
                                </div>
                            }.into_any(),
                        }}
                    </Show>
                    <Show when=move || deck.drawer.get() != Drawer::Closed>
                        <TerminalDrawer />
                    </Show>
                </main>
            </div>
            <SettingsDialog open=settings_open on_change=on_change />
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_height() {
        assert_eq!(height_above_keyboard(746.0, 746.0, 1.0), None);
        // The bar above a hardware keyboard is no keyboard.
        assert_eq!(height_above_keyboard(746.0, 691.0, 1.0), None);
        assert_eq!(height_above_keyboard(746.0, 326.0, 1.0), Some(326.0));
        // Zoomed in, without and with a keyboard.
        assert_eq!(height_above_keyboard(746.0, 373.0, 2.0), None);
        assert_eq!(height_above_keyboard(746.0, 163.0, 2.0), Some(326.0));
    }
}
