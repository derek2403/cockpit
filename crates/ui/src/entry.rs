//! Rendering of a single chat entry.

use leptos::html;
use leptos::prelude::*;

use crate::attachments::SentImages;
use crate::blocks::ToolView;
use crate::copy::{Copier, CopyIcon};
use crate::dom::local_time;
use crate::format::{elapsed, plural};
use crate::markdown;
use crate::mention::with_mentions;
use crate::timeline::{Body, Entry, Prose};

#[component]
pub fn EntryView(entry: Entry, #[prop(optional)] primary: bool) -> impl IntoView {
    match &entry.body {
        Body::User {
            text,
            images,
            uploads,
            to,
        } => {
            let images = (*images > 0).then(|| {
                view! { <p class="attachment">{format!("{} attached", plural(*images, "image"))}</p> }
            });
            view! {
                <article id=primary.then(|| format!("message-{}", entry.key)) class="entry is-user" aria-label="You" title=entry.at_ms.map(local_time)>
                    {to.clone().map(|title| view! { <p class="sent-to">"To " {title}</p> })}
                    {(!text.is_empty()).then(|| view! { <div class="prompt">{with_mentions(text)}</div> })}
                    {(!uploads.is_empty()).then(|| view! { <SentImages ids=uploads.clone() /> })}
                    {images}
                    {(primary && to.is_none()).then(||view!{<crate::rewind::GoBack key=entry.key excerpt={text.chars().take(100).collect::<String>()} />})}
                </article>
            }
            .into_any()
        }
        Body::Assistant(prose) => {
            view! { <ProseView entry_key=primary.then_some(entry.key) prose=prose.clone() at_ms=entry.at_ms /> }
                .into_any()
        }
        Body::Tool(call) => view! { <ToolView call=call.clone() /> }.into_any(),
        Body::Notice(text) => {
            view! { <p class="entry notice"><span>{text.clone()}</span></p> }.into_any()
        }
        Body::Thought(duration) => {
            let duration = duration.clone();
            view! {
                <p class="entry is-step thought">
                    <i class="dot" aria-hidden="true"></i>
                    // Under a second is still a thought.
                    "Thought for " {move || elapsed(duration.get().max(1_000))}
                </p>
            }
            .into_any()
        }
        Body::Error(text) => view! {
            <div class="entry is-step is-error">
                <i class="dot" aria-hidden="true"></i>
                <div class="error-box"><span>{text.clone()}</span></div>
            </div>
        }
        .into_any(),
    }
}

/// Copies a reply as it was written, in Markdown. The style shows it below the last reply
/// of a turn, and on the others only under the mouse.
#[component]
fn CopyReply(text: ArcRwSignal<String>) -> impl IntoView {
    let copier = Copier::new();
    let label = move || match copier.result() {
        None => "Copy",
        Some(true) => "Copied",
        Some(false) => "Copy failed",
    };
    view! {
        <button type="button" class="reply-copy" title="Copy this reply" on:click=move |_| copier.copy(text.get_untracked())>
            <CopyIcon copier=copier />
            <span role="status">{label}</span>
        </button>
    }
}

/// Finished text renders once. Streaming text renders block by block: settled blocks
/// are appended and left alone, and only the last block is replaced.
#[component]
fn ProseView(entry_key: Option<u64>, prose: Prose, at_ms: Option<u64>) -> impl IntoView {
    let settled = NodeRef::<html::Div>::new();
    let tail = NodeRef::<html::Div>::new();
    let Prose { text, streaming } = prose;
    let (written, is_live) = (text.clone(), streaming.clone());
    let was_streaming = streaming.get_untracked();
    let initial = if was_streaming {
        String::new()
    } else {
        text.with_untracked(|t| markdown::reply_html(t))
    };

    if was_streaming {
        let offset = StoredValue::new(0usize);
        Effect::new(move || {
            let live = streaming.get();
            let (Some(settled), Some(tail)) = (settled.get(), tail.get()) else {
                return;
            };
            text.with(|text| {
                if !live {
                    // Once more as a whole, for references that cross blocks.
                    settled.set_inner_html(&markdown::reply_html(text));
                    tail.set_inner_html("");
                    return;
                }
                let rest = &text[offset.get_value()..];
                let cut = markdown::last_block_start(rest);
                if cut > 0 {
                    let _ = settled
                        .insert_adjacent_html("beforeend", &markdown::reply_html(&rest[..cut]));
                    offset.update_value(|offset| *offset += cut);
                }
                tail.set_inner_html(&markdown::reply_html(&rest[cut..]));
            });
        });
    }
    view! {
        <article id=entry_key.map(|key|format!("message-{key}")) class="entry is-step is-claude" aria-label="Reply" title=at_ms.map(local_time)>
            <i class="dot" aria-hidden="true"></i>
            <div class="markdown" node_ref=settled inner_html=initial></div>
            <div class="markdown" node_ref=tail data-arriving></div>
            <Show when=move || !is_live.get()>
                <CopyReply text=written.clone() />
                {entry_key.map(|key|view!{<crate::library::Fork key=key />})}
            </Show>
        </article>
    }
}
