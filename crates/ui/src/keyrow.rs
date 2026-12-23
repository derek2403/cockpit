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
