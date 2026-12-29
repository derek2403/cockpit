//! Export the complete saved conversation, including pages the chat never loaded.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{Blob, BlobPropertyBag, HtmlAnchorElement, Url};

use crate::api;
use crate::chat::{Chat, Phase};
use crate::dom::{copy_later, copy_text, sleep};
use crate::icons::{Glyph, Icon};
use crate::state::use_cockpit;

fn download(markdown: &str, session: &str) -> Option<()> {
    let options = BlobPropertyBag::new();
    options.set_type("text/markdown;charset=utf-8");
    let parts = js_sys::Array::of1(&markdown.into());
    let blob = Blob::new_with_str_sequence_and_options(&parts, &options).ok()?;
    save_blob(&blob, &format!("chat-{session}.md"))
}

pub(crate) fn save_blob(blob: &Blob, name: &str) -> Option<()> {
    let link = document()
        .create_element("a")
        .ok()?
        .dyn_into::<HtmlAnchorElement>()
        .ok()?;
    let body = document().body()?;
    let url = Url::create_object_url_with_blob(blob).ok()?;
    // Give the browser time to start the download before releasing the file.
    link.set_href(&url);
    spawn_local(async move {
        sleep(60_000).await;
        let _ = Url::revoke_object_url(&url);
    });
    link.set_download(name);
    body.append_child(&link).ok()?;
    link.click();
    link.remove();
    Some(())
}

#[component]
pub fn Export(chat: Chat) -> impl IntoView {
    let cockpit = use_cockpit();
    let commands = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let note = RwSignal::new(String::new());
    let ready = RwSignal::new(None::<String>);
    let toggle = move |_| {
        commands.update(|yes| *yes = !*yes);
        ready.set(None);
        note.set(String::new());
    };
    let done = move |message: String| {
        busy.try_set(false);
        note.try_set(message);
    };
    let copied = move |ok| done(if ok { "Copied" } else { "Copy failed" }.into());
    let start = move |save: bool| {
        let route = cockpit.route.get_untracked();
        let (Some(folder), Some(id)) = (route.folder, route.session) else {
            return;
        };
        if busy.get_untracked() || !chat.is_session(&id) {
            return;
        }
        busy.set(true);
        if !save && let Some(text) = ready.try_update(Option::take).flatten() {
            copy_text(text, copied);
            return;
        }
        ready.set(None);
        note.set("Preparing the chat…".into());
        let settings = cockpit.settings.get_value();
        let include = commands.get_untracked();
        let fetch = async move {
            api::chat_markdown(&settings, &folder, &id, include)
                .await
                .inspect_err(|failure| cockpit.check(failure))
                .map(|text| (text, id))
        };
        if save {
            spawn_local(async move {
                done(match fetch.await {
                    Ok((text, id)) => if download(&text, &id).is_some() {
                        "Download started"
                    } else {
                        "Download failed"
                    }
                    .into(),
                    Err(failure) => failure.message(),
                });
            });
        } else {
            copy_later(
                async move { fetch.await.map(|(text, _)| text) },
                move |result| match result {
                    Err(failure) => done(failure.message()),
                    Ok(None) => copied(true),
                    Ok(Some(text)) => {
                        ready.try_set(Some(text));
                        done("Tap Copy chat again to finish copying.".into());
                    }
                },
            );
        }
    };
    let saved = move || {
        chat.phase.try_get() == Some(Phase::Ready)
            && chat.entries.try_with(|entries| !entries.is_empty()) == Some(true)
    };
    view! {
        <Show when=saved>
            <div class="chat-export">
                <button type="button" class="switch-row" role="switch" aria-checked=move || commands.get().to_string() disabled=busy on:click=toggle>
                    <span class="switch-text">"With commands and output"</span>
                    <i class="switch" aria-hidden="true"></i>
                </button>
                <button type="button" class="button" disabled=busy on:click=move |_| start(false)>
                    <Icon glyph=Glyph::Copy />"Copy chat"
                </button>
                <button type="button" class="button" disabled=busy on:click=move |_| start(true)>
                    <Icon glyph=Glyph::Download />"Save as Markdown"
                </button>
                <Show when=move || note.with(|s| !s.is_empty())>
                    <p class="group-note" role="status">{note}</p>
                </Show>
            </div>
        </Show>
    }
}
