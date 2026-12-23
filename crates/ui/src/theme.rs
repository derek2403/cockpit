//! Light or dark, and the button that switches.
//! `assets/theme.js` applies the choice, on load and in every open tab.

use leptos::prelude::*;

use crate::dom::{listen, storage};
use crate::icons::{Glyph, Icon};

const KEY: &str = "cockpit.theme";
const CHOSEN: &str = "cockpit-theme-chosen";
const APPLIED: &str = "cockpit-theme-applied";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    Light,
    Dark,
}

impl Choice {
    /// As stored.
    fn name(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    /// What one press of the button leads to.
    fn other_than(is_dark: bool) -> Self {
        if is_dark { Self::Light } else { Self::Dark }
    }

    fn choose(self) {
        storage::set(KEY, self.name());
        if let Ok(event) = web_sys::Event::new(CHOSEN) {
            let _ = window().dispatch_event(&event);
        }
    }
}

/// Whether the page is dark now, by choice or because the system is.
pub fn is_dark() -> bool {
    document()
        .document_element()
        .and_then(|root| root.get_attribute("data-theme"))
        .is_some_and(|theme| theme == Choice::Dark.name())
}

/// Calls `handler` after the theme may have changed, until the current owner is cleaned up.
pub fn on_change(handler: impl Fn() + 'static) {
    listen(&window(), APPLIED, move |_| handler());
}

#[component]
pub fn ThemeButton() -> impl IntoView {
    let dark = RwSignal::new(is_dark());
    on_change(move || dark.set(is_dark()));
    let label = move || match dark.get() {
        true => "Switch to light mode",
        false => "Switch to dark mode",
    };
    view! {
        <button
            type="button"
            class="icon-button"
            aria-label=label
            title=label
            on:click=move |_| Choice::other_than(is_dark()).choose()
        >
            {move || view! { <Icon glyph=if dark.get() { Glyph::Sun } else { Glyph::Moon } /> }}
        </button>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = include_str!("../assets/theme.js");
    const PAGE: &str = include_str!("../index.html");
    const STYLES: &str = include_str!("../assets/app.css");

    #[test]
    fn one_press_always_changes_what_is_seen() {
        assert_eq!(Choice::other_than(true), Choice::Light);
        assert_eq!(Choice::other_than(false), Choice::Dark);
    }

    #[test]
    fn script_and_page_agree() {
        for name in [KEY, CHOSEN, APPLIED] {
            assert!(SCRIPT.contains(&format!("\"{name}\"")), "{name}");
        }
        // The bars of the browser and of iOS continue the page.
        for (theme, start) in [
            ("light", ":root {"),
            ("dark", ":root[data-theme=\"dark\"] {"),
        ] {
            let tokens = STYLES.split_once(start).expect(start).1;
            let color = tokens.split_once("--bg: ").unwrap().1;
            let color = color.split(';').next().unwrap();
            assert!(SCRIPT.contains(&format!("{theme}: \"{color}\"")), "{theme}");
            let bar = format!("(prefers-color-scheme: {theme})\" content=\"{color}\"");
            assert!(PAGE.contains(&bar), "{theme}");
        }
    }

    #[test]
    fn applied_before_anything_is_painted() {
        let script = PAGE.find("assets/theme.js").unwrap();
        assert!(script < PAGE.find("rel=\"css\"").unwrap());
        assert!(script > PAGE.rfind("name=\"theme-color\"").unwrap());
        // It would end the script early, or hide it from deploy/cloud/make-headers.sh.
        assert!(!SCRIPT.contains("</") && !SCRIPT.contains("<!--"));
    }

    /// A media query knows only the system, not the choice.
    #[test]
    fn styles_ask_the_page_and_not_the_system() {
        let assets = concat!(env!("CARGO_MANIFEST_DIR"), "/assets");
        for entry in std::fs::read_dir(assets).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "css") {
                let css = std::fs::read_to_string(&path).unwrap();
                assert!(!css.contains("prefers-color-scheme"), "{}", path.display());
            }
        }
    }
}
