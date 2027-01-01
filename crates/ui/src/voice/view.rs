//! The button beside the prompt and the row above it.

use leptos::ev;
use leptos::prelude::*;
use protocol::VoiceLanguage;

use super::{LEVELS, Place, State, Voice, clock, device_languages, short_name, sorted};
use crate::dom::{listen, media};
use crate::icons::{Glyph, Icon};
use crate::state::{Cockpit, use_cockpit};

/// Presses leave the focus, and with it the keyboard of a phone, where it is.
fn keep_focus(event: ev::MouseEvent) {
    event.prevent_default();
}

/// Starts, and ends what it has started.
fn toggle(cockpit: Cockpit, place: StoredValue<Place>) {
    let voice = cockpit.voice;
    let place = place.get_value();
    let is_kept = matches!(
        untrack(|| voice.state(&place.session)),
        Some(State::Kept { .. })
    );
    if !is_kept && !voice.done(cockpit, &place.session) {
        voice.start(cockpit, place);
    }
}

/// Goes beside the button that attaches files. Nothing at all if the host cannot do it.
#[component]
pub fn DictateButton(folder: String, session: String, disabled: Signal<bool>) -> impl IntoView {
    let cockpit = use_cockpit();
    let voice = cockpit.voice;
    let place = StoredValue::new(Place { folder, session });
    let state = move || place.with_value(|place| voice.state(&place.session));
    let is_live = move || matches!(state(), Some(State::Starting | State::Recording));
    // What was said has to be seen to first. Ending a recording is always possible.
    let rests = move || match state() {
        Some(State::Kept { .. } | State::Writing { .. }) => true,
        Some(State::Starting | State::Recording) => false,
        _ => disabled.get(),
    };
    let label = move || {
        if is_live() {
            "Done dictating"
        } else {
            "Dictate"
        }
    };
    view! {
        <Show when=move || voice.is_available()>
            <button
                type="button"
                class="shots-add voice-button"
                class:is-live=is_live
                aria-label=label
                title=move || format!("{} (Ctrl Shift D)", label())
                disabled=rests
                on:mousedown=keep_focus
                on:click=move |_| toggle(cockpit, place)
            >
                <Icon glyph=Glyph::Microphone />
            </button>
        </Show>
    }
}

/// What the row shows. It is only made anew when this changes.
#[derive(Clone, PartialEq)]
enum Shown {
    Live,
    Writing(bool),
    /// Why, and whether it was tried.
    Kept(String, bool),
    Failed(String),
}

/// Between the text and the buttons below it, so that those stay where they are.
#[component]
pub fn VoiceRow(
    folder: String,
    session: String,
    disabled: Signal<bool>,
    /// Gives the prompt box the focus after a key has closed the row.
    on_close: Callback<()>,
) -> impl IntoView {
    let cockpit = use_cockpit();
    let voice = cockpit.voice;
    let place = StoredValue::new(Place { folder, session });
    let state = move || place.with_value(|place| voice.state(&place.session));
    let shown = Memo::new(move |_| {
        Some(match state()? {
            State::Starting | State::Recording => Shown::Live,
            State::Writing { was_full, .. } => Shown::Writing(was_full),
            State::Kept {
                reason, was_tried, ..
            } => Shown::Kept(reason, was_tried),
            State::Failed(reason) => Shown::Failed(reason),
        })
    });
    let is_starting = Memo::new(move |_| matches!(state(), Some(State::Starting)));
    let cancel = move || {
        place.with_value(|place| voice.cancel(&place.session));
        on_close.run(());
    };
    listen_to_keys(cockpit, place, disabled, on_close);
    let done = move |_| {
        place.with_value(|place| voice.done(cockpit, &place.session));
    };
    // The errors are alerts of their own.
    let status = Memo::new(move |last: Option<&(bool, &'static str)>| {
        let was_writing = last.is_some_and(|(writing, _)| *writing);
        match shown.get() {
            Some(Shown::Live) if is_starting.get() => (false, "Starting the microphone"),
            Some(Shown::Live) => (false, "Recording"),
            Some(Shown::Writing(_)) => (true, "Writing down"),
            None if was_writing => (false, "Dictation finished"),
            _ => (false, ""),
        }
    });
    let row = move || {
        Some(match shown.get()? {
            Shown::Live => view! {
                <div class="voice" role="group" aria-label="Dictation">
                    <button type="button" class="icon-button" aria-label="Cancel" title="Cancel" on:mousedown=keep_focus on:click=move |_| cancel()>
                        <Icon glyph=Glyph::Close />
                    </button>
                    <span class="voice-time" class:is-starting=is_starting>
                        {move || if is_starting.get() { "Starting\u{2026}".into() } else { clock(voice.seconds.get()) }}
                    </span>
                    <Meter voice=voice />
                    <LanguageChoice voice=voice />
                    <button type="button" class="button is-primary" disabled=is_starting on:mousedown=keep_focus on:click=done>"Done"</button>
                    <MissingModel cockpit=cockpit />
                </div>
            }
            .into_any(),
            Shown::Writing(was_full) => view! {
                <div class="voice" role="group" aria-label="Dictation">
                    <button type="button" class="icon-button" aria-label="Cancel" title="Cancel" on:mousedown=keep_focus on:click=move |_| cancel()>
                        <Icon glyph=Glyph::Close />
                    </button>
                    <span class="voice-writing">
                        {was_full.then_some("This is the longest recording there can be. ")}
                        "Writing down\u{2026}"
                    </span>
                </div>
            }
            .into_any(),
            Shown::Kept(reason, was_tried) => view! {
                <div class="voice is-kept" role="group" aria-label="Dictation">
                    <p class="voice-reason" role="alert">{reason} " The recording is still here."</p>
                    <span class="voice-actions">
                        <LanguageChoice voice=voice />
                        <button type="button" class="button is-quiet" on:mousedown=keep_focus on:click=move |_| cancel()>"Discard"</button>
                        <button
                            type="button"
                            class="button is-primary"
                            disabled=move || voice.language().is_none_or(|language| !language.installed)
                            on:mousedown=keep_focus
                            on:click=move |_| voice.retry(cockpit, place.get_value())
                        >{if was_tried { "Try again" } else { "Write down" }}</button>
                    </span>
                    <MissingModel cockpit=cockpit />
                </div>
            }
            .into_any(),
            Shown::Failed(reason) => view! {
                <div class="voice is-failed">
                    <p class="voice-reason" role="alert">{reason}</p>
                    <button type="button" class="icon-button" aria-label="Dismiss" title="Dismiss" on:mousedown=keep_focus on:click=move |_| cancel()>
                        <Icon glyph=Glyph::Close />
                    </button>
                </div>
            }
            .into_any(),
        })
    };
    view! {
        <span class="visually-hidden" role="status">{move || status.get().1}</span>
        {row}
    }
}

/// Control, Shift and D starts and ends, Escape stops. Only from the prompt box or from
/// nowhere in particular: both have other meanings in a terminal, an editor or the Finder.
fn listen_to_keys(
    cockpit: Cockpit,
    place: StoredValue<Place>,
    disabled: Signal<bool>,
    on_close: Callback<()>,
) {
    let voice = cockpit.voice;
    // On the document, which has its turn before the window with what Escape closes there.
    listen(&document(), "keydown", move |event| {
        let event: web_sys::KeyboardEvent = wasm_bindgen::JsCast::unchecked_into(event);
        if event.default_prevented() || event.is_composing() || event.repeat() || !is_ours() {
            return;
        }
        let state = place.with_value(|place| untrack(|| voice.state(&place.session)));
        // What lies over the chat is what Escape closes. A recording can be ended from there.
        let is_covered = is_there(".stage[inert]") || cockpit.sidebar_open.get_untracked();
        let is_toggle = event.ctrl_key()
            && event.shift_key()
            && !event.alt_key()
            && !event.meta_key()
            && event.key().eq_ignore_ascii_case("d")
            && match state {
                Some(State::Starting | State::Recording) => true,
                Some(_) => !is_covered,
                None => {
                    !is_covered && untrack(|| voice.is_available()) && !disabled.get_untracked()
                }
            };
        if is_toggle {
            toggle(cockpit, place);
        } else if event.key() == "Escape"
            && !is_covered
            && place.with_value(|place| voice.escape(cockpit, place))
        {
            on_close.run(());
        } else {
            return;
        }
        event.prevent_default();
        event.stop_propagation();
    });
}

fn is_there(selector: &str) -> bool {
    let found = document().query_selector(selector);
    found.is_ok_and(|found| found.is_some())
}

/// Whether the focus is in the prompt box or nowhere, with no window over the page.
fn is_ours() -> bool {
    !is_there("dialog[open], .mac-screen") && has_no_other_focus()
}

pub fn has_no_other_focus() -> bool {
    document()
        .active_element()
        .is_none_or(|element| element.matches("body, .composer *").unwrap_or(true))
}

/// A recording that waits in another chat would be forgotten there, and be lost with the page.
#[component]
pub fn KeptElsewhere() -> impl IntoView {
    let cockpit = use_cockpit();
    let place = Memo::new(move |_| cockpit.voice.kept_elsewhere());
    move || {
        place.get().map(|Place { folder, session }| {
            view! {
                <button type="button" on:click=move |_| {
                    cockpit.sidebar_open.set(false);
                    cockpit.navigate(folder.clone(), Some(session.clone()), false);
                }>"Dictation not written down"</button>
            }
        })
    }
}

/// The last seconds, or one steady bar where movement is not wanted.
#[component]
fn Meter(voice: Voice) -> impl IntoView {
    let is_steady = media("(prefers-reduced-motion: reduce)");
    let bar = move |i: usize| {
        let scale = move || {
            voice.levels.with(|levels| {
                let level = |i: usize| levels.get(i).copied().unwrap_or_default();
                let level = match is_steady {
                    false => level(i),
                    true if level(LEVELS - 1) * LEVELS as f32 > i as f32 => 0.5,
                    true => 0.0,
                };
                format!("scaleY({:.2})", 0.1 + 0.9 * level)
            })
        };
        view! { <i style:transform=scale></i> }
    };
    view! { <span class="voice-meter" class:is-steady=is_steady aria-hidden="true">{(0..LEVELS).map(bar).collect_view()}</span> }
}

/// The short name, with the menu of the system over it.
#[component]
fn LanguageChoice(voice: Voice) -> impl IntoView {
    let current = Memo::new(move |_| voice.language());
    let option = move |language: VoiceLanguage| {
        let id = language.id.clone();
        let is_current = move || current.with(|c| c.as_ref().is_some_and(|c| c.id == id));
        view! { <option value=language.id selected=is_current>{language.name}</option> }
    };
    let groups = move || {
        let lists = voice
            .info
            .with(|info| sorted(&info.languages, &device_languages()));
        let names = [
            format!("On {}", crate::host::current().name),
            "To be loaded first".to_owned(),
        ];
        names
            .into_iter()
            .zip(lists)
            .filter(|(_, list)| !list.is_empty())
            .map(|(name, list)| {
                let options = list.into_iter().map(option).collect_view();
                view! { <optgroup label=name>{options}</optgroup> }
            })
            .collect_view()
    };
    view! {
        <label class="voice-language" title="The language you speak">
            <span>{move || current.get().map(|language| short_name(&language))}</span>
            <Icon glyph=Glyph::Chevron />
            <select aria-label="The language you speak" on:change=move |event| voice.choose(event_target_value(&event))>
                {groups}
            </select>
        </label>
    }
}

/// Only for a language whose model macOS has not loaded yet.
#[component]
fn MissingModel(cockpit: Cockpit) -> impl IntoView {
    let voice = cockpit.voice;
    let missing = Memo::new(move |_| voice.language().filter(|language| !language.installed));
    move || {
        let language = missing.get()?;
        let id = StoredValue::new(language.id.clone());
        let host = crate::host::current().name;
        let is_loading = move || voice.loading.with(|l| l.as_ref() == Some(&id.get_value()));
        let text = move || {
            if is_loading() {
                return format!(
                    "{host} loads {}. This can take a few minutes.",
                    language.name
                );
            }
            voice
                .load_error
                .get()
                .unwrap_or_else(|| format!("{} is not on {host} yet.", language.name))
        };
        Some(view! {
            <span class="voice-missing">
                <span role="status">{text}</span>
                <button
                    type="button"
                    class="button"
                    disabled=move || voice.loading.with(Option::is_some)
                    on:mousedown=keep_focus
                    on:click=move |_| voice.load(cockpit, id.get_value())
                >{move || if is_loading() { "Loading\u{2026}" } else { "Load" }}</button>
            </span>
        })
    }
}
