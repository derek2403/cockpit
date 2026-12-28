//! One file on screen.

use leptos::html;
use leptos::prelude::*;
use protocol::{FileContent, FilePreview, TicketRequest, is_page};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlMediaElement;

use super::edit::{DraftNote, EditButton, EditState, EditTools, Editing, Editor, show_line};
use super::items::name_of;
use super::pdf::Pdf;
use super::table::{Csv, Workbook};
use super::{ErrorLine, Files, use_files};
use crate::api;
use crate::chat::on_copy_click;
use crate::copy::{Copier, CopyIcon};
use crate::dom::{local_time, page_origin, sleep};
use crate::filetypes::TypeIcon;
use crate::format;
use crate::highlight;
use crate::icons::{Glyph, Icon};
use crate::markdown;

/// Well within the life of a ticket.
const RENEW_MS: u32 = 4 * 60_000;

/// Files that are text, but say more as something else.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Html,
    Markdown,
    Table,
}

impl Kind {
    fn of(name: &str) -> Option<Self> {
        let ending = name.rsplit_once('.')?.1.to_ascii_lowercase();
        Some(match ending.as_str() {
            _ if is_page(name) => Self::Html,
            "md" | "markdown" => Self::Markdown,
            "csv" | "tsv" => Self::Table,
            _ => return None,
        })
    }

    fn label(self) -> &'static str {
        match self {
            Self::Table => "Table",
            _ => "Page",
        }
    }
}

/// `alone` if there is no Finder behind it.
#[component]
pub fn FileView(path: String, alone: bool) -> impl IntoView {
    let files = use_files();
    let name = name_of(&path).to_owned();
    let facts = RwSignal::new(None::<String>);
    let body = NodeRef::<html::Div>::new();
    let copier = Copier::new();
    let shown = path.clone();
    // As in an editor, where the file is in the project.
    let place = alone.then(|| untrack(|| files.project())).flatten();
    let place = place.and_then(|root| {
        let (folder, _) = path.strip_prefix(&format!("{root}/"))?.rsplit_once('/')?;
        Some(format!("{} \u{b7} ", folder.replace('/', " \u{203a} ")))
    });
    let line = alone.then(|| files.line.get_value()).flatten();
    // A line is only to be found in the source.
    let kind = Kind::of(&name);
    let page = kind.map(|_| RwSignal::new(line.is_none()));
    // Of an empty or an odd file there is no other view.
    let is_text = RwSignal::new(false);
    let has_lines = move || !page.is_some_and(|page| page.get());
    let editing = Editing::new(files, path.clone());
    let path = StoredValue::new(path);
    // The space bar then closes it, and the arrows scroll.
    Effect::new(move || {
        if let Some(body) = body.get() {
            let _ = body.focus();
        }
    });
    files.error.set(None);
    let close = move |_| {
        if alone {
            files.close_alone();
        } else {
            files.close_file();
        }
    };
    view! {
        <div class="file-view" class:is-alone=alone class:is-editing=editing.on role="region" aria-label=name.clone()>
            <div class="file-head">
                <button type="button" class="icon-button" aria-label="Close the file" title="Close (Esc)" on:click=close>
                    <Icon glyph=Glyph::Close />
                </button>
                {alone.then(|| view! { <TypeIcon name=name.clone() is_folder=false /> })}
                <div class="file-title">
                    <h2>{name.clone()}</h2>
                    <p>{place}{move || if editing.on.get() { view! { <EditState editing=editing /> }.into_any() } else { facts.get().into_any() }}</p>
                </div>
                {move || editing.on.get().then(|| view! { <EditTools editing=editing /> })}
                <EditButton editing=editing body=body line=line />
                // It is about lines of text.
                {move || has_lines().then(|| view! { <crate::theme::WrapCode /> })}
                {move || page.zip(kind).filter(|_| is_text.get()).map(|(page, kind)| view! { <PageSwitch page=page label=kind.label() /> })}
                <button type="button" class="icon-button" aria-label="Copy the path" title="Copy path" on:click=move |_| copier.copy(path.get_value())>
                    <CopyIcon copier=copier />
                    <span class="visually-hidden" role="status">
                        {move || copier.result().map(|done| if done { "Copied" } else { "Copy failed" })}
                    </span>
                </button>
                <button type="button" class="icon-button" aria-label="Download" title="Download" on:click=move |_| files.download(vec![path.get_value()])>
                    <Icon glyph=Glyph::Download />
                </button>
            </div>
            {move || files.error.get().map(|error| view! { <ErrorLine error=error /> })}
            <DraftNote editing=editing />
            {move || if editing.on.get() {
                view! { <Editor editing=editing /> }.into_any()
            } else {
                let top = editing.place();
                view! {
                    <div class="file-body" node_ref=body tabindex="0" role="region" aria-label="Content">
                        <Content path=shown.clone() facts=facts wait=0 line=line.filter(|_| top.is_none()) top=top page=page is_text=is_text can_edit=editing.possible />
                    </div>
                }.into_any()
            }}
        </div>
    }
}

/// An HTML file is a page to look at, and text.
#[component]
fn PageSwitch(page: RwSignal<bool>, label: &'static str) -> impl IntoView {
    let choice = move |as_page: bool, label: &'static str| {
        view! {
            <button type="button" aria-pressed=move || (page.get() == as_page).to_string() on:click=move |_| page.set(as_page)>{label}</button>
        }
    };
    view! {
        <div class="file-switch" role="group" aria-label="Show as">
            {choice(true, label)}
            {choice(false, "Source")}
        </div>
    }
}

/// What is in a file. It is asked for after `wait`, if it is still on screen by then.
#[component]
pub fn Content(
    path: String,
    facts: RwSignal<Option<String>>,
    wait: u32,
    #[prop(default=None)] line: Option<usize>,
    /// Whether to show it as what it stands for. Without it, HTML is always text.
    #[prop(default=None)]
    page: Option<RwSignal<bool>>,
    /// Set if there is text in it.
    #[prop(default=RwSignal::new(false))]
    is_text: RwSignal<bool>,
    /// The first line to show.
    #[prop(default=None)]
    top: Option<usize>,
    /// Set if it is text, even without a letter in it.
    #[prop(default=RwSignal::new(false))]
    can_edit: RwSignal<bool>,
) -> impl IntoView {
    let files = use_files();
    let name = StoredValue::new(name_of(&path).to_owned());
    let kind = Kind::of(name_of(&path));
    let language = StoredValue::new(highlight::file_language(name_of(&path)));
    let path = StoredValue::new(path);
    let preview = RwSignal::new(None::<FilePreview>);
    let failed = RwSignal::new(false);
    spawn_local(async move {
        if wait > 0 {
            sleep(wait).await;
        }
        let Some(wanted) = path.try_get_value() else {
            return;
        };
        let Some(settings) = files.cockpit.settings.try_get_value() else {
            return;
        };
        let found = api::file_preview(&settings, &wanted).await;
        if preview.is_disposed() {
            return;
        }
        match found {
            Ok(found) => {
                let changed = local_time(found.modified_ms);
                facts.try_set(Some(format!(
                    "{} \u{b7} {changed}",
                    format::size(found.size)
                )));
                let has_text =
                    matches!(&found.content, FileContent::Text { text, .. } if !text.is_empty());
                is_text.try_set(has_text);
                can_edit.try_set(matches!(&found.content, FileContent::Text { .. }));
                preview.set(Some(found));
            }
            Err(failure) => {
                failed.set(true);
                files.failed(&failure);
            }
        }
    });
    let nothing = move |why: &'static str| {
        view! {
            <div class="file-nothing">
                <Icon glyph=Glyph::File />
                <p>{why}</p>
                <button type="button" class="button is-primary" on:click=move |_| files.download(vec![path.get_value()])>"Download"</button>
            </div>
        }
        .into_any()
    };
    let broken = RwSignal::new(false);
    let broken_pdf = RwSignal::new(None);
    move || {
        let content = preview.with(|preview| Some(preview.as_ref()?.content.clone()));
        let Some(content) = content else {
            let text = if failed.get() { "" } else { "Loading\u{2026}" };
            return view! { <p class="files-note" role="status">{text}</p> }.into_any();
        };
        if broken.get() {
            return nothing("This browser cannot show it.");
        }
        if let Some(why) = broken_pdf.get() {
            return nothing(why);
        }
        let kind = kind.filter(|kind| page.map_or(*kind != Kind::Html, |page| page.get()));
        match content {
            FileContent::Text { text, .. } if !text.is_empty() && kind == Some(Kind::Html) => {
                view! { <Page path=path.get_value() name=name.get_value() page=page /> }.into_any()
            }
            FileContent::Text { text, cut } if !text.is_empty() && kind == Some(Kind::Table) => {
                view! { <Csv text=text cut=cut /> }.into_any()
            }
            FileContent::Sheets { sheets } => view! { <Workbook sheets=sheets /> }.into_any(),
            FileContent::Pdf => view! { <Pdf path=path.get_value() broken=broken_pdf /> }.into_any(),
            FileContent::Text { text, cut } => {
                let language = language.get_value();
                let shown = if kind == Some(Kind::Markdown) {
                    view! { <Markdown path=path.get_value() text=text.clone() /> }.into_any()
                } else if let Some(line)=line {
                    let start=text.split_inclusive('\n').take(line.saturating_sub(1)).map(str::len).sum::<usize>();
                    let end=start+text[start..].find('\n').unwrap_or(text.len()-start);
                    let before=highlight::file_to_html(&language,&text[..start]);
                    let after=highlight::file_to_html(&language,&text[end..]);
                    let current=text[start..end].to_owned();
                    request_animation_frame(move || {
                        if !preview.is_disposed() && let Ok(Some(mark))=document().query_selector(".file-view.is-alone mark.file-line"){
                            let options=web_sys::ScrollIntoViewOptions::new();
                            options.set_block(web_sys::ScrollLogicalPosition::Center);
                            mark.scroll_into_view_with_scroll_into_view_options(&options);
                        }
                    });
                    view! {<pre class="file-text"><code><span inner_html=before></span><mark class="file-line">{current}</mark><span inner_html=after></span></code></pre>}.into_any()
                } else {
                    let html = highlight::numbered(&language, &text);
                    let digits=text.lines().count().to_string().len();
                    let code = NodeRef::<html::Pre>::new();
                    if let Some(top) = top {
                        show_line(code, top);
                    }
                    view! {
                        <pre node_ref=code class="file-code file-text" style:--digits=digits.to_string()><code inner_html=html></code></pre>
                    }
                    .into_any()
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
    }
}

/// The address of a picture in a Markdown file, or `None` if it cannot be shown.
async fn picture_url(files: Files, path: String) -> Option<String> {
    let settings = files.cockpit.settings.try_get_value()?;
    if path.to_ascii_lowercase().ends_with(".svg") {
        // Never sent as what it is. In a picture nothing of it can run.
        let found = api::file_preview(&settings, &path).await.ok()?;
        let FileContent::Text { text, cut: false } = found.content else {
            return None;
        };
        let text = js_sys::encode_uri_component(&text);
        return Some(format!("data:image/svg+xml;charset=utf-8,{text}"));
    }
    let wanted = TicketRequest {
        path,
        ..TicketRequest::default()
    };
    let ticket = api::file_ticket(&settings, &wanted).await.ok()?;
    Some(format!("{}{}", settings.origin(&page_origin()), ticket.url))
}

/// A Markdown file, with the pictures beside it. What it links to there opens with a tap.
#[component]
fn Markdown(path: String, text: String) -> impl IntoView {
    let files = use_files();
    let host = NodeRef::<html::Div>::new();
    let html = markdown::file_html(&text);
    let path = StoredValue::new(path);
    Effect::new(move || {
        let Some(host) = host.get() else { return };
        let Ok(pictures) = host.query_selector_all("img[data-picture]") else {
            return;
        };
        for picture in (0..pictures.length()).filter_map(|at| pictures.get(at)) {
            let Ok(picture) = picture.dyn_into::<web_sys::HtmlImageElement>() else {
                continue;
            };
            let name = picture.get_attribute("data-picture").unwrap_or_default();
            let wanted = path.with_value(|path| markdown::beside(path, &name));
            spawn_local(async move {
                if let Some(url) = picture_url(files, wanted).await {
                    // As the daemon may have another address than the page.
                    picture.set_cross_origin(Some("anonymous"));
                    picture.set_src(&url);
                } else {
                    let note = format!("[{name} is not there]");
                    let _ = picture.replace_with_with_str_1(&note);
                }
            });
        }
    });
    let click = move |event: web_sys::MouseEvent| {
        let target = event
            .target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok());
        let button = target.and_then(|t| t.closest("button[data-file]").ok().flatten());
        if let Some(name) = button.and_then(|b| b.get_attribute("data-file")) {
            files.open_alone(path.with_value(|path| markdown::beside(path, &name)));
        } else {
            on_copy_click(event);
        }
    };
    view! { <div class="markdown file-page" node_ref=host on:click=click inner_html=html></div> }
}

/// An HTML file in a frame. The daemon sends it with a policy that keeps it apart from the app;
/// the attribute says the same once more. Its ticket is used once, so nothing renews it.
#[component]
fn Page(
    path: String,
    name: String,
    /// Turned off if the daemon cannot send pages.
    page: Option<RwSignal<bool>>,
) -> impl IntoView {
    let files = use_files();
    let source = RwSignal::new(None::<String>);
    spawn_local(async move {
        let Some(settings) = files.cockpit.settings.try_get_value() else {
            return;
        };
        let wanted = TicketRequest {
            path,
            page: true,
            ..TicketRequest::default()
        };
        let ticket = api::file_ticket(&settings, &wanted).await;
        if source.is_disposed() {
            return;
        }
        match ticket {
            Ok(ticket) if ticket.page => {
                source.set(Some(format!(
                    "{}{}",
                    settings.origin(&page_origin()),
                    ticket.url
                )));
            }
            other => {
                match other {
                    Ok(_) => files.error.set(Some(format!(
                        "cockpit on {} is too old to show pages. Update it there.",
                        crate::host::current().name
                    ))),
                    Err(failure) => files.failed(&failure),
                }
                if let Some(page) = page {
                    page.set(false);
                }
            }
        }
    });
    move || {
        let url = source.get()?;
        Some(view! {
            <iframe
                class="page-frame"
                sandbox="allow-scripts allow-forms allow-popups allow-popups-to-escape-sandbox"
                referrerpolicy="no-referrer"
                title=name.clone()
                src=url
            ></iframe>
        })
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
            page: false,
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
