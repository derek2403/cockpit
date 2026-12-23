//! Rendering of a single chat entry.

use leptos::html;
use leptos::prelude::*;

use crate::chat::Chat;
use crate::dom::local_time;
use crate::format::{plural, strip_ansi};
use crate::icons::{Glyph, Icon};
use crate::markdown;
use crate::state::use_deck;
use crate::timeline::{Body, Entry, Outcome, Prose, ToolCall, ToolStatus};
use crate::tools::{Detail, Hunk, Mark, detail, summarize};

const MAX_DIFF_LINES: usize = 400;

#[component]
pub fn EntryView(entry: Entry) -> impl IntoView {
    match &entry.body {
        Body::User { text, images } => {
            let images = (*images > 0).then(|| {
                view! { <p class="attachment">{format!("{} attached", plural(*images, "image"))}</p> }
            });
            view! {
                <article class="entry is-user" aria-label="You" title=entry.at_ms.map(local_time)>
                    <div class="prompt">{text.clone()}</div>
                    {images}
                </article>
            }
            .into_any()
        }
        Body::Assistant(prose) => {
            view! { <ProseView prose=prose.clone() at_ms=entry.at_ms /> }.into_any()
        }
        Body::Tool(call) => view! { <ToolView call=call.clone() /> }.into_any(),
        Body::Notice(text) => {
            view! { <p class="entry notice"><span>{text.clone()}</span></p> }.into_any()
        }
        Body::Error(text) => view! {
            <div class="entry error-box">
                <Icon glyph=Glyph::Alert />
                <span>{text.clone()}</span>
            </div>
        }
        .into_any(),
    }
}

/// Finished text renders once. Streaming text renders block by block: settled blocks
/// are appended and left alone, and only the last block is replaced.
#[component]
fn ProseView(prose: Prose, at_ms: Option<u64>) -> impl IntoView {
    let settled = NodeRef::<html::Div>::new();
    let tail = NodeRef::<html::Div>::new();
    let Prose { text, streaming } = prose;
    let was_streaming = streaming.get_untracked();
    let initial = if was_streaming {
        String::new()
    } else {
        text.with_untracked(|t| markdown::to_html(t))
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
                    settled.set_inner_html(&markdown::to_html(text));
                    tail.set_inner_html("");
                    return;
                }
                let rest = &text[offset.get_value()..];
                let cut = markdown::last_block_start(rest);
                if cut > 0 {
                    let _ =
                        settled.insert_adjacent_html("beforeend", &markdown::to_html(&rest[..cut]));
                    offset.update_value(|offset| *offset += cut);
                }
                tail.set_inner_html(&markdown::to_html(&rest[cut..]));
            });
        });
    }
    view! {
        <article class="entry is-claude" aria-label="Claude" title=at_ms.map(local_time)>
            <div class="markdown" node_ref=settled inner_html=initial></div>
            <div class="markdown" node_ref=tail></div>
        </article>
    }
}

#[component]
fn ToolView(call: ToolCall) -> impl IntoView {
    let deck = use_deck();
    let chat = expect_context::<Chat>();
    let root = move || {
        let folder = deck.route.with_untracked(|route| route.folder.clone());
        folder
            .and_then(|folder| deck.folder_path(&folder))
            .unwrap_or_default()
    };
    let summary = summarize(&call.name, &call.input, &untrack(root));
    let open = RwSignal::new(false);
    let ToolCall {
        name,
        input,
        status,
        steps,
    } = call;

    let state = {
        let status = status.clone();
        Memo::new(move |_| {
            status.with(|status| match status {
                ToolStatus::Running => ("is-running", "running", None),
                ToolStatus::Finished(outcome) if outcome.is_error => {
                    ("is-error", "failed", Some(Glyph::Cross))
                }
                ToolStatus::Finished(_) => ("is-ok", "done", Some(Glyph::Check)),
                ToolStatus::Unknown => ("is-unknown", "no result", Some(Glyph::Dash)),
            })
        })
    };
    let step_count = {
        let steps = steps.clone();
        move || steps.with(|steps| (!steps.is_empty()).then(|| plural(steps.len() as u32, "step")))
    };
    let truncated = {
        let status = status.clone();
        move || status.with(|s| matches!(s, ToolStatus::Finished(outcome) if outcome.truncated))
    };
    let body = move || {
        open.get().then(|| {
            let (status, steps, name) = (status.clone(), steps.clone(), name.clone());
            // "The file has been updated" adds nothing to the diff above it.
            let quiet = matches!(name.as_str(), "Edit" | "MultiEdit" | "Write");
            view! {
                <div class="tool-body">
                    {match detail(&name, &input) {
                        Detail::Code(code) => view! { <pre class="tool-input" tabindex="0">{code}</pre> }.into_any(),
                        Detail::Diff(hunks) => view! { <DiffView hunks=hunks /> }.into_any(),
                    }}
                    <ul class="steps">
                        {move || steps.get().into_iter().map(|step| {
                            let line = summarize(&step.name, &step.input, &untrack(root));
                            let class = match step.is_error {
                                None => "is-running",
                                Some(false) => "is-ok",
                                Some(true) => "is-error",
                            };
                            view! { <li class=class><b>{line.label}</b> " " {line.detail}</li> }
                        }).collect_view()}
                    </ul>
                    {move || match status.get() {
                        ToolStatus::Finished(outcome) if outcome.is_error || !quiet => {
                            view! { <OutcomeView outcome=&outcome /> }.into_any()
                        }
                        _ => ().into_any(),
                    }}
                </div>
            }
        })
    };

    view! {
        <details
            class=move || format!("entry tool {}", state.get().0)
            on:toggle=move |event| open.set(event_target::<web_sys::HtmlDetailsElement>(&event).open())
        >
            <summary on:click=move |_| chat.release_bottom()>
                <span class="tool-state">
                    {move || match state.get().2 {
                        Some(glyph) => view! { <Icon glyph=glyph /> }.into_any(),
                        None => view! { <i class="spinner"></i> }.into_any(),
                    }}
                </span>
                <span class="tool-name">{summary.label}</span>
                <span class="tool-detail" title=summary.detail.clone()>{summary.detail.clone()}</span>
                <span class="tool-meta">{step_count}</span>
                <Show when=truncated><span class="tool-meta">"truncated"</span></Show>
                <span class="visually-hidden">{move || state.get().1}</span>
                <span class="tool-chevron"><Icon glyph=Glyph::Chevron /></span>
            </summary>
            {body}
        </details>
    }
}

#[component]
fn OutcomeView<'a>(outcome: &'a Outcome) -> impl IntoView + use<> {
    let content = strip_ansi(&outcome.content);
    let text = if content.trim().is_empty() {
        "(no output)".to_owned()
    } else {
        content
    };
    view! {
        <pre class="tool-output" class:is-error=outcome.is_error tabindex="0">{text}</pre>
        {outcome.truncated.then(|| view! {
            <p class="truncated">"Output shortened. The full text is in the transcript on the Mac."</p>
        })}
    }
}

#[component]
fn DiffView(hunks: Vec<Hunk>) -> impl IntoView {
    let hunks = hunks.into_iter().map(|hunk| {
        let hidden = hunk.len().saturating_sub(MAX_DIFF_LINES);
        let lines = hunk.into_iter().take(MAX_DIFF_LINES).map(|(mark, line)| {
            let (class, sign) = match mark {
                Mark::Same => ("line", " "),
                Mark::Removed => ("line is-removed", "-"),
                Mark::Added => ("line is-added", "+"),
            };
            view! { <span class=class><i>{sign}</i>{line}"\n"</span> }
        });
        view! {
            <pre class="diff" tabindex="0"><code>{lines.collect_view()}</code></pre>
            {(hidden > 0).then(|| view! {
                <p class="truncated">{format!("{} not shown", plural(hidden as u32, "more line"))}</p>
            })}
        }
    });
    hunks.collect_view()
}
