//! The window of the Finder: where it floats over the page, and what moves and sizes it.

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{Element, PointerEvent};

use super::finder::Finder;
use super::use_files;
use crate::dom::{media, now_ms, on_resize, storage};
use crate::icons::{Glyph, Icon};

const FRAME_KEY: &str = "cockpit.files.window";
const FULL_KEY: &str = "cockpit.files.full";

/// Kept free around the window where it could cover everything.
const MARGIN: f64 = 12.0;
const USUAL: (f64, f64) = (1000.0, 640.0);
const LEAST: (f64, f64) = (340.0, 280.0);
/// How much of the title bar stays on the page, to the right and below. That is enough to
/// get past the lights and arrows, and over the shortcut panel of iPadOS.
const KEPT: (f64, f64) = (260.0, 96.0);
/// Nearer than this, it was a click and no drag.
const SLACK: f64 = 3.0;
const DOUBLE_MS: u64 = 400;

/// Here the Finder has the whole screen. As in the stylesheet.
pub fn is_phone() -> bool {
    media("(max-width: 600px)")
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Frame {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

/// The page without the part that an on-screen keyboard covers.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Room {
    width: f64,
    height: f64,
    has_keyboard: bool,
}

impl Frame {
    fn full(room: Room) -> Self {
        Self {
            x: MARGIN,
            y: MARGIN,
            width: room.width - 2.0 * MARGIN,
            height: room.height - 2.0 * MARGIN,
        }
    }

    fn usual(room: Room) -> Self {
        let most = Self::full(room);
        let (width, height) = (USUAL.0.min(most.width), USUAL.1.min(most.height));
        Self {
            x: ((room.width - width) / 2.0).round(),
            y: ((room.height - height) / 2.0).round(),
            width,
            height,
        }
    }

    /// No larger than the page, and never where its title bar is out of reach.
    fn fit(self, room: Room) -> Self {
        let most = Self::full(room);
        let width = self.width.max(LEAST.0).min(most.width);
        let height = self.height.max(LEAST.1).min(most.height);
        // To the left less may leave the page: the right end of the bar is all buttons.
        let x = self.x.min(room.width - KEPT.0.min(width)).max(-0.4 * width);
        // Over a keyboard all of it shows, as that types into it.
        let lowest = if room.has_keyboard {
            room.height - height - MARGIN
        } else {
            room.height - KEPT.1
        };
        let y = self.y.min(lowest).max(0.0);
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// This size, held at the same place of the title bar as `full` is at `x`.
    fn taken_from(self, full: Self, x: f64) -> Self {
        let share = (x - full.x) / full.width.max(1.0);
        Self {
            x: x - share * self.width,
            y: full.y,
            ..self
        }
    }

    fn save(self) -> String {
        format!("{} {} {} {}", self.x, self.y, self.width, self.height)
    }

    fn load(text: &str) -> Option<Self> {
        let numbers: Result<Vec<f64>, _> = text.split(' ').map(str::parse).collect();
        match numbers.ok()?[..] {
            [x, y, width, height] if x + y + width + height < f64::INFINITY => Some(Self {
                x,
                y,
                width,
                height,
            }),
            _ => None,
        }
    }
}

/// What the lights share with the window.
#[derive(Clone, Copy)]
struct Size {
    /// Nothing until somebody has moved it. It is then in the middle.
    frame: RwSignal<Option<Frame>>,
    is_full: RwSignal<bool>,
}

impl Size {
    fn load() -> Self {
        Self {
            frame: RwSignal::new(storage::get(FRAME_KEY).and_then(|text| Frame::load(&text))),
            is_full: RwSignal::new(storage::get(FULL_KEY).is_some()),
        }
    }

    fn save(self) {
        let frame = self.frame.get_untracked();
        storage::set(FRAME_KEY, &frame.map(Frame::save).unwrap_or_default());
        let is_full = self.is_full.get_untracked();
        storage::set(FULL_KEY, if is_full { "yes" } else { "" });
    }

    fn toggle_full(self) {
        self.is_full.update(|full| *full = !*full);
        self.save();
    }
}

#[derive(Clone, Copy)]
struct Grab {
    resizes: bool,
    from: (f64, f64),
    /// Of the window when it was grabbed.
    frame: Frame,
    has_moved: bool,
}

/// What of the window is grabbed here, if anything: the corner, or an empty place of the bar.
fn grabbed(event: &PointerEvent) -> Option<bool> {
    let target = event.target()?.dyn_into::<Element>().ok()?;
    let is_in = |selector| target.closest(selector).is_ok_and(|found| found.is_some());
    if is_in(".finder-grip") {
        return Some(true);
    }
    let is_bar = is_in(".finder-bar, .finder-top");
    (is_bar && !is_in("button, .filter")).then_some(false)
}

/// The focus is nowhere, or on something that takes no keys, such as a button that has just
/// been turned off.
fn is_focus_lost() -> bool {
    document()
        .active_element()
        .is_none_or(|e| e.matches("body, :disabled").unwrap_or_default())
}

/// It floats over the whole page, and everything behind it can be used.
#[component]
pub fn FinderWindow(covered: Signal<bool>) -> impl IntoView {
    let files = use_files();
    let size = Size::load();
    provide_context(size);
    let desk = NodeRef::<html::Div>::new();
    let room = RwSignal::new(Room {
        width: 0.0,
        height: 0.0,
        has_keyboard: false,
    });
    Effect::new(move || {
        let Some(desk) = desk.get() else { return };
        let element = desk.clone();
        let measure = move || {
            let page = document().document_element();
            room.set(Room {
                width: element.client_width().into(),
                height: element.client_height().into(),
                has_keyboard: page.is_some_and(|e| e.class_list().contains("has-keyboard")),
            });
        };
        measure();
        on_resize(&[&desk], measure);
    });
    let shown = Memo::new(move |_| {
        let room = room.get();
        if size.is_full.get() {
            return Frame::full(room);
        }
        let frame = size.frame.get().unwrap_or_else(|| Frame::usual(room));
        frame.fit(room)
    });

    let grab = StoredValue::new(None::<Grab>);
    let last_click = StoredValue::new(0_u64);
    let at = |event: &PointerEvent| (f64::from(event.client_x()), f64::from(event.client_y()));
    let on_down = move |event: PointerEvent| {
        if !event.is_primary() || event.button() != 0 || is_phone() {
            return;
        }
        let Some(resizes) = grabbed(&event) else {
            return;
        };
        let window = event.current_target();
        if let Some(window) = window.and_then(|t| t.dyn_into::<Element>().ok()) {
            let _ = window.set_pointer_capture(event.pointer_id());
        }
        // A finger that drags does not bring the focus by itself.
        if !files.has_focus() {
            files.take_focus();
        }
        grab.set_value(Some(Grab {
            resizes,
            from: at(&event),
            frame: shown.get_untracked(),
            has_moved: false,
        }));
    };
    let on_move = move |event: PointerEvent| {
        let Some(mut held) = grab.get_value().filter(|_| event.is_primary()) else {
            return;
        };
        let (x, y) = at(&event);
        let (dx, dy) = (x - held.from.0, y - held.from.1);
        let room = room.get_untracked();
        if !held.has_moved {
            if dx.hypot(dy) < SLACK {
                return;
            }
            held.has_moved = true;
            if size.is_full.get_untracked() {
                if !held.resizes {
                    let before = size.frame.get_untracked();
                    let before = before.unwrap_or_else(|| Frame::usual(room)).fit(room);
                    held.frame = before.taken_from(held.frame, held.from.0);
                }
                size.is_full.set(false);
            }
            grab.set_value(Some(held));
        }
        let mut frame = held.frame;
        if held.resizes {
            frame.width = (frame.width + dx).min(room.width - frame.x);
            frame.height = (frame.height + dy).min(room.height - frame.y);
        } else {
            (frame.x, frame.y) = (frame.x + dx, frame.y + dy);
        }
        size.frame.set(Some(frame.fit(room)));
    };
    let on_up = move |_| {
        let Some(held) = grab.try_update_value(Option::take).flatten() else {
            return;
        };
        if held.has_moved {
            last_click.set_value(0);
            size.save();
        } else if !held.resizes {
            let now = now_ms();
            let is_second = now.saturating_sub(last_click.get_value()) < DOUBLE_MS;
            last_click.set_value(if is_second { 0 } else { now });
            if is_second {
                size.toggle_full();
            }
        }
    };

    view! {
        <div class="finder-desk" node_ref=desk>
            <section
                class="files is-window"
                aria-label="Files"
                tabindex="-1"
                inert=covered
                style:left=move || format!("{}px", shown.get().x)
                style:top=move || format!("{}px", shown.get().y)
                style:width=move || format!("{}px", shown.get().width)
                style:height=move || format!("{}px", shown.get().height)
                on:pointerdown=on_down
                on:pointermove=on_move
                on:pointerup=on_up
                on:pointercancel=on_up
                // Only for the section itself: a click between the things in it.
                on:focus=move |_| files.take_focus()
                on:click=move |_| request_animation_frame(move || if is_focus_lost() {
                    files.take_focus();
                })
            >
                <Finder />
                <div class="finder-grip" aria-hidden="true"></div>
            </section>
        </div>
    }
}

/// The three buttons at the top left of a window of macOS.
#[component]
pub fn Lights() -> impl IntoView {
    let files = use_files();
    let size = expect_context::<Size>();
    let full_name = move || {
        if size.is_full.get() {
            "Smaller window"
        } else {
            "Full size"
        }
    };
    view! {
        <div class="finder-top">
            <div class="lights">
                <button type="button" class="light is-red" aria-label="Close the files" title="Close (Esc)" on:click=move |_| files.close()>
                    <i><Icon glyph=Glyph::Close /></i>
                </button>
                <button type="button" class="light is-yellow" aria-label="Put away" title="Put away, as it is" on:click=move |_| files.put_away()>
                    <i><Icon glyph=Glyph::Minus /></i>
                </button>
                <button type="button" class="light is-green" aria-label=full_name title=full_name on:click=move |_| size.toggle_full()>
                    <i><Icon glyph=Glyph::Plus /></i>
                </button>
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: Room = Room {
        width: 1180.0,
        height: 820.0,
        has_keyboard: false,
    };

    fn frame(x: f64, y: f64, width: f64, height: f64) -> Frame {
        Frame {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn in_the_middle_at_first() {
        assert_eq!(Frame::usual(PAGE), frame(90.0, 90.0, 1000.0, 640.0));
        let small = Room {
            width: 700.0,
            height: 500.0,
            ..PAGE
        };
        assert_eq!(Frame::usual(small), Frame::full(small));
    }

    #[test]
    fn stays_within_reach() {
        let usual = Frame::usual(PAGE);
        assert_eq!(usual.fit(PAGE), usual);
        let moved = |x, y| Frame { x, y, ..usual }.fit(PAGE);
        assert_eq!((moved(-2e3, -50.0).x, moved(-2e3, -50.0).y), (-400.0, 0.0));
        assert_eq!((moved(2e3, 2e3).x, moved(2e3, 2e3).y), (920.0, 724.0));
        // The page got smaller, and then a keyboard came.
        let portrait = Room {
            width: 820.0,
            height: 1180.0,
            ..PAGE
        };
        assert_eq!(usual.fit(portrait).width, 796.0);
        let typing = Room {
            height: 400.0,
            has_keyboard: true,
            ..PAGE
        };
        let above = moved(100.0, 700.0).fit(typing);
        assert_eq!((above.y, above.height), (12.0, 376.0));
        // Not even a page without room breaks it.
        let none = Room {
            width: 0.0,
            height: 0.0,
            ..PAGE
        };
        assert_eq!(usual.fit(none).y, 0.0);
        assert!(frame(0.0, 0.0, 10.0, 10.0).fit(PAGE).width >= LEAST.0);
    }

    #[test]
    fn dragged_out_of_full_size() {
        let taken = frame(0.0, 0.0, 578.0, 400.0).taken_from(Frame::full(PAGE), 590.0);
        // The pointer was in the middle, and still is.
        assert_eq!(taken, frame(301.0, 12.0, 578.0, 400.0));
    }

    #[test]
    fn remembered() {
        let some = frame(-20.5, 0.0, 700.0, 500.0);
        assert_eq!(Frame::load(&some.save()), Some(some));
        for broken in ["", "1 2 3", "1 2 3 x", "NaN 0 1 1", "inf 0 1 1"] {
            assert_eq!(Frame::load(broken), None);
        }
    }
}
