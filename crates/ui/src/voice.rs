//! Dictating a prompt: the page records, the Mac writes it down, and the text goes to the
//! cursor in the draft. It is never sent by itself.
//!
//! What goes on belongs to the chat it was said in, not to the prompt box on screen, so that
//! the text finds its draft after the user has gone to another chat.

mod microphone;
mod sound;
mod view;
pub use view::{DictateButton, KeptElsewhere, VoiceRow, has_no_other_focus};

use std::collections::HashMap;
use std::sync::Arc;

use js_sys::Uint8Array;
use leptos::prelude::*;
use protocol::{MAX_VOICE_SECONDS, VOICE_RATE, VoiceInfo, VoiceLanguage};
use send_wrapper::SendWrapper;
use wasm_bindgen_futures::spawn_local;
use web_sys::AbortController;

use crate::api::{self, Failure};
use crate::composer::drafts;
use crate::dom::{is_hidden, listen, now_ms, sleep, storage};
use crate::mention::{byte_at, utf16_len};
use crate::state::Cockpit;
use microphone::{Microphone, Opening, Stop, Trouble};
use sound::Sound;

const LANGUAGE_KEY: &str = "cockpit.voice.language";
/// What the meter shows at once, a tenth of a second each.
const LEVELS: usize = 48;
/// Less than this is a slip of the finger.
const SHORTEST_MS: u32 = 400;
/// What takes longer to say again is not thrown away by a key.
const DEAR_MS: u32 = 5_000;
/// The microphone is gone if nothing comes for so long, as during a call.
const SILENT_MS: u64 = 4_000;
/// Ten minutes of speech over a slow connection, and the Mac may be at another one.
const WRITE_TIMEOUT_MS: u32 = 15 * 60_000;
/// A little longer than the daemon lets macOS try.
const LOAD_TIMEOUT_MS: u32 = 31 * 60_000;
/// A helper that failed is asked again by the daemon after 30 seconds.
const ASK_AGAIN_MS: u32 = 35_000;

// ---------------------------------------------------------------- pure logic

/// Puts `spoken` at a cursor, which counts UTF-16 units like the browser. The result is the
/// byte where it goes and the text with the spaces that it needs there.
pub fn fitted(draft: &str, cursor: u32, spoken: &str) -> (usize, String) {
    let at = byte_at(draft, cursor);
    let (before, after) = draft.split_at(at);
    let spoken = spoken.trim();
    let (Some(first), Some(last)) = (spoken.chars().next(), spoken.chars().next_back()) else {
        return (at, String::new());
    };
    let mut text = String::new();
    if let Some(c) = before.chars().next_back()
        && !c.is_whitespace()
        && !"([{\u{201c}\u{2018}\u{ab}".contains(c)
        && !is_closing(first)
        && !(is_unspaced(c) || is_unspaced(first))
    {
        text.push(' ');
    }
    text.push_str(spoken);
    if let Some(c) = after.chars().next()
        && !c.is_whitespace()
        && !is_closing(c)
        && !(is_unspaced(c) || is_unspaced(last))
    {
        text.push(' ');
    }
    (at, text)
}

fn is_closing(c: char) -> bool {
    ".,;:!?)]}%\u{2026}\u{201d}\u{2019}\u{bb}".contains(c)
}

/// Chinese, Japanese and Thai put no spaces between words.
fn is_unspaced(c: char) -> bool {
    matches!(c, '\u{0e00}'..='\u{0eff}' | '\u{3000}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff00}'..='\u{ffef}')
}

/// How long it has been, and near the end how long it may still be.
fn clock(seconds: u32) -> String {
    const WARNING: u32 = 30;
    let left = MAX_VOICE_SECONDS.saturating_sub(seconds);
    if left <= WARNING {
        return format!("{left} s left");
    }
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn parts(id: &str) -> (String, Option<String>) {
    let mut parts = id.split(['-', '_']);
    let language = parts.next().unwrap_or_default().to_lowercase();
    // There may be a script in between, as in `zh-Hant-TW`.
    let region =
        parts.find(|part| part.len() == 2 || part.len() == 3 && part.parse::<u16>().is_ok());
    (language, region.map(str::to_uppercase))
}

/// The best of `languages` for what a device wants: the same region before another one.
fn closest<'a>(
    languages: impl Iterator<Item = &'a VoiceLanguage> + Clone,
    wanted: &str,
) -> Option<&'a VoiceLanguage> {
    let wanted = parts(wanted);
    let mut all = languages.clone();
    all.find(|language| parts(&language.id) == wanted)
        .or_else(|| {
            languages
                .clone()
                .find(|language| parts(&language.id).0 == wanted.0)
        })
}

/// What to begin with: what this device wants among what is on the Mac, else English.
fn first_choice(languages: &[VoiceLanguage], device: &[String]) -> Option<String> {
    let installed = || languages.iter().filter(|language| language.installed);
    let wanted = device
        .iter()
        .find_map(|wanted| closest(installed(), wanted));
    let choice = wanted
        .or_else(|| closest(installed(), "en-US"))
        .or_else(|| closest(languages.iter(), "en-US"))
        .or_else(|| installed().next())
        .or_else(|| languages.first());
    choice.map(|language| language.id.clone())
}

/// Those on the Mac and the others, each with the languages of this device first.
fn sorted(languages: &[VoiceLanguage], device: &[String]) -> [Vec<VoiceLanguage>; 2] {
    let device: Vec<_> = device.iter().map(|id| parts(id)).collect();
    let place = |language: &VoiceLanguage| {
        let own = parts(&language.id);
        let at = device.iter().position(|wanted| wanted.0 == own.0);
        (at.unwrap_or(device.len()), !device.contains(&own))
    };
    [true, false].map(|installed| {
        let of_this = languages.iter().filter(|l| l.installed == installed);
        let mut list: Vec<_> = of_this.cloned().collect();
        // Keeps the order of names among equals.
        list.sort_by_key(place);
        list
    })
}

/// `English (United States)` takes too much room beside the meter.
fn short_name(language: &VoiceLanguage) -> String {
    let name = language.name.split(" (").next().unwrap_or_default();
    match parts(&language.id).1 {
        Some(region) => format!("{name} ({region})"),
        None => name.to_owned(),
    }
}

// ---------------------------------------------------------------- state

/// The chat that the words are for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    folder: String,
    session: String,
}

/// A whole WAV file, only ever in memory.
type Recording = Arc<SendWrapper<Uint8Array>>;

#[derive(Clone)]
enum State {
    /// The browser may be asking for the microphone.
    Starting,
    Recording,
    Writing {
        /// It ended by itself.
        was_full: bool,
        request: Arc<SendWrapper<AbortController>>,
        /// `None` for the moment in which the end of it still comes from the microphone.
        recording: Option<Recording>,
    },
    /// It was not written down, but nothing is lost.
    Kept {
        folder: String,
        reason: String,
        recording: Recording,
        /// It was tried. Otherwise the user has stopped it.
        was_tried: bool,
    },
    /// There is nothing to try again with.
    Failed(String),
}

impl State {
    /// Whether it would be lost with the page.
    fn is_held(&self) -> bool {
        !matches!(self, Self::Failed(_))
    }
}

fn length_ms(recording: &Recording) -> u32 {
    recording.length() / (VOICE_RATE * 2 / 1000)
}

/// What is being recorded now.
struct Work {
    place: Place,
    sound: Sound,
    heard_at: u64,
    microphone: Microphone,
}

/// How a chat on screen takes the text.
type Insert = Callback<String>;

#[derive(Clone, Copy)]
pub struct Voice {
    info: RwSignal<VoiceInfo>,
    /// What the user has chosen on this device.
    chosen: RwSignal<Option<String>>,
    /// The language whose model is being loaded, and why one could not be.
    loading: RwSignal<Option<String>>,
    load_error: RwSignal<Option<String>>,
    /// By chat.
    states: RwSignal<HashMap<String, (u32, State)>>,
    levels: RwSignal<Vec<f32>>,
    seconds: RwSignal<u32>,
    /// The chat whose microphone is on its way.
    starting: StoredValue<Option<(String, Stop)>, LocalStorage>,
    work: StoredValue<Option<Work>, LocalStorage>,
    /// Of the chats on screen.
    boxes: RwSignal<HashMap<String, Insert>>,
    /// Where the last text ended in a draft, for what is said next. A phone without its
    /// keyboard has no cursor to go by.
    ends: StoredValue<HashMap<String, (String, u32)>>,
    /// Tells a late answer from that of the present attempt.
    attempt: StoredValue<u32>,
}

impl Voice {
    pub fn new() -> Self {
        Self {
            info: RwSignal::default(),
            chosen: RwSignal::new(storage::get(LANGUAGE_KEY)),
            loading: RwSignal::new(None),
            load_error: RwSignal::new(None),
            states: RwSignal::default(),
            levels: RwSignal::default(),
            seconds: RwSignal::new(0),
            starting: StoredValue::new_local(None),
            work: StoredValue::new_local(None),
            boxes: RwSignal::default(),
            ends: StoredValue::default(),
            attempt: StoredValue::new(0),
        }
    }

    /// The microphone is off whenever the page is out of sight. iOS takes it then anyway.
    pub fn watch(self, cockpit: Cockpit) {
        listen(&document(), "visibilitychange", move |_| {
            if is_hidden() {
                self.stop_starting();
                self.finish(cockpit);
            }
        });
        listen(&window(), "pagehide", move |_| self.finish(cockpit));
        listen(&window(), "beforeunload", move |event| {
            if untrack(|| self.holds_anything()) {
                event.prevent_default();
            }
        });
    }

    /// Whether a reload would lose what was said. It is only ever in memory.
    pub fn holds_anything(self) -> bool {
        let held = self
            .states
            .try_with(|states| states.values().any(|(_, state)| state.is_held()));
        held == Some(true)
    }

    /// The oldest recording that waits in a chat which is not on screen.
    fn kept_elsewhere(self) -> Option<Place> {
        let kept = self.states.with(|states| {
            let kept = states
                .iter()
                .filter_map(|(session, (attempt, state))| match state {
                    State::Kept { folder, .. } => Some((*attempt, session, folder)),
                    _ => None,
                });
            let elsewhere = self.boxes.with(|boxes| {
                kept.filter(|(_, session, _)| !boxes.contains_key(*session))
                    .min()
            });
            elsewhere.map(|(_, session, folder)| (session.clone(), folder.clone()))
        });
        kept.map(|(session, folder)| Place { folder, session })
    }

    pub fn has_kept_elsewhere(self) -> bool {
        self.kept_elsewhere().is_some()
    }

    /// At each new connection, as the daemon may be another one by now.
    pub fn refresh(self, cockpit: Cockpit) {
        spawn_local(async move {
            for _ in 0..3 {
                let Some(settings) = cockpit.settings.try_get_value() else {
                    return;
                };
                let info = match api::voice(&settings).await {
                    Ok(info) => info,
                    // The daemon predates this.
                    Err(Failure::NotFound) => VoiceInfo::default(),
                    // What was there before most likely still is.
                    Err(failure) => {
                        cockpit.check(&failure);
                        if !matches!(failure, Failure::Refused(_)) {
                            return;
                        }
                        sleep(ASK_AGAIN_MS).await;
                        continue;
                    }
                };
                self.info.try_set(info);
                return;
            }
        });
    }

    pub fn is_available(self) -> bool {
        self.info.with(|info| info.available)
    }

    fn language(self) -> Option<VoiceLanguage> {
        self.info.with(|info| {
            let known = |id: String| info.languages.iter().find(|l| l.id == id).cloned();
            let chosen = self.chosen.get().and_then(known);
            chosen.or_else(|| known(first_choice(&info.languages, &device_languages())?))
        })
    }

    fn choose(self, id: String) {
        storage::set(LANGUAGE_KEY, &id);
        self.load_error.set(None);
        self.chosen.set(Some(id));
    }

    /// Has macOS load the model of a language.
    fn load(self, cockpit: Cockpit, id: String) {
        if self.loading.with_untracked(Option::is_some) {
            return;
        }
        self.load_error.set(None);
        self.loading.set(Some(id.clone()));
        let settings = cockpit.settings.get_value();
        spawn_local(async move {
            let until = now_ms() + u64::from(LOAD_TIMEOUT_MS);
            let loaded = loop {
                let answer = api::load_voice_language(&settings, id.clone(), LOAD_TIMEOUT_MS).await;
                // A phone that locks itself drops the request, but the Mac goes on. Who asks
                // again waits for the same load.
                if answer != Err(Failure::Unreachable) || now_ms() > until {
                    break answer;
                }
                sleep(3_000).await;
                while is_hidden() {
                    sleep(1_000).await;
                }
                // The user has signed out.
                if self.loading.try_get_untracked().is_none() {
                    return;
                }
            };
            self.loading.try_set(None);
            match loaded {
                Ok(info) => {
                    self.info.try_set(info);
                }
                Err(failure) => {
                    cockpit.check(&failure);
                    self.load_error.try_set(Some(failure.message()));
                    // The Mac may have gone on without this page.
                    self.refresh(cockpit);
                }
            }
        });
    }

    fn state(self, session: &str) -> Option<State> {
        self.states
            .with(|states| states.get(session).map(|(_, state)| state.clone()))
    }

    /// Whether more text is about to come, so that nothing should be sent yet.
    pub fn is_busy(self, session: &str) -> bool {
        self.states.with(|states| {
            matches!(
                states.get(session),
                Some((
                    _,
                    State::Starting | State::Recording | State::Writing { .. }
                ))
            )
        })
    }

    fn set(self, session: &str, state: State) -> u32 {
        let attempt = self.attempt.try_update_value(|n| {
            *n += 1;
            *n
        });
        let attempt = attempt.unwrap_or_default();
        self.states.try_update(|states| {
            states.insert(session.to_owned(), (attempt, state));
        });
        attempt
    }

    fn clear(self, session: &str) {
        self.states.try_update(|states| states.remove(session));
    }

    fn is_current(self, session: &str, attempt: u32) -> bool {
        let states = self.states;
        states.try_with_untracked(|states| states.get(session).map(|(n, _)| *n) == Some(attempt))
            == Some(true)
    }

    /// Only within a tap or a key press.
    fn start(self, cockpit: Cockpit, place: Place) {
        // There is one microphone, and what was said elsewhere is not to be lost.
        self.finish(cockpit);
        let session = place.session.clone();
        let (opening, stop) = match Opening::begin() {
            Ok(begun) => begun,
            Err(trouble) => return self.fail(&session, trouble),
        };
        self.starting.set_value(Some((session.clone(), stop)));
        self.levels.set(vec![0.0; LEVELS]);
        self.seconds.set(0);
        let attempt = self.set(&session, State::Starting);
        let rate = opening.rate();
        spawn_local(async move {
            let opened = opening
                .open(
                    move |samples| self.hear(cockpit, attempt, &samples),
                    move || spawn_local(async move { self.finish(cockpit) }),
                )
                .await;
            // Cancelled meanwhile. Dropping it turns it off.
            if !self.is_current(&session, attempt) {
                return;
            }
            self.starting.try_set_value(None);
            if is_hidden() {
                return self.clear(&session);
            }
            let microphone = match opened {
                Ok(microphone) => microphone,
                Err(trouble) => return self.fail(&session, trouble),
            };
            self.work.try_set_value(Some(Work {
                place,
                sound: Sound::new(rate),
                heard_at: now_ms(),
                microphone,
            }));
            self.states.update(|states| {
                states.insert(session.clone(), (attempt, State::Recording));
            });
            self.guard(cockpit, &session, attempt).await;
        });
    }

    fn fail(self, session: &str, trouble: Trouble) {
        let message = trouble.message(&crate::devices::own_name());
        self.set(session, State::Failed(message));
    }

    fn hear(self, cockpit: Cockpit, attempt: u32, samples: &[f32]) {
        let heard = self.work.try_update_value(|work| {
            let work = work.as_mut()?;
            if !self.is_current(&work.place.session, attempt) {
                return None;
            }
            let mut levels = Vec::new();
            work.sound.push(samples, |level| levels.push(level));
            work.heard_at = now_ms();
            Some((levels, work.sound.millis() / 1000, work.sound.is_full()))
        });
        let Some((levels, seconds, is_full)) = heard.flatten() else {
            return;
        };
        if !levels.is_empty() {
            self.levels.update(|shown| {
                shown.extend(levels);
                shown.drain(..shown.len().saturating_sub(LEVELS));
            });
        }
        if self.seconds.get_untracked() != seconds {
            self.seconds.set(seconds);
        }
        if is_full {
            // Not from within the call of the microphone, which ends with this.
            spawn_local(async move { self.finish(cockpit) });
        }
    }

    /// Ends a recording that gets nothing any more, as during a call on a phone.
    async fn guard(self, cockpit: Cockpit, session: &str, attempt: u32) {
        loop {
            sleep(1_000).await;
            if !self.is_current(session, attempt) {
                return;
            }
            let silent = self.work.try_with_value(|work| {
                let heard_at = work.as_ref().map_or(0, |work| work.heard_at);
                now_ms().saturating_sub(heard_at) > SILENT_MS
            });
            if silent != Some(false) {
                let is_empty = self
                    .work
                    .try_with_value(|work| work.as_ref().is_none_or(|w| w.sound.millis() == 0));
                if is_empty == Some(true) {
                    self.cancel(session);
                    self.fail(session, Trouble::Taken);
                } else {
                    self.finish(cockpit);
                }
                return;
            }
        }
    }

    /// Turns the microphone off and has what was said written down.
    fn finish(self, cockpit: Cockpit) {
        self.end(cockpit, true);
    }

    /// Turns the microphone off. What was said is kept if it is not `wanted` now.
    fn end(self, cockpit: Cockpit, wanted: bool) {
        let work = self.work.try_update_value(Option::take).flatten();
        let Some(work) = work else { return };
        let Work {
            place,
            mut sound,
            microphone,
            ..
        } = work;
        let Ok(request) = AbortController::new() else {
            return;
        };
        let was_full = sound.is_full();
        let state = State::Writing {
            was_full,
            request: Arc::new(SendWrapper::new(request)),
            recording: None,
        };
        let attempt = self.set(&place.session, state);
        spawn_local(async move {
            sound.push(&microphone.rest().await, |_| {});
            if !self.is_current(&place.session, attempt) {
                return;
            }
            if sound.millis() < SHORTEST_MS {
                let message = "That was too short. Tap Done when you have finished speaking.";
                self.set(&place.session, State::Failed(message.into()));
                return;
            }
            let file = sound.finish();
            let recording = Arc::new(SendWrapper::new(Uint8Array::from(&file[..])));
            if wanted {
                self.write_down(cockpit, place, recording, was_full);
            } else {
                self.put_by(&place, recording);
            }
        });
    }

    /// The user has stopped it, and it may have been by mistake.
    fn put_by(self, place: &Place, recording: Recording) {
        let state = State::Kept {
            folder: place.folder.clone(),
            reason: "It was stopped.".into(),
            recording,
            was_tried: false,
        };
        self.set(&place.session, state);
    }

    fn write_down(self, cockpit: Cockpit, place: Place, recording: Recording, was_full: bool) {
        let keep = {
            let (place, recording) = (place.clone(), recording.clone());
            move |reason: String| {
                let state = State::Kept {
                    folder: place.folder,
                    reason,
                    recording,
                    was_tried: true,
                };
                self.set(&place.session, state);
            }
        };
        let Some(language) = untrack(|| self.language()) else {
            return keep("The Mac has no language for this.".into());
        };
        if !language.installed {
            return keep(format!(
                "{} is not on {} yet.",
                language.name,
                crate::host::current().name
            ));
        }
        let (Some(settings), Ok(controller)) =
            (cockpit.settings.try_get_value(), AbortController::new())
        else {
            return;
        };
        let signal = controller.signal();
        let request = Arc::new(SendWrapper::new(controller));
        let session = place.session.clone();
        let state = State::Writing {
            was_full,
            request,
            recording: Some(recording.clone()),
        };
        let attempt = self.set(&session, state);
        spawn_local(async move {
            spawn_local(async move {
                sleep(WRITE_TIMEOUT_MS).await;
                if self.is_current(&session, attempt) {
                    self.abort(&session);
                }
            });
            let mut answer = api::write_down(&settings, &language.id, &recording, &signal).await;
            // A phone that was locked drops its connections. That says nothing about the Mac.
            if answer == Err(Failure::Unreachable) && is_hidden() {
                while is_hidden() {
                    sleep(1_000).await;
                }
                if self.is_current(&place.session, attempt) {
                    answer = api::write_down(&settings, &language.id, &recording, &signal).await;
                }
            }
            if !self.is_current(&place.session, attempt) {
                return;
            }
            match answer {
                Ok(text) if text.trim().is_empty() => keep(format!(
                    "Nothing was heard in {}. Is this the right language and microphone?",
                    language.name
                )),
                Ok(text) => {
                    self.clear(&place.session);
                    self.land(&place, text);
                }
                Err(failure) => {
                    cockpit.check(&failure);
                    keep(match failure {
                        // macOS has dropped the model, so the list here is old.
                        Failure::Conflict => {
                            self.refresh(cockpit);
                            format!(
                                "{} is no longer on {}.",
                                language.name,
                                crate::host::current().name
                            )
                        }
                        failure => failure.message(),
                    });
                }
            }
        });
    }

    fn abort(self, session: &str) {
        let state = self
            .states
            .try_with_untracked(|states| states.get(session).cloned());
        if let Some((_, State::Writing { request, .. })) = state.flatten() {
            request.abort();
        }
    }

    /// Into the prompt box if its chat is on screen, else into the saved draft.
    fn land(self, place: &Place, text: String) {
        let Place { folder, session } = place;
        let shown = self
            .boxes
            .try_with_untracked(|boxes| boxes.get(session).copied());
        if let Some(insert) = shown.flatten() {
            return insert.run(text);
        }
        let draft = drafts::get(session);
        let cursor = self.end_in(session, &draft).unwrap_or(utf16_len(&draft));
        let (at, text) = fitted(&draft, cursor, &text);
        let whole = [&draft[..at], &text, &draft[at..]].concat();
        drafts::set(folder, session, &whole);
        self.ended(session, whole, cursor + utf16_len(&text));
    }

    /// Drops what goes on in this chat, and what was said.
    fn cancel(self, session: &str) {
        self.abort(session);
        self.starting.try_update_value(|starting| {
            starting.take_if(|(of, _)| of == session);
        });
        self.work.try_update_value(|work| {
            work.take_if(|work| work.place.session == session);
        });
        self.clear(session);
    }

    /// Before the microphone is there, nothing has been said.
    fn stop_starting(self) {
        let starting = self.starting.try_update_value(Option::take).flatten();
        if let Some((session, _)) = starting {
            self.clear(&session);
        }
    }

    /// Escape is pressed out of habit too, so it only drops what is soon said again. False if it
    /// has nothing to do here.
    fn escape(self, cockpit: Cockpit, place: &Place) -> bool {
        match untrack(|| self.state(&place.session)) {
            // It has a button to discard it.
            None | Some(State::Kept { .. }) => return false,
            Some(State::Recording) if self.seconds.get_untracked() >= DEAR_MS / 1000 => {
                self.end(cockpit, false);
            }
            Some(State::Writing { recording, .. }) => match recording {
                None => {}
                Some(recording) if length_ms(&recording) >= DEAR_MS => {
                    self.abort(&place.session);
                    self.put_by(place, recording);
                }
                Some(_) => self.cancel(&place.session),
            },
            Some(_) => self.cancel(&place.session),
        }
        true
    }

    /// The chat is no more.
    pub fn forget(self, session: &str) {
        self.cancel(session);
        self.forget_end(session);
        self.boxes.try_update(|boxes| boxes.remove(session));
    }

    fn retry(self, cockpit: Cockpit, place: Place) {
        if let Some(State::Kept { recording, .. }) = untrack(|| self.state(&place.session)) {
            self.write_down(cockpit, place, recording, false);
        }
    }

    /// The prompt box of a chat has come on screen.
    pub fn attach(self, session: &str, insert: Insert) {
        self.boxes.update(|boxes| {
            boxes.insert(session.to_owned(), insert);
        });
    }

    /// It has gone. Nobody would see that the microphone is on. `waiting` is what the box could
    /// not take yet, as a prompt was on its way.
    pub fn detach(self, cockpit: Cockpit, folder: &str, session: &str, waiting: Vec<String>) {
        let known = self.boxes.try_update(|boxes| boxes.remove(session));
        // Otherwise the chat was deleted, and its draft with it.
        if known.flatten().is_some() {
            let place = Place {
                folder: folder.to_owned(),
                session: session.to_owned(),
            };
            waiting.into_iter().for_each(|text| self.land(&place, text));
        }
        self.stop_starting();
        self.finish(cockpit);
    }

    /// Ends the recording of this chat. Tells whether there was one, or one is on its way.
    pub fn done(self, cockpit: Cockpit, session: &str) -> bool {
        let state = untrack(|| self.state(session));
        if matches!(state, Some(State::Recording)) {
            self.finish(cockpit);
        }
        untrack(|| self.is_busy(session))
    }

    /// The next text goes behind this one, unless the user puts the cursor somewhere.
    pub fn ended(self, session: &str, draft: String, cursor: u32) {
        self.ends.try_update_value(|ends| {
            ends.insert(session.to_owned(), (draft, cursor));
        });
    }

    /// Where the last text ended, if nothing was written since.
    pub fn end_in(self, session: &str, draft: &str) -> Option<u32> {
        let end = self.ends.try_with_value(|ends| {
            let (known, cursor) = ends.get(session)?;
            (known == draft).then_some(*cursor)
        });
        end.flatten()
    }

    /// From now on the cursor of the field counts.
    pub fn forget_end(self, session: &str) {
        self.ends.try_update_value(|ends| ends.remove(session));
    }
}

fn device_languages() -> Vec<String> {
    let languages = window().navigator().languages();
    languages.iter().filter_map(|l| l.as_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(draft: &str, spoken: &str) -> String {
        let before = draft.split('|').next().unwrap_or_default();
        let draft = draft.replace('|', "");
        let (at, text) = fitted(&draft, utf16_len(before), spoken);
        assert_eq!(at, before.len());
        [&draft[..at], "<", &text, ">", &draft[at..]].concat()
    }

    #[test]
    fn text_gets_the_spaces_it_needs() {
        assert_eq!(joined("|", " Fix it. \n"), "<Fix it.>");
        assert_eq!(joined("Please|", "fix it"), "Please< fix it>");
        assert_eq!(joined("Please |", "fix it"), "Please <fix it>");
        assert_eq!(joined("One.\n|", "Two."), "One.\n<Two.>");
        assert_eq!(joined("a|b", "and"), "a< and >b");
        assert_eq!(joined("see |, then", "this"), "see <this>, then");
        assert_eq!(joined("(|)", "this"), "(<this>)");
        assert_eq!(joined("wait|", "..."), "wait<...>");
        assert_eq!(joined("|After", "Before."), "<Before. >After");
        assert_eq!(joined("a|", "  "), "a<>");
    }

    #[test]
    fn cursors_count_as_in_the_browser() {
        assert_eq!(
            joined("\u{1f680}\u{e9} |now", "go"),
            "\u{1f680}\u{e9} <go >now"
        );
        // Beyond the end is the end.
        assert_eq!(fitted("ab", 9, "c"), (2, " c".into()));
    }

    #[test]
    fn languages_without_spaces_get_none() {
        assert_eq!(
            joined("\u{4f60}\u{597d}|\u{4e16}", "\u{6211}"),
            "\u{4f60}\u{597d}<\u{6211}>\u{4e16}"
        );
        assert_eq!(joined("\u{d55c}|", "\u{ad6d}"), "\u{d55c}< \u{ad6d}>");
    }

    #[test]
    fn the_clock_warns_of_the_end() {
        assert_eq!(clock(0), "0:00");
        assert_eq!(clock(65), "1:05");
        assert_eq!(clock(MAX_VOICE_SECONDS - 31), "9:29");
        assert_eq!(clock(MAX_VOICE_SECONDS - 30), "30 s left");
        assert_eq!(clock(MAX_VOICE_SECONDS + 1), "0 s left");
    }

    fn languages(ids: &[&str]) -> Vec<VoiceLanguage> {
        let language = |id: &&str| VoiceLanguage {
            id: id.trim_end_matches('*').into(),
            name: format!("Name of {id}"),
            installed: id.ends_with('*'),
        };
        ids.iter().map(language).collect()
    }

    fn first(ids: &[&str], device: &[&str]) -> Option<String> {
        let device: Vec<_> = device.iter().map(|id| (*id).to_owned()).collect();
        first_choice(&languages(ids), &device)
    }

    #[test]
    fn the_first_language_is_one_of_the_device_that_is_installed() {
        let all = ["de-DE", "en-GB*", "en-US*", "fr-FR*", "zh-TW*"];
        assert_eq!(first(&all, &["en-us"]).unwrap(), "en-US");
        assert_eq!(first(&all, &["en-AU"]).unwrap(), "en-GB");
        assert_eq!(first(&all, &["de-DE", "fr"]).unwrap(), "fr-FR");
        assert_eq!(first(&all, &["zh-Hant-TW"]).unwrap(), "zh-TW");
        assert_eq!(first(&all, &["ja-JP"]).unwrap(), "en-US");
        assert_eq!(first(&all, &[]).unwrap(), "en-US");
    }

    #[test]
    fn without_any_model_it_is_english_that_is_to_be_loaded() {
        assert_eq!(first(&["de-DE", "en-US"], &["de-DE"]).unwrap(), "en-US");
        assert_eq!(first(&["de-DE", "fr-FR*"], &["it"]).unwrap(), "fr-FR");
        assert_eq!(first(&[], &["it"]), None);
    }

    #[test]
    fn the_menu_begins_with_what_is_likely() {
        let all = languages(&[
            "da-DK", "de-DE*", "en-AU*", "en-GB", "en-US*", "fr-FR*", "ms-MY",
        ]);
        let device = ["fr-FR".to_owned(), "en-US".to_owned()];
        let ids = sorted(&all, &device).map(|list| {
            let ids: Vec<_> = list.into_iter().map(|language| language.id).collect();
            ids.join(" ")
        });
        assert_eq!(ids, ["fr-FR en-US en-AU de-DE", "en-GB da-DK ms-MY"]);
    }

    #[test]
    fn names_are_short_but_differ() {
        let name = |id: &str, name: &str| {
            short_name(&VoiceLanguage {
                id: id.into(),
                name: name.into(),
                installed: true,
            })
        };
        assert_eq!(name("en-US", "English (United States)"), "English (US)");
        assert_eq!(name("zh-Hant-TW", "Chinese (Taiwan)"), "Chinese (TW)");
        assert_eq!(name("eo", "Esperanto"), "Esperanto");
    }
}
