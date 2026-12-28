//! A PDF file. `assets/viewer.js` draws it, as Safari shows only the first page in a frame.

use leptos::html;
use leptos::prelude::*;
use protocol::TicketRequest;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;

use super::use_files;
use crate::api;
use crate::dom::{idle, load_script, page_origin, sleep};
use crate::icons::{Glyph, Icon};

#[wasm_bindgen]
extern "C" {
    type Pages;
    #[wasm_bindgen(js_namespace = cockpitViewer, js_name = pdf, catch)]
    fn open_pdf(
        host: &HtmlElement,
        scroller: &HtmlElement,
        url: &str,
        say: &Closure<dyn FnMut(String, String)>,
    ) -> Result<Pages, JsValue>;
    #[wasm_bindgen(method)]
    fn zoom(this: &Pages, factor: f64);
    #[wasm_bindgen(method)]
    fn close(this: &Pages);
}

const PRELOAD_AFTER_MS: u32 = 1_000;
const STEP: f64 = 1.25;

async fn load() -> Result<(), ()> {
    load_script("viewer.js", "cockpitViewer").await
}

/// It also watches for diagrams, so it is there from the start. The libraries are not.
pub async fn preload_viewer() {
    sleep(PRELOAD_AFTER_MS).await;
    idle().await;
    let _ = load().await;
}

struct Open {
    pages: Pages,
    _say: Closure<dyn FnMut(String, String)>,
}

#[component]
pub fn Pdf(
    path: String,
    /// Says why it cannot be shown.
    broken: RwSignal<Option<&'static str>>,
) -> impl IntoView {
    let files = use_files();
    let host = NodeRef::<html::Div>::new();
    let scroller = NodeRef::<html::Div>::new();
    let place = RwSignal::new(String::new());
    let open = StoredValue::new_local(None::<Open>);
    on_cleanup(move || {
        if let Some(Some(open)) = open.try_update_value(Option::take) {
            open.pages.close();
        }
    });
    spawn_local(async move {
        let Some(settings) = files.cockpit.settings.try_get_value() else {
            return;
        };
        let wanted = TicketRequest {
            path,
            ..TicketRequest::default()
        };
        let ticket = api::file_ticket(&settings, &wanted).await;
        let is_loaded = load().await.is_ok();
        let ticket = match ticket {
            Ok(ticket) => ticket,
            Err(failure) => {
                if !broken.is_disposed() {
                    files.failed(&failure);
                }
                return;
            }
        };
        let (Some(Some(host)), Some(Some(scroller))) =
            (host.try_get_untracked(), scroller.try_get_untracked())
        else {
            return;
        };
        let url = format!("{}{}", settings.origin(&page_origin()), ticket.url);
        let say = Closure::new(move |word: String, detail: String| match word.as_str() {
            "page" => {
                place.try_set(detail);
            }
            _ => {
                broken.try_set(Some(match detail.as_str() {
                    "password" => "This PDF is protected by a password.",
                    _ => "This PDF cannot be shown.",
                }));
            }
        });
        let pages = is_loaded.then(|| open_pdf(&host, &scroller, &url, &say));
        match pages {
            Some(Ok(pages)) => {
                open.try_set_value(Some(Open { pages, _say: say }));
            }
            _ => {
                broken.try_set(Some("This PDF cannot be shown."));
            }
        }
    });
    let zoom = move |factor: f64| {
        open.with_value(|open| {
            if let Some(open) = open {
                open.pages.zoom(factor);
            }
        });
    };
    view! {
        <div class="pdf">
            <div class="pdf-scroll" node_ref=scroller tabindex="0" role="region" aria-label="Pages">
                <div class="pdf-pages" node_ref=host>
                    <p class="files-note" role="status">"Loading\u{2026}"</p>
                </div>
            </div>
            <div class="pdf-bar" hidden=move || place.with(String::is_empty)>
                <button type="button" class="icon-button" aria-label="Smaller" title="Smaller" on:click=move |_| zoom(1.0 / STEP)><Icon glyph=Glyph::Minus /></button>
                <button type="button" class="pdf-place" title="Fit the width" on:click=move |_| zoom(0.0)>{place}</button>
                <button type="button" class="icon-button" aria-label="Larger" title="Larger" on:click=move |_| zoom(STEP)><Icon glyph=Glyph::Plus /></button>
            </div>
        </div>
    }
}
