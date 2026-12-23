//! The sound and tab title mark for finished runs.

use std::cell::RefCell;

use leptos::prelude::*;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{AudioContext, AudioContextState, OscillatorType};

use crate::dom::{is_hidden, listen, now_ms, storage};
use crate::state::Deck;

const KEY: &str = "deck.chime";
const OFF: &str = "off";
/// A sound that could not start within this time is dropped rather than played late.
const LATE_MS: u64 = 1_500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Finished,
    Failed,
}

impl Tone {
    /// The outcome of a run as a sound; stopping a run is not news to whoever did it.
    fn of(is_error: bool, aborted: bool) -> Option<Self> {
        match (aborted, is_error) {
            (true, _) => None,
            (false, true) => Some(Tone::Failed),
            (false, false) => Some(Tone::Finished),
        }
    }

    /// Frequencies in Hz: rising, or falling and more than an octave lower.
    fn notes(self) -> [f32; 2] {
        match self {
            Tone::Finished => [784.0, 1046.5],
            Tone::Failed => [329.6, 246.9],
        }
    }
}

/// The tab title, with the number of runs that finished out of sight.
fn marked(title: &str, unseen: u32) -> String {
    match unseen {
        0 => title.to_owned(),
        n => format!("({n}) {title}"),
    }
}

pub fn is_on() -> bool {
    storage::get(KEY).as_deref() != Some(OFF)
}

pub fn toggle(deck: Deck) {
    let on = !deck.chime.get_untracked();
    storage::set(KEY, if on { "" } else { OFF });
    deck.chime.set(on);
    if on {
        unlock();
        play(Tone::Finished);
    }
}

pub fn run_finished(deck: Deck, is_error: bool, aborted: bool) {
    let Some(tone) = Tone::of(is_error, aborted) else {
        return;
    };
    if is_hidden() {
        deck.unseen.update(|unseen| *unseen += 1);
    }
    if deck.chime.get_untracked() {
        play(tone);
    }
}

/// Keeps audio unlocked and the tab title current while the dashboard is shown.
pub fn watch(deck: Deck) {
    // Not `pointerdown`: for touch, browsers only count the release as a gesture. Every
    // gesture is used, as iOS can suspend the audio at any time.
    for event in ["pointerup", "click", "keydown"] {
        listen(&window(), event, move |_| {
            if deck.chime.get_untracked() {
                unlock();
            }
        });
    }
    listen(&document(), "visibilitychange", move |_| {
        if !is_hidden() {
            deck.unseen.set(0);
            if let Some(audio) = audio() {
                resume(&audio);
            }
        }
    });
    // Changed in another tab.
    listen(&window(), "storage", move |_| deck.chime.set(is_on()));
    Effect::new(move || {
        let title = deck.title.with(|title| marked(title, deck.unseen.get()));
        document().set_title(&title);
    });
}

thread_local! {
    /// The page's only context, created on the first gesture.
    static AUDIO: RefCell<Option<AudioContext>> = const { RefCell::new(None) };
}

fn audio() -> Option<AudioContext> {
    AUDIO.with_borrow(Clone::clone)
}

fn unlock() {
    if audio().is_none() {
        AUDIO.set(AudioContext::new().ok());
    }
    if let Some(audio) = audio() {
        resume(&audio);
    }
}

fn is_running(audio: &AudioContext) -> bool {
    audio.state() == AudioContextState::Running
}

fn resume(audio: &AudioContext) {
    if !is_running(audio)
        && let Ok(resumed) = audio.resume()
    {
        // Awaited only so that a refusal is not reported as an unhandled rejection.
        spawn_local(async move {
            let _ = JsFuture::from(resumed).await;
        });
    }
}

fn play(tone: Tone) {
    let Some(audio) = audio() else { return };
    if is_running(&audio) {
        let _ = schedule(&audio, tone);
        return;
    }
    let asked = now_ms();
    let Ok(resumed) = audio.resume() else { return };
    spawn_local(async move {
        let resumed = JsFuture::from(resumed).await.is_ok();
        if resumed && is_running(&audio) && now_ms().saturating_sub(asked) < LATE_MS {
            let _ = schedule(&audio, tone);
        }
    });
}

fn schedule(audio: &AudioContext, tone: Tone) -> Result<(), JsValue> {
    const PEAK: f32 = 0.16;
    for (at, frequency) in [0.02, 0.16].into_iter().zip(tone.notes()) {
        let start = audio.current_time() + at;
        let end = start + 0.55;
        let oscillator = audio.create_oscillator()?;
        // Overtones keep the low notes audible on small speakers.
        oscillator.set_type(match tone {
            Tone::Finished => OscillatorType::Sine,
            Tone::Failed => OscillatorType::Triangle,
        });
        oscillator.frequency().set_value(frequency);
        let gain = audio.create_gain()?;
        let level = gain.gain();
        level.set_value_at_time(0.0, start)?;
        level.linear_ramp_to_value_at_time(PEAK, start + 0.015)?;
        level.exponential_ramp_to_value_at_time(0.0001, end)?;
        oscillator.connect_with_audio_node(&gain)?;
        gain.connect_with_audio_node(&audio.destination())?;
        oscillator.start_with_when(start)?;
        oscillator.stop_with_when(end)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tones() {
        assert_eq!(Tone::of(false, false), Some(Tone::Finished));
        assert_eq!(Tone::of(true, false), Some(Tone::Failed));
        assert_eq!(Tone::of(false, true), None);
        assert_eq!(Tone::of(true, true), None);
        let highest_failed = Tone::Failed.notes().into_iter().fold(0.0, f32::max);
        assert!(
            Tone::Finished
                .notes()
                .iter()
                .all(|f| *f > 2.0 * highest_failed)
        );
    }

    #[test]
    fn titles() {
        assert_eq!(marked("Fix it \u{b7} app", 0), "Fix it \u{b7} app");
        assert_eq!(marked("Claude Deck", 1), "(1) Claude Deck");
        assert_eq!(marked("(1) odd", 12), "(12) (1) odd");
    }
}
