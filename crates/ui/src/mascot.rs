//! A small creature that runs beside a folder or a chat while Claude works there.

use leptos::prelude::*;

/// On a grid of 16 by 16 pixels, with holes for the eyes.
const BODY: &str = "M4 5V3h2v2h4V3h2v2h1v7H3V5zM5 7v2h2V7zM9 7v2h2V7z";
/// How far it is off the ground, and its feet. The first one is the pose at rest.
const POSES: [(u32, &str); 4] = [
    (0, "M4 12h2v2H4zM10 12h2v2h-2z"),
    (1, "M2 12h3v1H2zM10 12h2v3h-2z"),
    (3, "M4 12h2v1H4zM10 12h2v1h-2z"),
    (1, "M4 12h2v3H4zM11 12h3v1h-3z"),
];

/// All poses side by side. The stylesheet moves them past a window of one pose, which the
/// browser can do without painting anything again.
#[component]
pub fn Mascot() -> impl IntoView {
    let poses = POSES.iter().zip(0..).map(|((height, feet), nth)| {
        let place = format!("translate({} {})", nth * 16, 1 - *height as i32);
        view! { <path transform=place d=format!("{BODY}{feet}") /> }
    });
    view! {
        <span class="mascot" aria-hidden="true">
            <svg viewBox="0 0 64 16" width="64" height="16" focusable="false">{poses.collect_view()}</svg>
        </span>
    }
}

#[component]
pub fn RunMark(#[prop(into)] running: Signal<bool>) -> impl IntoView {
    view! {
        <Show when=move || running.get()>
            <span class="mark" title="Claude is working here">
                <Mascot /><span class="visually-hidden">"working"</span>
            </span>
        </Show>
    }
}
