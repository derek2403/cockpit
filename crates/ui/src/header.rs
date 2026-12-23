//! The top bar: usage limits, connection state and global actions.

use leptos::prelude::*;
use protocol::UsageWindow;

use crate::chime;
use crate::format::{self, Level};
use crate::icons::{Glyph, Icon};
use crate::state::{Connection, Drawer, use_deck};

#[component]
pub fn Header(#[prop(into)] on_settings: Callback<()>) -> impl IntoView {
    let deck = use_deck();
    let window = move |weekly: bool| {
        Signal::derive(move || {
            deck.usage.with(|u| {
                if weekly {
                    u.seven_day.clone()
                } else {
                    u.five_hour.clone()
                }
            })
        })
    };
    let connection = move || match deck.connection.get() {
        Connection::Online => ("connection is-online", "Mac online"),
        Connection::Connecting => ("connection", "Connecting"),
        Connection::Offline => ("connection is-offline", "Mac offline"),
    };

    view! {
        <header class="topbar">
            <button
                type="button"
                class="icon-button menu-button"
                aria-label="Folders"
                aria-expanded=move || deck.sidebar_open.get().to_string()
                aria-controls="sidebar"
                on:click=move |_| deck.sidebar_open.update(|open| *open = !*open)
            >
                <Icon glyph=Glyph::Menu />
            </button>
            <h1 class="wordmark">"Claude Deck"</h1>
            <div class="meters" role="group" aria-label="Usage limits">
                <MeterView name="5-hour limit" short="5h" window=window(false) />
                <MeterView name="Weekly limit" short="Week" window=window(true) />
            </div>
            <p class=move || connection().0 role="status" title=move || connection().1>
                <i aria-hidden="true"></i><span class="conn-text">{move || connection().1}</span>
            </p>
            <button
                type="button"
                class="icon-button"
                aria-label="Terminal"
                title="Terminal (Ctrl `)"
                aria-pressed=move || (deck.drawer.get() == Drawer::Open).to_string()
                class:has-shell=move || deck.drawer.get() == Drawer::Minimised
                on:click=move |_| deck.toggle_drawer()
            >
                <Icon glyph=Glyph::Terminal />
            </button>
            <button
                type="button"
                class="icon-button"
                aria-label="Sound when Claude finishes"
                title=move || format!("Sound when Claude finishes: {}", if deck.chime.get() { "on" } else { "off" })
                aria-pressed=move || deck.chime.get().to_string()
                on:click=move |_| chime::toggle(deck)
            >
                {move || view! { <Icon glyph=if deck.chime.get() { Glyph::Bell } else { Glyph::BellOff } /> }}
            </button>
            <button
                type="button"
                class="icon-button"
                aria-label="Connection settings"
                title="Connection settings"
                on:click=move |_| on_settings.run(())
            >
                <Icon glyph=Glyph::Settings />
            </button>
        </header>
    }
}

#[component]
fn MeterView(
    name: &'static str,
    short: &'static str,
    window: Signal<Option<UsageWindow>>,
) -> impl IntoView {
    let deck = use_deck();
    let meter =
        Memo::new(move |_| window.with(|w| format::meter(name, w.as_ref(), deck.now.get())));
    let known = move || meter.with(|m| m.level != Level::Unknown);
    view! {
        <div
            class=move || meter.with(|m| m.level.class())
            role="meter"
            aria-label=name
            aria-valuemin="0"
            aria-valuemax="100"
            aria-valuenow=move || known().then(|| meter.with(|m| m.fill))
            aria-valuetext=move || meter.with(|m| m.title.clone())
            title=move || meter.with(|m| m.title.clone())
        >
            <span class="meter-name"><span class="is-long">{name}</span><span class="is-short">{short}</span></span>
            <span class="meter-value">{move || meter.with(|m| m.value.clone())}</span>
            <span class="meter-reset">{move || meter.with(|m| {
                (!m.reset.is_empty()).then(|| view! { <span class="is-long">"resets in "</span>{m.reset.clone()} })
            })}</span>
            <span class="meter-bar"><i style:width=move || meter.with(|m| format!("{}%", m.fill))></i></span>
        </div>
    }
}
