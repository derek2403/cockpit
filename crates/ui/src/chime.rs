//! The sound for finished runs and for questions, and the marks in the tab title.

use std::cell::RefCell;

use leptos::prelude::*;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{AudioContext, AudioContextState, GainNode, OscillatorType};

use crate::dom::{is_hidden, listen, now_ms, storage};
use crate::state::Cockpit;

const KEY: &str = "cockpit.chime";
const OFF: &str = "off";
const SOUND_KEY: &str = "cockpit.sound";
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

    fn notes(self, sound: Sound) -> Vec<Note> {
        match self {
            Tone::Finished => sound.notes(),
            Tone::Failed => vec![
                Note(0.0, 329.6, 0.5, OscillatorType::Triangle, 0.8),
                Note(0.3, 246.9, 1.0, OscillatorType::Triangle, 0.8),
            ],
        }
    }
}

/// Start in seconds, frequency in Hz, length in seconds, wave and level.
#[derive(Debug, Clone, Copy)]
struct Note(f64, f32, f64, OscillatorType, f32);

/// What a finished run sounds like. Chosen per device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sound {
    DoorbellTwice,
    Doorbell,
    Fanfare,
    TripleBell,
    Alert,
}

impl Sound {
    /// The first one is the default.
    pub const ALL: [Self; 5] = [
        Self::DoorbellTwice,
        Self::Doorbell,
        Self::Fanfare,
        Self::TripleBell,
        Self::Alert,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::DoorbellTwice => "Doorbell, twice",
            Self::Doorbell => "Doorbell",
            Self::Fanfare => "Fanfare",
            Self::TripleBell => "Triple bell",
            Self::Alert => "Alert",
        }
    }

    fn named(name: &str) -> Self {
        let known = Self::ALL.into_iter().find(|sound| sound.name() == name);
        known.unwrap_or(Self::ALL[0])
    }

    pub fn chosen() -> Self {
        Self::named(&storage::get(SOUND_KEY).unwrap_or_default())
    }

    fn notes(self) -> Vec<Note> {
        use OscillatorType::{Square, Triangle};
        let doorbell = |at: f64| [bell(at, 1318.5, 1.2, 0.5), bell(at + 0.4, 1046.5, 1.8, 0.5)];
        match self {
            Self::DoorbellTwice => [doorbell(0.0), doorbell(1.5)].concat().concat(),
            Self::Doorbell => doorbell(0.0).concat(),
            Self::Fanfare => vec![
                Note(0.0, 523.3, 0.2, Triangle, 0.7),
                Note(0.13, 659.3, 0.2, Triangle, 0.7),
                Note(0.26, 784.0, 0.2, Triangle, 0.7),
                Note(0.39, 1046.5, 0.9, Triangle, 0.8),
                Note(0.39, 1318.5, 0.9, Triangle, 0.45),
            ],
            Self::TripleBell => [0.0, 0.32, 0.64]
                .map(|at| bell(at, 1568.0, 0.9, 0.6))
                .concat(),
            Self::Alert => [0.0, 0.14, 0.5, 0.64]
                .map(|at| Note(at, 1760.0, 0.16, Square, 0.8))
                .to_vec(),
        }
    }
}

/// A struck bell: the overtones die away sooner.
fn bell(at: f64, frequency: f32, length: f64, level: f32) -> Vec<Note> {
    [
        (1.0, 1.0, 1.0),
        (2.0, 0.6, 0.45),
        (3.0, 0.35, 0.25),
        (4.2, 0.2, 0.15),
    ]
    .map(|(pitch, lasting, loud)| {
        let wave = OscillatorType::Sine;
        Note(at, frequency * pitch, length * lasting, wave, level * loud)
    })
    .to_vec()
}

/// Keeps the choice and lets it be heard, even while the sound is off.
pub fn choose(name: &str) {
    storage::set(SOUND_KEY, Sound::named(name).name());
    preview();
}

pub fn preview() {
    unlock();
    play(Tone::Finished);
}

/// The tab title, with the number of runs that finished out of sight, and whether a chat
/// waits for an answer.
fn marked(title: &str, unseen: u32, waiting: bool) -> String {
    let title = match unseen {
        0 => title.to_owned(),
        n => format!("({n}) {title}"),
    };
    if waiting {
        format!("Answer needed \u{b7} {title}")
    } else {
        title
    }
}

pub fn is_on() -> bool {
    storage::get(KEY).as_deref() != Some(OFF)
}

pub fn toggle(cockpit: Cockpit) {
    let on = !cockpit.chime.get_untracked();
    storage::set(KEY, if on { "" } else { OFF });
    cockpit.chime.set(on);
    if on {
        preview();
    }
}

pub fn run_finished(cockpit: Cockpit, is_error: bool, aborted: bool) {
    let Some(tone) = Tone::of(is_error, aborted) else {
        return;
    };
    if is_hidden() {
        cockpit.unseen.update(|unseen| *unseen += 1);
    }
    if cockpit.chime.get_untracked() {
        play(tone);
    }
}

/// Claude cannot go on until somebody answers. Subagents never make a sound.
pub fn question_asked(cockpit: Cockpit, by_subagent: bool) {
    if !by_subagent && cockpit.chime.get_untracked() {
        play(Tone::Finished);
    }
}

/// Keeps audio unlocked and the tab title current while the dashboard is shown.
pub fn watch(cockpit: Cockpit) {
    // Not `pointerdown`: for touch, browsers only count the release as a gesture. Every
    // gesture is used, as iOS can suspend the audio at any time.
    for event in ["pointerup", "click", "keydown"] {
        listen(&window(), event, move |_| {
            if cockpit.chime.get_untracked() {
                unlock();
            }
        });
    }
    listen(&document(), "visibilitychange", move |_| {
        if !is_hidden() {
            cockpit.unseen.set(0);
            if let Some(audio) = audio() {
                resume(&audio);
            }
        }
    });
    // Changed in another tab.
    listen(&window(), "storage", move |_| cockpit.chime.set(is_on()));
    let waiting = Memo::new(move |_| {
        cockpit.folders.with(|folders| {
            let mut folders = folders.value.iter().flatten();
            folders.any(|folder| folder.waiting)
        })
    });
    Effect::new(move || {
        let title = cockpit
            .title
            .with(|title| marked(title, cockpit.unseen.get(), waiting.get()));
        document().set_title(&title);
    });
}

thread_local! {
    /// The page's only context, created on the first gesture.
    static AUDIO: RefCell<Option<AudioContext>> = const { RefCell::new(None) };
    /// The end of the sound that was started last.
    static LAST: RefCell<Option<GainNode>> = const { RefCell::new(None) };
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
    // Below 1, as the partials of a bell add up.
    const VOLUME: f32 = 0.6;
    let volume = audio.create_gain()?;
    volume.gain().set_value(VOLUME);
    volume.connect_with_audio_node(&audio.destination())?;
    if let Some(last) = LAST.replace(Some(volume.clone())) {
        let _ = last.disconnect();
    }
    let now = audio.current_time() + 0.01;
    for Note(at, frequency, length, wave, loud) in tone.notes(Sound::chosen()) {
        let start = now + at;
        let end = start + length;
        let oscillator = audio.create_oscillator()?;
        oscillator.set_type(wave);
        oscillator.frequency().set_value(frequency);
        let gain = audio.create_gain()?;
        let level = gain.gain();
        level.set_value_at_time(0.0, start)?;
        level.linear_ramp_to_value_at_time(loud, start + 0.006)?;
        level.exponential_ramp_to_value_at_time(0.0001, end)?;
        oscillator.connect_with_audio_node(&gain)?;
        gain.connect_with_audio_node(&volume)?;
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
        let failed = Tone::Failed.notes(Sound::Alert);
        let highest = failed.iter().map(|note| note.1).fold(0.0, f32::max);
        for sound in Sound::ALL {
            let notes = Tone::Finished.notes(sound);
            assert!(notes.iter().all(|note| note.1 > 1.5 * highest), "{sound:?}");
        }
    }

    #[test]
    fn sounds() {
        assert_eq!(Sound::named(""), Sound::DoorbellTwice);
        assert_eq!(Sound::named("gone"), Sound::DoorbellTwice);
        for sound in Sound::ALL {
            assert_eq!(Sound::named(sound.name()), sound);
        }
    }

    #[test]
    fn titles() {
        assert_eq!(marked("Fix it \u{b7} app", 0, false), "Fix it \u{b7} app");
        assert_eq!(marked("cockpit", 1, false), "(1) cockpit");
        assert_eq!(marked("(1) odd", 12, false), "(12) (1) odd");
        assert_eq!(marked("a", 2, true), "Answer needed \u{b7} (2) a");
    }
}
