//! When the terminal shows its row of keys (Esc, Tab, Ctrl, arrows) on a touch device.

use leptos::prelude::*;
use wasm_bindgen::prelude::*;

use crate::dom::{media, now_ms, storage};
use crate::icons::{Glyph, Icon};

const HARDWARE_KEY: &str = "cockpit.hardware-keyboard";
const CHOICE_KEY: &str = "cockpit.terminal-keys";

/// What tells a hardware keyboard from the one on the screen.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Signs {
    hardware: bool,
    /// An on-screen keyboard covers part of the page.
    on_screen: bool,
    key_at_ms: u64,
}

impl Signs {
    /// Hardware keys come with less than this between them and a key of unknown origin,
    /// as some input methods hide which key it was.
    const TYPING_MS: u64 = 10_000;

    /// Only hardware keys say where on the keyboard they are.
    fn key(&mut self, code: &str, now_ms: u64) {
        if self.on_screen {
            return;
        }
        if !matches!(code, "" | "Unidentified") {
            self.hardware = true;
            self.key_at_ms = now_ms;
        } else if now_ms.saturating_sub(self.key_at_ms) > Self::TYPING_MS {
            // A floating keyboard covers nothing that could be measured.
            self.hardware = false;
        }
    }

    fn covered(&mut self, on_screen: bool) {
        self.on_screen = on_screen;
        self.hardware &= !on_screen;
    }
}

/// What to remember after a tap on the button: nothing if that is the automatic state.
fn choice_after(shown: bool, automatic: bool) -> Option<bool> {
    (shown == automatic).then_some(!shown)
}

/// The size of the screen, however narrow the window is.
const TABLET: &str =
    "(any-pointer: coarse) and (min-device-width: 600px) and (min-device-height: 600px)";

/// Names what [`quiet`] has added to a field.
const QUIET: &str = "data-quiet";

fn each(selector: &str, act: impl Fn(&web_sys::Element)) {
    let Ok(found) = document().query_selector_all(selector) else {
        return;
    };
    for i in 0..found.length() {
        if let Some(element) = found.get(i).and_then(|node| node.dyn_into().ok()) {
            act(&element);
        }
    }
}

fn quiet() {
    each(
        "textarea:not([data-quiet]), input:not([data-quiet])",
        |field| {
            let mut added = Vec::new();
            for (name, value) in [
                ("autocorrect", "off"),
                ("autocapitalize", "off"),
                ("spellcheck", "false"),
                ("writingsuggestions", "false"),
                ("autocomplete", "off"),
            ] {
                if !field.has_attribute(name) && field.set_attribute(name, value).is_ok() {
                    added.push(name);
                }
            }
            let _ = field.set_attribute(QUIET, &added.join(" "));
        },
    );
}

fn unquiet() {
    each("[data-quiet]", |field| {
        for name in field.get_attribute(QUIET).unwrap_or_default().split(' ') {
            let _ = field.remove_attribute(name);
        }
        let _ = field.remove_attribute(QUIET);
    });
}

#[derive(Clone, Copy)]
pub struct KeyRow {
    signs: StoredValue<Signs>,
    /// Remembered, so that the row does not vanish at the first key after each reload.
    hardware: RwSignal<bool>,
    /// Shown or hidden by hand.
    choice: RwSignal<Option<bool>>,
}

impl KeyRow {
    /// Lives as long as the page.
    pub fn new() -> Self {
        let hardware = storage::get(HARDWARE_KEY).is_some();
        let row = Self {
            signs: StoredValue::new(Signs {
                hardware,
                ..Signs::default()
            }),
            hardware: RwSignal::new(hardware),
            choice: RwSignal::new(storage::get(CHOICE_KEY).map(|choice| choice == "shown")),
        };
        if media("(any-pointer: coarse)") {
            let on_key = Closure::<dyn Fn(web_sys::KeyboardEvent)>::new(
                move |event: web_sys::KeyboardEvent| {
                    row.learn(|signs| signs.key(&event.code(), now_ms()));
                },
            );
            // Captured, as xterm keeps most keys to itself.
            let _ = window().add_event_listener_with_callback_and_bool(
                "keydown",
                on_key.into_js_value().unchecked_ref(),
                true,
            );
        }
        row
    }

    fn learn(self, sign: impl FnOnce(&mut Signs)) {
        self.signs.update_value(sign);
        let hardware = self.signs.get_value().hardware;
        if hardware != self.hardware.get_untracked() {
            self.hardware.set(hardware);
            storage::set(HARDWARE_KEY, if hardware { "yes" } else { "" });
        }
    }

    /// Whether an on-screen keyboard covers part of the page now.
    pub fn covered(self, on_screen: bool) {
        self.learn(|signs| signs.covered(on_screen));
    }

    /// iPadOS shows the slim panel of a hardware keyboard.
    pub fn has_panel(self) {
        self.learn(|signs| signs.hardware = true);
    }

    /// Whether a hardware keyboard is in use on a touch device, as far as is known.
    pub fn has_hardware(self) -> bool {
        self.hardware.get()
    }

    /// With nothing to suggest, iPadOS has no use for the panel with words that it floats over
    /// the bottom of the page. It reads this as a field gets the focus, which is too early to
    /// know of a keyboard that has not been used yet. So no field asks for suggestions on a
    /// tablet, ever. On a phone they only go while a hardware keyboard is in use.
    pub fn quiet_fields(self) {
        let always = media(TABLET);
        Effect::new(move || {
            if self.has_hardware() || always {
                quiet();
            } else {
                unquiet();
            }
        });
        let on_change = Closure::<dyn Fn()>::new(move || {
            if always || self.hardware.get_untracked() {
                quiet();
            }
        });
        let observer = web_sys::MutationObserver::new(on_change.as_ref().unchecked_ref());
        on_change.forget();
        let options = web_sys::MutationObserverInit::new();
        options.set_child_list(true);
        options.set_subtree(true);
        if let (Ok(observer), Some(body)) = (observer, document().body()) {
            let _ = observer.observe_with_options(&body, &options);
        }
    }

    pub fn is_shown(self) -> bool {
        self.choice.get().unwrap_or(!self.hardware.get())
    }

    fn toggle(self) {
        let choice = choice_after(untrack(|| self.is_shown()), !self.hardware.get_untracked());
        self.choice.set(choice);
        let stored = match choice {
            Some(true) => "shown",
            Some(false) => "hidden",
            None => "",
        };
        storage::set(CHOICE_KEY, stored);
    }
}

#[component]
pub fn KeyRowButton(
    /// Whether Ctrl in the row is down. Hiding the row must not leave it so, unseen.
    ctrl: RwSignal<bool>,
) -> impl IntoView {
    let row = expect_context::<KeyRow>();
    Effect::new(move || {
        if !row.is_shown() {
            ctrl.set(false);
        }
    });
    let title = move || {
        if row.is_shown() {
            "Hide the terminal keys"
        } else {
            "Show the terminal keys"
        }
    };
    view! {
        // Keeping the focus where it is keeps the on-screen keyboard open.
        <button type="button" class="icon-button keys-button" aria-label=title title=title
            aria-expanded=move || row.is_shown().to_string()
            on:pointerdown=|event| event.prevent_default()
            on:click=move |_| row.toggle()
        >
            <Icon glyph=Glyph::Keyboard />
        </button>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboards_are_told_apart() {
        let mut signs = Signs::default();
        signs.key("Unidentified", 1_000);
        signs.key("", 2_000);
        assert!(!signs.hardware);
        signs.key("KeyA", 3_000);
        assert!(signs.hardware);
        // An input method, and later a floating keyboard.
        signs.key("Unidentified", 9_000);
        assert!(signs.hardware);
        signs.key("Unidentified", 60_000);
        assert!(!signs.hardware);

        signs.key("KeyA", 61_000);
        signs.covered(false);
        assert!(signs.hardware);
        signs.covered(true);
        assert!(!signs.hardware);
        // Some on-screen keyboards name their keys.
        signs.key("KeyA", 62_000);
        assert!(!signs.hardware);
        signs.covered(false);
        assert!(!signs.hardware);
        signs.key("KeyA", 63_000);
        assert!(signs.hardware);
    }

    #[test]
    fn a_second_tap_goes_back_to_automatic() {
        for automatic in [true, false] {
            let choice = choice_after(automatic, automatic);
            assert_eq!(choice, Some(!automatic));
            assert_eq!(choice_after(!automatic, automatic), None);
        }
    }
}
