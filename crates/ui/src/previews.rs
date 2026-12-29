//! Dev sites that run on the Mac, such as localhost:3000, opened on this device.

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{PreviewSite, Previews as Listing};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, Failure};
use crate::dom::{on_wake, page_origin, sleep};
use crate::icons::{Glyph, Icon};
use crate::settings::is_this_device;
use crate::state::use_cockpit;

/// Whether the dialog is open.
#[derive(Clone, Copy)]
pub struct Previews(RwSignal<bool>);

impl Previews {
    pub fn new() -> Self {
        Self(RwSignal::new(false))
    }

    pub fn show(self, cockpit: crate::state::Cockpit) {
        cockpit.sidebar_open.set(false);
        self.0.set(true);
    }
}

#[component]
pub fn PreviewsButton() -> impl IntoView {
    let cockpit = use_cockpit();
    let Previews(open) = expect_context();
    let show = move |_| {
        cockpit.sidebar_open.set(false);
        open.set(true);
    };
    view! {
        <button type="button" class="rail-button previews-button" aria-label="Previews" title=format!("Previews: open a dev site of {}, such as localhost:3000, on this device", crate::host::current().name) on:click=show>
            <Icon glyph=Glyph::Globe />
        </button>
    }
}

#[component]
pub fn PreviewsDialog() -> impl IntoView {
    let Previews(open) = expect_context();
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        if open.get() && !dialog.open() {
            crate::dom::show_modal(&dialog);
        } else if !open.get() && dialog.open() {
            dialog.close();
        }
    });
    // The browser closes the dialog, and nothing behind it.
    let on_keydown = |event: ev::KeyboardEvent| {
        if event.key() == "Escape" {
            event.stop_propagation();
        }
    };
    view! {
        <dialog class="dialog previews" node_ref=dialog aria-labelledby="previews-title" on:close=move |_| open.set(false) on:keydown=on_keydown>
            <div class="dialog-head">
                <h2 id="previews-title">"Previews"</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| open.set(false)>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            <Show when=move || open.get()>
                <Sites />
            </Show>
        </dialog>
    }
}

/// `3000`, `localhost:3000` or the whole address.
fn parse_port(text: &str) -> Option<u16> {
    let text = text.trim();
    let text = text.split_once("://").map_or(text, |(_, rest)| rest);
    let authority = text.split('/').next()?;
    let port = authority.rsplit(':').next()?;
    port.parse().ok().filter(|&port| port != 0)
}

/// The rows are made anew with each answer, so the focus has to be put back.
fn focused_site() -> Option<String> {
    let focused = document().active_element()?;
    let row = focused.closest("[data-port]").ok()??;
    row.get_attribute("data-port")
}

fn focus_site(port: &str) {
    let selector = format!("[data-port='{port}'] :is(a, button)");
    if let Ok(Some(control)) = document().query_selector(&selector) {
        let _ = control.unchecked_into::<web_sys::HtmlElement>().focus();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Request {
    List,
    Share(u16),
    Stop(u16),
}

#[component]
fn Sites() -> impl IntoView {
    let cockpit = use_cockpit();
    let listing = RwSignal::new(None::<Listing>);
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(None::<Request>);
    let typed = RwSignal::new(String::new());
    let is_local = cockpit
        .settings
        .with_value(|settings| is_this_device(settings.origin(&page_origin())));

    let send = move |request: Request| {
        if busy.get_untracked().is_some() {
            return;
        }
        busy.set(Some(request));
        error.set(None);
        spawn_local(async move {
            let Some(settings) = cockpit.settings.try_get_value() else {
                return;
            };
            let result = match request {
                Request::List => api::previews(&settings).await,
                Request::Share(port) => api::share_preview(&settings, port).await,
                Request::Stop(port) => api::stop_preview(&settings, port).await,
            };
            if busy.try_set(None).is_some() {
                return;
            }
            match result {
                Ok(found) => {
                    if matches!(request, Request::Share(_)) {
                        typed.set(String::new());
                    }
                    let focused = focused_site();
                    listing.set(Some(found));
                    if let Some(port) = focused {
                        request_animation_frame(move || focus_site(&port));
                    }
                }
                Err(Failure::NotFound) => error.set(Some(format!(
                    "cockpit on {} is too old for this. Update it there.",
                    crate::host::current().name
                ))),
                Err(failure) => {
                    error.set(Some(failure.message()));
                    cockpit.check(&failure);
                }
            }
        });
    };
    send(Request::List);
    // Links may have been used, and sites stopped, while the page was away.
    on_wake(move |_| send(Request::List));
    // Each link works once, so the next tap needs another.
    let used = move |_| {
        spawn_local(async move {
            sleep(1_500).await;
            if busy.try_get_untracked().is_some() {
                send(Request::List);
            }
        });
    };

    let port = move || typed.with(|text| parse_port(text));
    let problem = move || listing.with(|l| l.as_ref()?.problem.clone().filter(|_| !is_local));
    let sites = move || listing.with(|l| l.as_ref().map_or(vec![], |l| l.sites.clone()));
    let is_empty = move || listing.with(|l| l.as_ref().is_some_and(|l| l.sites.is_empty()));

    let row = move |site: PreviewSite| {
        let port = site.port;
        let address = format!("localhost:{port}");
        let label = site.folder.clone().unwrap_or_else(|| address.clone());
        let about = match (&site.folder, &site.program) {
            (Some(_), Some(program)) => format!("{address} \u{b7} {program}"),
            (Some(_), None) => address,
            (None, _) if site.share.is_some() => format!("On {}", crate::host::current().name),
            (None, _) => String::new(),
        };
        let is_shared = site.share.is_some();
        let link = if is_local {
            Some(format!("http://localhost:{port}"))
        } else {
            site.share.map(|share| share.link)
        };
        view! {
            <li class="preview" data-port=port.to_string() class:is-shared=is_shared>
                <p class="preview-site">
                    <strong>{label.clone()}</strong>
                    <span class="muted">{about}</span>
                </p>
                <div class="preview-actions">
                    {match link {
                        Some(link) => view! {
                            <a class="button is-primary" href=link target="_blank" rel="noopener noreferrer" on:click=used aria-label=format!("Open {label} on this device")>
                                "Open on this device"
                            </a>
                        }.into_any(),
                        None => view! {
                            <button type="button" class="button" aria-label=format!("Share {label}")
                                disabled=move || problem().is_some()
                                aria-disabled=move || busy.get().is_some().then_some("true")
                                on:click=move |_| send(Request::Share(port))
                            >
                                {move || if busy.get() == Some(Request::Share(port)) { "Sharing\u{2026}" } else { "Share" }}
                            </button>
                        }.into_any(),
                    }}
                    {is_shared.then(|| view! {
                        <button type="button" class="button" aria-label=format!("Stop sharing {label}") aria-disabled=move || busy.get().is_some().then_some("true") on:click=move |_| send(Request::Stop(port))>
                            "Stop sharing"
                        </button>
                    })}
                </div>
            </li>
        }
    };

    view! {
        <Show when=move || problem().is_some()>
            <p class="note" role="status">{problem}</p>
        </Show>
        <Show when=move || error.with(Option::is_some)>
            <div class="error-box" role="alert">
                <Icon glyph=Glyph::Alert />
                <span>{move || error.get()}<crate::host::OfflineLink /></span>
            </div>
        </Show>
        <ul class="preview-list" aria-label=format!("Web servers on {}", crate::host::current().name)>
            {move || sites().into_iter().map(row).collect_view()}
        </ul>
        {move || match listing.with(Option::is_none) {
            true if error.with(Option::is_none) => Some("Looking for web servers\u{2026}".to_owned()),
            false if is_empty() => Some(format!("No dev server of a project was found. Start one on {}, or enter its port.", crate::host::current().name)),
            _ => None,
        }.map(|text| view! { <p class="preview-note" role="status">{text}</p> })}
        <form class="preview-port" on:submit=move |event| {
            event.prevent_default();
            if let Some(port) = port().filter(|_| !is_local && problem().is_none()) {
                send(Request::Share(port));
            }
        }>
            <label for="preview-port">"Another port"</label>
            <input
                id="preview-port"
                type="text"
                inputmode="numeric"
                placeholder="3000"
                autocomplete="off"
                autocapitalize="off"
                spellcheck="false"
                prop:value=typed
                on:input=move |event| typed.set(event_target_value(&event))
            />
            {if is_local {
                view! {
                    <a class="button" class:is-off=move || port().is_none() aria-disabled=move || port().is_none().then_some("true")
                        href=move || port().map(|port| format!("http://localhost:{port}")) target="_blank" rel="noopener noreferrer"
                    >
                        "Open"
                    </a>
                }.into_any()
            } else {
                view! {
                    <button type="submit" class="button" disabled=move || port().is_none() || busy.get().is_some() || problem().is_some()>"Share"</button>
                }.into_any()
            }}
        </form>
        <p class="preview-note">
            {if is_local {
                format!("On {}, sites open at localhost. To see one on another device, open cockpit there and share it.", crate::host::current().this)
            } else {
                "A shared site gets an address in your tailnet. Only devices that open it from here get in, each with its own link. Sharing ends after 12 hours.".to_owned()
            }}
        </p>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports() {
        for text in [
            "3000",
            " 3000 ",
            "localhost:3000",
            ":3000",
            "http://localhost:3000/a?b=c:1",
        ] {
            assert_eq!(parse_port(text), Some(3000), "{text}");
        }
        for text in ["", "0", "localhost", "70000", "3000x", "http://a/3000"] {
            assert_eq!(parse_port(text), None, "{text}");
        }
    }
}
