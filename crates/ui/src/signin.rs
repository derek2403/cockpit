//! Sign-in links such as `#token=...`. Any web page can link here, so a token that is
//! already saved is replaced only after a question.

use leptos::html;
use leptos::prelude::*;

use crate::dom::{fragment, set_fragment};
use crate::route::token_from;
use crate::settings::{Settings, check_token};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    /// Without a usable token.
    None,
    /// Its token is the saved one, now or already before.
    SignedIn {
        new: bool,
    },
    Ask,
}

fn judge(saved: &str, token: &str) -> Link {
    if check_token(token).is_err() {
        Link::None
    } else if saved.is_empty() {
        Link::SignedIn { new: true }
    } else if saved == token {
        Link::SignedIn { new: false }
    } else {
        Link::Ask
    }
}

fn save(token: String) {
    let settings = Settings::load();
    Settings { token, ..settings }.save();
}

/// Handles the link the page was opened with, or has just been sent to. The token leaves
/// the address bar and the history in any case; `back_to` takes its place.
pub fn follow(back_to: &str, offered: RwSignal<Option<String>>) -> Link {
    let Some(token) = token_from(&fragment()) else {
        return Link::None;
    };
    set_fragment(back_to, true);
    let link = judge(&Settings::load().token, &token);
    match link {
        Link::SignedIn { new: true } => save(token),
        Link::Ask => offered.set(Some(token)),
        _ => {}
    }
    link
}

/// Where the page was before a `hashchange`, as a fragment without a token.
pub fn place_before(event: &web_sys::HashChangeEvent) -> String {
    fragment_of(&event.old_url())
}

fn fragment_of(url: &str) -> String {
    match url.split_once('#') {
        Some((_, place)) if token_from(place).is_none() => format!("#{place}"),
        _ => "#/".into(),
    }
}

/// Asks before the `offered` token replaces the saved one.
#[component]
pub fn ReplaceToken(
    offered: RwSignal<Option<String>>,
    #[prop(into)] on_replaced: Callback<()>,
) -> impl IntoView {
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if offered.with(Option::is_some) && !dialog.open() {
            let _ = dialog.show_modal();
        } else if offered.with(Option::is_none) && dialog.open() {
            dialog.close();
        }
    });
    let replace = move |_| {
        if let Some(token) = offered.get_untracked() {
            offered.set(None);
            save(token);
            on_replaced.run(());
        }
    };
    view! {
        <dialog class="dialog" node_ref=dialog aria-labelledby="replace-title" aria-describedby="replace-text"
            on:close=move |_| offered.set(None)
        >
            <div class="dialog-head">
                <h2 id="replace-title">"Replace the saved token on this device?"</h2>
            </div>
            <p id="replace-text">
                "A link brought another access token. Replace yours only if you opened that link yourself to sign in."
            </p>
            // First, so that it has the focus and Enter means no.
            <button type="button" class="button" autofocus on:click=move |_| offered.set(None)>"Cancel"</button>
            <button type="button" class="button is-quiet" on:click=replace>"Replace the token"</button>
        </dialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_first_token_is_taken_silently() {
        for (saved, token, link) in [
            ("", "abc", Link::SignedIn { new: true }),
            ("abc", "abc", Link::SignedIn { new: false }),
            ("abc", "xyz", Link::Ask),
            ("abc", "ABC", Link::Ask),
            ("", "", Link::None),
            ("abc", "", Link::None),
            ("abc", "a b", Link::None),
        ] {
            assert_eq!(judge(saved, token), link, "{saved:?} {token:?}");
        }
    }

    #[test]
    fn the_page_stays_where_it_was() {
        for (url, place) in [
            ("https://x.example/#/app/1-2", "#/app/1-2"),
            ("https://x.example/", "#/"),
            ("https://x.example/#token=abc", "#/"),
            ("https://x.example/#/app/1-2?token=abc", "#/"),
        ] {
            assert_eq!(fragment_of(url), place, "{url}");
        }
    }
}
