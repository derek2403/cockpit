//! The microphone, as long as it is in use. Dropping any part of it turns it off.
//!
//! The samples come from an `AudioWorklet`. A `MediaRecorder` has another format in each browser,
//! would have to be decoded as a whole at the end, and may lose everything when a call comes in.

use std::cell::RefCell;
use std::rc::Rc;

use js_sys::{Array, Float32Array, Function, Object, Promise, Reflect};
use leptos::prelude::window;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, future_to_promise, spawn_local};
use web_sys::{
    AudioContext, AudioNode, AudioWorkletNode, AudioWorkletNodeOptions, MediaStream,
    MediaStreamConstraints, MediaStreamTrack, MessageEvent,
};

use crate::dom::sleep;

const PROCESSOR: &str = "cockpit-voice";
/// The microphone is on already while `voice.js` is still on its way.
const MODULE_LIMIT_MS: u32 = 10_000;
/// What was heard last comes at once, unless the browser has stopped all sound.
const REST_LIMIT_MS: u32 = 300;

/// Why there is no microphone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trouble {
    /// Browsers give it only to pages with https.
    Insecure,
    Refused,
    Missing,
    /// Another app has it.
    Taken,
    Failed,
}

impl Trouble {
    fn of(error: &JsValue) -> Self {
        let name = Reflect::get(error, &"name".into()).ok();
        Self::named(&name.and_then(|name| name.as_string()).unwrap_or_default())
    }

    fn named(name: &str) -> Self {
        match name {
            "NotAllowedError" | "SecurityError" => Self::Refused,
            "NotFoundError" | "OverconstrainedError" => Self::Missing,
            "NotReadableError" | "AbortError" => Self::Taken,
            _ => Self::Failed,
        }
    }

    /// `device` is as in the list of devices, such as `iPad app`.
    pub fn message(self, device: &str) -> String {
        let is = |name| device.starts_with(name);
        match self {
            Self::Insecure => {
                "A browser only gives the microphone to a page with a secure address. Open cockpit at its https address.".into()
            }
            Self::Refused if is("iPhone") || is("iPad") => {
                let name = if is("iPad") { "iPad" } else { "iPhone" };
                format!("cockpit may not use the microphone. On this {name}, allow it in Settings, Apps, Safari, Microphone. Then close cockpit and open it again.")
            }
            Self::Refused if is("Mac") => {
                "cockpit may not use the microphone. Allow it in System Settings, Privacy & Security, Microphone, and for this page in the settings of the browser.".into()
            }
            Self::Refused => {
                "cockpit may not use the microphone. Allow it for this page in the settings of the browser.".into()
            }
            Self::Missing => "No microphone was found.".into(),
            Self::Taken => "Another app may be using the microphone. Try again.".into(),
            Self::Failed => "The microphone could not be started. Try again.".into(),
        }
    }
}

struct Stream(MediaStream);

impl Stream {
    fn tracks(&self) -> impl Iterator<Item = MediaStreamTrack> {
        let tracks = self.0.get_audio_tracks().into_iter();
        tracks.map(JsCast::unchecked_into)
    }

    fn stop(&self) {
        self.tracks().for_each(|track| {
            track.set_onended(None);
            track.stop();
        });
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Not that of the chime, which goes on as it is.
struct Context(AudioContext);

impl Drop for Context {
    fn drop(&mut self) {
        if let Ok(closed) = self.0.close() {
            ignore(closed);
        }
    }
}

/// Without a word about a refusal in the console.
fn ignore(promise: Promise) {
    spawn_local(async move {
        let _ = JsFuture::from(promise).await;
    });
}

/// A phone that locks itself ends the recording, and nobody touches it while speaking.
struct Awake(Option<Promise>);

impl Awake {
    fn new() -> Self {
        let call = || {
            let lock = Reflect::get(&window().navigator(), &"wakeLock".into()).ok()?;
            let request = Reflect::get(&lock, &"request".into()).ok()?;
            let request: Function = request.dyn_into().ok()?;
            let asked: Promise = request
                .call1(&lock, &"screen".into())
                .ok()?
                .dyn_into()
                .ok()?;
            ignore(asked.clone());
            Some(asked)
        };
        Self(call())
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        let Some(asked) = self.0.take() else { return };
        spawn_local(async move {
            let Ok(lock) = JsFuture::from(asked).await else {
                return;
            };
            let release = Reflect::get(&lock, &"release".into()).ok();
            if let Some(release) = release.and_then(|r| r.dyn_into::<Function>().ok())
                && let Ok(released) = release.call0(&lock)
            {
                let _ = JsFuture::from(Promise::resolve(&released)).await;
            }
        });
    }
}

/// Fails after so long.
fn limit(ms: u32) -> Promise {
    future_to_promise(async move {
        sleep(ms).await;
        Err(JsValue::NULL)
    })
}

/// The first of them to be settled, the first in the list if several are.
fn first(promises: [&Promise; 2]) -> Promise {
    Promise::race(&Array::of2(promises[0], promises[1]))
}

/// On its way: the browser may still ask the user.
pub struct Opening {
    context: Context,
    stream: JsFuture,
    /// Fails also when [`Stop`] is dropped.
    module: Promise,
}

/// Dropping it gives up an [`Opening`]. Nothing takes back the question of the browser, but a
/// microphone that comes after all is turned off at once.
pub struct Stop(Function);

impl Drop for Stop {
    fn drop(&mut self) {
        let _ = self.0.call0(&JsValue::NULL);
    }
}

impl Opening {
    /// Only within a tap or a key press, or the browser keeps the context silent.
    pub fn begin() -> Result<(Self, Stop), Trouble> {
        if !window().is_secure_context() {
            return Err(Trouble::Insecure);
        }
        let failed = |error: JsValue| Trouble::of(&error);
        let context = Context(AudioContext::new().map_err(failed)?);
        let module = context.0.audio_worklet().map_err(failed)?;
        let module = module.add_module("/voice.js").map_err(failed)?;
        if let Ok(resumed) = context.0.resume() {
            ignore(resumed);
        }

        let wanted = Object::new();
        for (key, value) in [
            ("channelCount", JsValue::from(1)),
            ("echoCancellation", true.into()),
            ("noiseSuppression", true.into()),
            ("autoGainControl", true.into()),
        ] {
            let _ = Reflect::set(&wanted, &key.into(), &value);
        }
        let constraints = MediaStreamConstraints::new();
        constraints.set_audio(&wanted);
        let devices = window().navigator().media_devices().map_err(failed)?;
        let stream = devices.get_user_media_with_constraints(&constraints);
        let mut stop = None;
        let stopped = Promise::new(&mut |_, reject| stop = Some(Stop(reject)));
        let module = first([&stopped, &module]);
        // Nobody may be waiting for it when it fails.
        ignore(module.clone());
        let opening = Self {
            context,
            // Made into a future at once, for the same reason.
            stream: stream.map_err(failed)?.into(),
            module,
        };
        Ok((opening, stop.ok_or(Trouble::Failed)?))
    }

    pub fn rate(&self) -> f32 {
        self.context.0.sample_rate()
    }

    /// `on_end` is called if the microphone goes away by itself.
    pub async fn open(
        self,
        on_samples: impl Fn(Vec<f32>) + 'static,
        on_end: impl Fn() + 'static,
    ) -> Result<Microphone, Trouble> {
        let failed = |error: JsValue| Trouble::of(&error);
        let stream = Stream(self.stream.await.map_err(failed)?.unchecked_into());
        let module = first([&self.module, &limit(MODULE_LIMIT_MS)]);
        JsFuture::from(module).await.map_err(|_| Trouble::Failed)?;
        let context = self.context;

        let options = AudioWorkletNodeOptions::new();
        // So the browser makes one channel of two.
        options.set_channel_count(1);
        options.set_channel_count_mode(web_sys::ChannelCountMode::Explicit);
        let node = AudioWorkletNode::new_with_options(&context.0, PROCESSOR, &options);
        let node = node.map_err(failed)?;
        let hear = Closure::<dyn Fn(MessageEvent)>::new(move |event: MessageEvent| {
            if let Ok(samples) = event.data().dyn_into::<Float32Array>() {
                on_samples(samples.to_vec());
            }
        });
        let port = node.port().map_err(failed)?;
        port.set_onmessage(Some(hear.as_ref().unchecked_ref()));
        let source = context.0.create_media_stream_source(&stream.0);
        let source = source.map_err(failed)?;
        source.connect_with_audio_node(&node).map_err(failed)?;
        // Safari only runs what leads to the output. The node itself is silent.
        node.connect_with_audio_node(&context.0.destination())
            .map_err(failed)?;
        let end = Closure::<dyn Fn()>::new(on_end);
        stream
            .tracks()
            .for_each(|track| track.set_onended(Some(end.as_ref().unchecked_ref())));
        // iOS may have paused it while it asked the user.
        if let Ok(resumed) = context.0.resume() {
            ignore(resumed);
        }
        Ok(Microphone {
            source: source.into(),
            node,
            stream,
            _context: context,
            _awake: Awake::new(),
            _hear: hear,
            _end: end,
        })
    }
}

pub struct Microphone {
    source: AudioNode,
    node: AudioWorkletNode,
    stream: Stream,
    _context: Context,
    _awake: Awake,
    _hear: Closure<dyn Fn(MessageEvent)>,
    _end: Closure<dyn Fn()>,
}

impl Microphone {
    /// Turns it off and gives what it has heard but not handed over yet: the end of the last
    /// word, and more if the page was busy.
    pub async fn rest(self) -> Vec<f32> {
        let Ok(port) = self.node.port() else {
            return Vec::new();
        };
        let heard = Rc::new(RefCell::new(Vec::new()));
        let mut hear = None;
        let all = Promise::new(&mut |resolve, _| {
            let heard = heard.clone();
            hear = Some(Closure::<dyn Fn(MessageEvent)>::new(
                move |event: MessageEvent| match event.data().dyn_into::<Float32Array>() {
                    Ok(samples) => heard.borrow_mut().extend(samples.to_vec()),
                    Err(_) => drop(resolve.call0(&JsValue::NULL)),
                },
            ));
        });
        port.set_onmessage(hear.as_ref().map(|hear| hear.as_ref().unchecked_ref()));
        let asked = port.post_message(&JsValue::NULL);
        self.stream.stop();
        if asked.is_ok() {
            let _ = JsFuture::from(first([&all, &limit(REST_LIMIT_MS)])).await;
        }
        // Before `hear`, which it would still call.
        drop(self);
        heard.take()
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        if let Ok(port) = self.node.port() {
            port.set_onmessage(None);
        }
        let _ = self.source.disconnect();
        let _ = self.node.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_says_where_to_allow_it() {
        let refused = Trouble::named("NotAllowedError");
        assert_eq!(refused, Trouble::Refused);
        assert!(refused.message("iPad app").contains("On this iPad"));
        assert!(
            refused
                .message("iPhone \u{b7} Safari")
                .contains("On this iPhone")
        );
        assert!(refused.message("Mac app").contains("System Settings"));
        assert!(refused.message("Windows \u{b7} Edge").contains("browser"));
    }

    #[test]
    fn other_errors_have_words_too() {
        assert_eq!(Trouble::named("NotFoundError"), Trouble::Missing);
        assert_eq!(Trouble::named("NotReadableError"), Trouble::Taken);
        assert_eq!(Trouble::named(""), Trouble::Failed);
    }
}
