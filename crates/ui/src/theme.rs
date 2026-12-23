//! Light or dark.
//! `assets/theme.js` applies the choice, on load and in every open tab.

use leptos::prelude::*;

use crate::dom::listen;

const APPLIED: &str = "cockpit-theme-applied";

/// Whether the page is dark now, by choice or because the system is.
pub fn is_dark() -> bool {
    document()
        .document_element()
        .and_then(|root| root.get_attribute("data-theme"))
        .is_some_and(|theme| theme == "dark")
}

/// Calls `handler` after the theme may have changed, until the current owner is cleaned up.
pub fn on_change(handler: impl Fn() + 'static) {
    listen(&window(), APPLIED, move |_| handler());
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = include_str!("../assets/theme.js");
    const PAGE: &str = include_str!("../index.html");
    const STYLES: &str = include_str!("../assets/app.css");

    #[test]
    fn script_and_page_agree() {
        assert!(SCRIPT.contains(&format!("\"{APPLIED}\"")));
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
