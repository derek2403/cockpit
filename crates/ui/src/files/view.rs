//! One file on screen.

use leptos::html;
use leptos::prelude::*;
use protocol::{FileContent, FileEntry, FilePreview, TicketRequest};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlMediaElement;

use super::{ErrorLine, join, use_files};
use crate::api;
use crate::blocks::file_language;
use crate::chat::on_copy_click;
use crate::copy::{Copier, CopyIcon};
use crate::dom::{local_time, page_origin, sleep};
use crate::format;
use crate::highlight;
use crate::icons::{Glyph, Icon};
use crate::markdown;

/// Well within the life of a ticket.
const RENEW_MS: u32 = 4 * 60_000;

#[component]
pub fn FileView(folder: String, entry: FileEntry) -> impl IntoView {
    let files = use_files();
    let path = StoredValue::new(join(&folder, &entry.name));
    let language = StoredValue::new(file_language(&entry.name));
    let name = StoredValue::new(entry.name);
    let preview = RwSignal::new(None::<FilePreview>);
    let failed = RwSignal::new(false);
    let back = NodeRef::<html::Button>::new();
    let copier = Copier::new();
    Effect::new(move || {
        if let Some(back) = back.get() {
            let _ = back.focus();
        }
    });
    files.error.set(None);
    spawn_local(async move {
        let Some(settings) = files.cockpit.settings.try_get_value() else {
            return;
        };
        let Some(wanted) = path.try_get_value() else {
            return;
        };
        let found = api::file_preview(&settings, &wanted).await;
        if preview.is_disposed() {
            return;
        }
        match found {
            Ok(found) => preview.set(Some(found)),
            Err(failure) => {
                failed.set(true);
                files.failed(&failure);
            }
        }
    });
    let details = move || {
        preview.with(|preview| {
            let preview = preview.as_ref()?;
            let changed = local_time(preview.modified_ms);
            Some(format!("{} \u{b7} {changed}", format::size(preview.size)))
        })
    };
    let nothing = move |why: &'static str| {
        view! {
            <div class="file-nothing">
                <Icon glyph=Glyph::File />
                <p>{why}</p>
                <button type="button" class="button is-primary" on:click=move |_| files.download(path.get_value())>"Download"</button>
            </div>
        }
        .into_any()
    };
    let broken = RwSignal::new(false);
    let content = move || {
        let content = preview.with(|preview| Some(preview.as_ref()?.content.clone()));
        let Some(content) = content else {
            let text = if failed.get() { "" } else { "Loading\u{2026}" };
            return view! { <p class="files-note" role="status">{text}</p> }.into_any();
        };
        if broken.get() {
            return nothing("This browser cannot show it.");
        }
        match content {
            FileContent::Text { text, cut } => {
                let language = language.get_value();
                let is_markdown = matches!(language.as_str(), "md" | "markdown");
                let shown = if is_markdown {
                    let html = markdown::to_html(&text);
                    view! { <div class="markdown file-page" on:click=on_copy_click inner_html=html></div> }
                        .into_any()
                } else {
                    let html = highlight::to_html(&language, &text);
                    view! { <pre class="file-text"><code inner_html=html></code></pre> }.into_any()
                };
                view! {
                    {cut.then(|| view! { <p class="file-cut">"This is only the beginning. Download the file to see all of it."</p> })}
                    {text.is_empty().then(|| view! { <p class="files-note">"The file is empty."</p> })}
                    {shown}
                }
                .into_any()
            }
            FileContent::Other => nothing("There is no preview for this kind of file."),
            kind => view! { <Media path=path.get_value() name=name.get_value() kind=kind broken=broken /> }
                .into_any(),
        }
    };
    view! {
        <div class="file-view" role="region" aria-label=name.get_value()>
            <div class="files-head">
                <button type="button" class="icon-button file-back" node_ref=back aria-label="Back to the folder" title="Back (Esc)" on:click=move |_| files.close_file()>
                    <Icon glyph=Glyph::Chevron />
                </button>
                <div class="file-title">
                    <h2>{name.get_value()}</h2>
                    <p>{details}</p>
                </div>
                <button type="button" class="icon-button" aria-label="Copy the path" title="Copy path" on:click=move |_| copier.copy(path.get_value())>
                    <CopyIcon copier=copier />
                    <span class="visually-hidden" role="status">
                        {move || copier.result().map(|done| if done { "Copied" } else { "Copy failed" })}
                    </span>
                </button>
                <button type="button" class="icon-button" aria-label="Download" title="Download" on:click=move |_| files.download(path.get_value())>
                    <Icon glyph=Glyph::Download />
                </button>
                <button type="button" class="icon-button" aria-label="Close the files" title="Close the files" on:click=move |_| files.close()>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            {move || files.error.get().map(|error| view! { <ErrorLine error=error /> })}
            <div class="file-body" tabindex="0" role="region" aria-label="Content">{content}</div>
        </div>
    }
}

/// A picture, video or sound. Its ticket is renewed while it is on screen; after a longer
/// sleep of the device it gets a new one, and playing goes on where it was.
#[component]
fn Media(
    path: String,
    name: String,
    kind: FileContent,
    /// Set if the browser cannot show it.
    broken: RwSignal<bool>,
) -> impl IntoView {
    let files = use_files();
    let path = StoredValue::new(path);
    let ticket = StoredValue::new(None::<String>);
    let source = RwSignal::new(None::<String>);
    // Whether it has worked with the address that it has.
    let worked = StoredValue::new(false);
    let resume = StoredValue::new(None::<(f64, bool)>);
    let renew = move |only_keep: bool| async move {
        let Some(settings) = files.cockpit.settings.try_get_value() else {
            return;
        };
        let (Some(path), Some(renew)) = (path.try_get_value(), ticket.try_get_value()) else {
            return;
        };
        let wanted = TicketRequest {
            path,
            download: false,
            renew,
        };
        match api::file_ticket(&settings, &wanted).await {
            Ok(new) if !source.is_disposed() => {
                if only_keep && wanted.renew.as_ref() != Some(&new.url) {
                    // Too late; `error` tells when it matters.
                    return;
                }
                let url = format!("{}{}", settings.origin(&page_origin()), new.url);
                ticket.set_value(Some(new.url));
                if !only_keep {
                    source.set(Some(url));
                }
            }
            Ok(_) => {}
            Err(failure) if !only_keep => files.failed(&failure),
            Err(_) => {}
        }
    };
    spawn_local(async move {
        renew(false).await;
        loop {
            sleep(RENEW_MS).await;
            if source.is_disposed() {
                return;
            }
            renew(true).await;
        }
    });
    let on_error = move |event: web_sys::ErrorEvent| {
        if !worked.get_value() {
            broken.set(true);
            return;
        }
        worked.set_value(false);
        let player = event.target().and_then(|t| t.dyn_into().ok());
        if let Some(player) = player.map(|p: HtmlMediaElement| (p.current_time(), !p.paused())) {
            resume.set_value(Some(player));
        }
        // A different address, or the element would not try again.
        ticket.set_value(None);
        spawn_local(renew(false));
    };
    let on_loaded = move |event: web_sys::Event| {
        worked.set_value(true);
        let player = event.target().and_then(|t| t.dyn_into().ok());
        let before = resume.try_update_value(Option::take).flatten();
        if let (Some(player), Some((time, playing))) = (player, before) {
            let player: HtmlMediaElement = player;
            player.set_current_time(time);
            if playing {
                let _ = player.play();
            }
        }
    };
    move || {
        let url = source.get()?;
        let name = name.clone();
        // With `crossorigin`, as the daemon may have another address than the page.
        Some(match kind {
            FileContent::Image => view! {
                <img class="file-media" src=url alt=name crossorigin="anonymous" on:error=on_error on:load=on_loaded />
            }
            .into_any(),
            FileContent::Audio => view! {
                <audio class="file-sound" src=url controls preload="metadata" crossorigin="anonymous" aria-label=name on:error=on_error on:loadedmetadata=on_loaded></audio>
            }
            .into_any(),
            _ => view! {
                <video class="file-media" src=url controls playsinline preload="metadata" crossorigin="anonymous" aria-label=name on:error=on_error on:loadedmetadata=on_loaded></video>
            }
            .into_any(),
        })
    }
}
