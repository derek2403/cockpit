//! Files and images in prompts: attaching, preparing and uploading them, and showing sent ones.
//!
//! The attachments of each chat live outside the components, so that uploads go on while
//! another chat is open. Finished ones are also kept in `localStorage`, next to the text
//! of the draft. The page may only show images from its own origin and `data:` URLs, and
//! the daemon wants a header, so every picture is fetched and drawn from a `data:` URL.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use js_sys::{Array, Function, Promise, Reflect, Uint8Array};
use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{ApiError, ImageKind, MAX_PROMPT_IMAGES, MAX_UPLOAD_BYTES, Upload};
use send_wrapper::SendWrapper;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{
    Blob, CanvasRenderingContext2d, DataTransfer, File, FileList, FileReader, Headers,
    HtmlCanvasElement, HtmlElement, HtmlImageElement, ProgressEvent, RequestInit, Response,
    XmlHttpRequest,
};

use crate::api::{self, Failure};
use crate::composer::drafts;
use crate::dom::{listen, media, page_origin, storage};
use crate::route;
use crate::settings::Settings;
use crate::state::{Cockpit, use_cockpit};

/// More pixels than this only cost time: Claude gets to see smaller pictures anyway.
const MAX_SIDE: u32 = 2000;
/// Twice the size on screen.
const THUMBNAIL_SIDE: u32 = 192;
/// Photos saved as PNG get larger than this and become JPEG instead.
const MAX_PNG_BYTES: f64 = (4 << 20) as f64;
const JPEG_QUALITY: f64 = 0.9;
/// Reading more could make a tablet discard the page.
const MAX_SOURCE_BYTES: f64 = (60 << 20) as f64;
const UPLOAD_TIMEOUT_MS: u32 = 180_000;
const MAX_CACHED_THUMBNAILS: usize = 300;

// ---------------------------------------------------------------- pure logic

/// What identifies a prompt while it waits for confirmation.
pub fn signature(text: &str, images: &[String]) -> String {
    if images.is_empty() {
        text.to_owned()
    } else {
        format!("{}\n{}", text.trim(), images.join("\n"))
    }
}

/// Whether a clipboard that has pictures and maybe text is about the pictures. Office
/// programs add a picture of the copied text; browsers and the Finder add the address or
/// the name of a copied picture.
fn is_about_images(text: &str, html: &str) -> bool {
    let lines = || text.lines().map(str::trim).filter(|line| !line.is_empty());
    let names_images = lines().all(has_image_extension);
    let is_address = lines().count() == 1
        && lines().all(|line| {
            !line.contains(char::is_whitespace)
                && ["https://", "http://", "file://", "data:image/", "blob:"]
                    .iter()
                    .any(|scheme| line.starts_with(scheme))
        });
    let html_shows_image = html.to_ascii_lowercase().contains("<img");
    names_images || (html_shows_image && !html_has_text(html)) || (is_address && html.is_empty())
}

fn has_image_extension(name: &str) -> bool {
    let known = [
        "png", "jpg", "jpeg", "gif", "webp", "heic", "heif", "tif", "tiff", "bmp", "avif", "svg",
    ];
    name.rsplit_once('.')
        .is_some_and(|(_, extension)| known.contains(&extension.to_ascii_lowercase().as_str()))
}

/// Whether anything but tags, comments, styles and blanks is in there.
fn html_has_text(html: &str) -> bool {
    // ASCII lowering keeps all offsets.
    let mut rest = html.to_ascii_lowercase();
    for (open, close) in [
        ("<!--", "-->"),
        ("<style", "</style>"),
        ("<script", "</script>"),
        ("<title", "</title>"),
    ] {
        while let Some(at) = rest.find(open) {
            let end = rest[at..].find(close).map(|i| at + i + close.len());
            rest.replace_range(at..end.unwrap_or(rest.len()), "");
        }
    }
    // Inside a tag, and inside which kind of quotes there.
    let (mut in_tag, mut quote) = (false, None);
    let mut text = String::new();
    for c in rest.chars() {
        match (in_tag, quote, c) {
            (false, _, '<') => in_tag = true,
            (false, _, c) => text.push(c),
            (true, None, '>') => in_tag = false,
            (true, None, '"' | '\'') => quote = Some(c),
            (true, Some(open), c) if c == open => quote = None,
            _ => {}
        }
    }
    text.replace("&nbsp;", " ")
        .chars()
        .any(|c| !c.is_whitespace())
}

/// Scales a size down to fit a square, keeping its shape.
fn fit(width: u32, height: u32, side: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= side {
        return (width, height);
    }
    let scale =
        |n: u32| ((f64::from(n) * f64::from(side) / f64::from(longest)).round() as u32).max(1);
    (scale(width), scale(height))
}

fn is_image(mime: &str, name: &str) -> bool {
    mime.starts_with("image/") || (mime.is_empty() && has_image_extension(name))
}

/// Photos stay JPEG; anything that may have sharp edges or transparency becomes PNG.
fn becomes_jpeg(kind: Option<ImageKind>, mime: &str) -> bool {
    kind == Some(ImageKind::Jpeg) || matches!(mime, "image/heic" | "image/heif")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Stage {
    Preparing,
    /// In percent.
    Uploading(u8),
    Ready(String),
    Failed {
        reason: String,
        /// The picture is still at hand and could be accepted next time.
        retry: bool,
    },
}

impl Stage {
    fn is_busy(&self) -> bool {
        matches!(self, Stage::Preparing | Stage::Uploading(_))
    }
}

// ---------------------------------------------------------------- browser

fn blob_mime(blob: &Blob) -> String {
    blob.type_().to_ascii_lowercase()
}

async fn data_url(blob: &Blob) -> Option<String> {
    let reader = FileReader::new().ok()?;
    let loaded = Promise::new(&mut |resolve, _| reader.set_onloadend(Some(&resolve)));
    reader.read_as_data_url(blob).ok()?;
    JsFuture::from(loaded).await.ok()?;
    reader.result().ok()?.as_string()
}

/// An image that can be drawn, and its size.
async fn decode(url: &str) -> Option<(HtmlImageElement, u32, u32)> {
    let image = HtmlImageElement::new().ok()?;
    image.set_src(url);
    JsFuture::from(image.decode()).await.ok()?;
    let (width, height) = (image.natural_width(), image.natural_height());
    (width > 0 && height > 0).then_some((image, width, height))
}

fn draw(
    image: &HtmlImageElement,
    size: (u32, u32),
    background: Option<&str>,
) -> Option<HtmlCanvasElement> {
    let canvas: HtmlCanvasElement = document().create_element("canvas").ok()?.dyn_into().ok()?;
    canvas.set_width(size.0);
    canvas.set_height(size.1);
    let context: CanvasRenderingContext2d = canvas.get_context("2d").ok()??.dyn_into().ok()?;
    let (width, height) = (f64::from(size.0), f64::from(size.1));
    if let Some(background) = background {
        context.set_fill_style_str(background);
        context.fill_rect(0.0, 0.0, width, height);
    }
    context
        .draw_image_with_html_image_element_and_dw_and_dh(image, 0.0, 0.0, width, height)
        .ok()?;
    Some(canvas)
}

async fn encode(image: &HtmlImageElement, size: (u32, u32), jpeg: bool) -> Option<Blob> {
    let canvas = draw(image, size, jpeg.then_some("#fff"))?;
    let mime = if jpeg { "image/jpeg" } else { "image/png" };
    let encoded = Promise::new(&mut |resolve, reject| {
        let quality = JsValue::from_f64(JPEG_QUALITY);
        if canvas
            .to_blob_with_type_and_encoder_options(&resolve, mime, &quality)
            .is_err()
        {
            let _ = reject.call0(&JsValue::NULL);
        }
    });
    JsFuture::from(encoded).await.ok()?.dyn_into().ok()
}

fn thumbnail_of(image: &HtmlImageElement, width: u32, height: u32) -> Option<String> {
    draw(image, fit(width, height, THUMBNAIL_SIDE), None)?
        .to_data_url()
        .ok()
}

/// Turns what the user picked into something the daemon takes. Also proves that it is a
/// working picture: a broken one would spoil the whole conversation for Claude.
async fn prepare(source: &Blob) -> Result<(Blob, String), String> {
    if source.size() > MAX_SOURCE_BYTES {
        return Err("Too large".into());
    }
    let unreadable = || "This browser cannot read the image".to_owned();
    let head = source
        .slice_with_i32_and_i32(0, 16)
        .map_err(|_| unreadable())?;
    let head = JsFuture::from(head.array_buffer())
        .await
        .map_err(|_| unreadable())?;
    let kind = ImageKind::sniff(&Uint8Array::new(&head).to_vec());

    let url = data_url(source).await.ok_or_else(unreadable)?;
    let (image, width, height) = decode(&url).await.ok_or_else(unreadable)?;
    let thumbnail = thumbnail_of(&image, width, height).ok_or_else(unreadable)?;
    let size = fit(width, height, MAX_SIDE);
    let blob = if kind.is_some() && size == (width, height) {
        source.clone()
    } else {
        let jpeg = becomes_jpeg(kind, &blob_mime(source));
        let mut blob = encode(&image, size, jpeg).await.ok_or_else(unreadable)?;
        if !jpeg && blob.size() > MAX_PNG_BYTES {
            blob = encode(&image, size, true).await.ok_or_else(unreadable)?;
        }
        blob
    };
    if blob.size() > MAX_UPLOAD_BYTES as f64 {
        return Err(format!("Larger than {} MB", MAX_UPLOAD_BYTES >> 20));
    }
    Ok((blob, thumbnail))
}

// ---------------------------------------------------------------- daemon

fn failure(status: u16, body: &str) -> Failure {
    match status {
        0 => Failure::Unreachable,
        401 => Failure::Unauthorized,
        404 => Failure::NotFound,
        _ => Failure::Refused(match serde_json::from_str::<ApiError>(body) {
            Ok(ApiError { error }) => error,
            Err(_) => format!("The Mac answered with status {status}."),
        }),
    }
}

/// `fetch` cannot report the progress of an upload, so this is an `XMLHttpRequest`.
async fn upload(settings: &Settings, blob: &Blob, item: &Item) -> Result<String, Failure> {
    let broken = |_: JsValue| Failure::Unreachable;
    let request = XmlHttpRequest::new().map_err(broken)?;
    let mut url = format!("{}/api/uploads", settings.origin(&page_origin()));
    if item.document() {
        url.push_str("?name=");
        url.push_str(&crate::route::encode(&item.name));
    }
    request.open("POST", &url).map_err(broken)?;
    request.set_timeout(UPLOAD_TIMEOUT_MS);
    request
        .set_request_header("Authorization", &format!("Bearer {}", settings.token))
        .map_err(broken)?;
    let stage = item.stage.clone();
    let on_progress = Closure::<dyn Fn(ProgressEvent)>::new(move |event: ProgressEvent| {
        if event.length_computable() && event.total() > 0.0 {
            let percent = (100.0 * event.loaded() / event.total()).clamp(0.0, 100.0) as u8;
            stage.set(Stage::Uploading(percent));
        }
    });
    if let Ok(target) = request.upload() {
        target.set_onprogress(Some(on_progress.as_ref().unchecked_ref()));
    }
    // Fires however the request ends.
    let over = Promise::new(&mut |resolve, _| request.set_onloadend(Some(&resolve)));
    item.request.replace(Some(request.clone()));
    request.send_with_opt_blob(Some(blob)).map_err(broken)?;
    let _ = JsFuture::from(over).await;
    item.request.replace(None);

    let status = request.status().unwrap_or_default();
    let body = request.response_text().ok().flatten().unwrap_or_default();
    if status != 201 {
        return Err(match failure(status, &body) {
            Failure::NotFound => {
                Failure::Refused("cockpit on the Mac is too old to take images".into())
            }
            other => other,
        });
    }
    serde_json::from_str(&body)
        .map(|Upload { id }| id)
        .map_err(|_| failure(status, ""))
}

async fn fetch(settings: &Settings, method: &str, id: &str) -> Result<Response, Failure> {
    let broken = |_: JsValue| Failure::Unreachable;
    let headers = Headers::new().map_err(broken)?;
    headers
        .set("Authorization", &format!("Bearer {}", settings.token))
        .map_err(broken)?;
    let init = RequestInit::new();
    init.set_method(method);
    init.set_headers(&headers);
    let url = format!(
        "{}/api/uploads/{}",
        settings.origin(&page_origin()),
        crate::route::encode(id)
    );
    let response = JsFuture::from(window().fetch_with_str_and_init(&url, &init))
        .await
        .map_err(broken)?;
    let response: Response = response.dyn_into().map_err(broken)?;
    if response.ok() {
        Ok(response)
    } else {
        Err(failure(response.status(), ""))
    }
}

async fn discard(settings: &Settings, id: &str) {
    // If this fails, the daemon removes the image in a week.
    let _ = fetch(settings, "DELETE", id).await;
}

/// The whole picture as a `data:` URL.
async fn load(settings: &Settings, id: &str) -> Result<String, Failure> {
    let broken = |_: JsValue| Failure::Unreachable;
    let response = fetch(settings, "GET", id).await?;
    let blob = JsFuture::from(response.blob().map_err(broken)?)
        .await
        .map_err(broken)?;
    let blob: Blob = blob.dyn_into().map_err(broken)?;
    data_url(&blob).await.ok_or(Failure::Unreachable)
}

thread_local! {
    /// Small versions of the pictures seen so far, by id.
    static THUMBNAILS: RefCell<HashMap<String, String>> = RefCell::default();
    /// The attachments of each chat, by session.
    static SHELVES: RefCell<HashMap<String, Shelf>> = RefCell::default();
}

fn remember_thumbnail(id: &str, url: &str) {
    THUMBNAILS.with_borrow_mut(|known| {
        if known.len() >= MAX_CACHED_THUMBNAILS {
            known.clear();
        }
        known.insert(id.to_owned(), url.to_owned());
    });
}

async fn load_thumbnail(settings: &Settings, id: &str) -> Result<String, Failure> {
    if let Some(url) = THUMBNAILS.with_borrow(|known| known.get(id).cloned()) {
        return Ok(url);
    }
    let url = load(settings, id).await?;
    let small = match decode(&url).await {
        Some((image, width, height)) => thumbnail_of(&image, width, height),
        None => None,
    };
    let small = small.ok_or_else(|| Failure::Refused("This browser cannot show it".into()))?;
    remember_thumbnail(id, &small);
    Ok(small)
}

// ---------------------------------------------------------------- the draft's images

#[derive(Clone)]
struct Item(Arc<ItemData>);

struct ItemData {
    key: u32,
    name: String,
    /// `None` for one restored from an earlier visit.
    source: Option<SendWrapper<Blob>>,
    stage: ArcRwSignal<Stage>,
    thumbnail: ArcRwSignal<Option<String>>,
    /// The upload in progress, to be able to stop it.
    request: SendWrapper<RefCell<Option<XmlHttpRequest>>>,
}

impl std::ops::Deref for Item {
    type Target = ItemData;
    fn deref(&self) -> &ItemData {
        &self.0
    }
}

impl Item {
    fn new(name: String, source: Option<Blob>, stage: Stage) -> Self {
        thread_local!(static LAST_KEY: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });
        let key = LAST_KEY.get() + 1;
        LAST_KEY.set(key);
        Self(Arc::new(ItemData {
            key,
            name,
            source: source.map(SendWrapper::new),
            stage: ArcRwSignal::new(stage),
            thumbnail: ArcRwSignal::new(None),
            request: SendWrapper::new(RefCell::new(None)),
        }))
    }

    fn document(&self) -> bool {
        match &self.source {
            Some(source) => !is_image(&blob_mime(source), &self.name),
            None => matches!(self.stage.get_untracked(), Stage::Ready(id) if id.contains(".file.")),
        }
    }

    fn fail(&self, reason: String, retry: bool) {
        self.stage.set(Stage::Failed { reason, retry });
    }
}

#[derive(Clone)]
struct Shelf {
    folder: String,
    session: String,
    items: ArcRwSignal<Vec<Item>>,
}

fn stored_key(session: &str) -> String {
    format!("cockpit.images.{session}")
}

/// Whether the draft of this chat has images that would still be there after a reload.
pub fn drafted(session: &str) -> bool {
    storage::get(&stored_key(session)).is_some()
}

/// For a chat that is no more.
pub fn forget(session: &str) {
    storage::set(&stored_key(session), "");
    let shelf = SHELVES.with_borrow_mut(|shelves| shelves.remove(session));
    if let Some(shelf) = shelf {
        shelf.items.set(Vec::new());
    }
}

impl Shelf {
    fn of(folder: &str, session: &str) -> Self {
        let known = SHELVES.with_borrow(|shelves| shelves.get(session).cloned());
        known.unwrap_or_else(|| {
            let stored = storage::get(&stored_key(session)).unwrap_or_default();
            let stored: Vec<(String, String)> = serde_json::from_str(&stored).unwrap_or_default();
            let items = stored
                .into_iter()
                .map(|(id, name)| Item::new(name, None, Stage::Ready(id)))
                .collect();
            let shelf = Self {
                folder: folder.to_owned(),
                session: session.to_owned(),
                items: ArcRwSignal::new(items),
            };
            SHELVES.with_borrow_mut(|shelves| shelves.insert(session.to_owned(), shelf.clone()));
            shelf
        })
    }

    fn save(&self) {
        let ready: Vec<(String, String)> = self.items.with_untracked(|items| {
            let ready = |item: &Item| match item.stage.get_untracked() {
                Stage::Ready(id) => Some((id, item.name.clone())),
                _ => None,
            };
            items.iter().filter_map(ready).collect()
        });
        let json = match ready.is_empty() {
            true => String::new(),
            false => serde_json::to_string(&ready).unwrap_or_default(),
        };
        storage::set(&stored_key(&self.session), &json);
        // Lists the chat among those with a draft, or no longer.
        drafts::set(&self.folder, &self.session, &drafts::get(&self.session));
    }

    fn has(&self, item: &Item) -> bool {
        self.items
            .with_untracked(|items| items.iter().any(|other| other.key == item.key))
    }

    /// Prepares and uploads. Survives leaving the chat.
    async fn process(&self, cockpit: Cockpit, settings: &Settings, item: &Item) {
        let Some(source) = &item.source else { return };
        if !self.has(item) {
            return;
        }
        item.stage.set(Stage::Preparing);
        let blob = if item.document() {
            if source.size() > MAX_UPLOAD_BYTES as f64 {
                return item.fail(
                    format!("Up to {} MB per file", MAX_UPLOAD_BYTES >> 20),
                    false,
                );
            }
            (**source).clone()
        } else {
            let (blob, thumbnail) = match prepare(source).await {
                Ok(prepared) => prepared,
                Err(reason) => return item.fail(reason, false),
            };
            item.thumbnail.set(Some(thumbnail));
            blob
        };
        if !self.has(item) {
            return;
        }
        item.stage.set(Stage::Uploading(0));
        let result = upload(settings, &blob, item).await;
        match result {
            Ok(id) if self.has(item) => {
                if let Some(thumbnail) = item.thumbnail.get_untracked() {
                    remember_thumbnail(&id, &thumbnail);
                }
                item.stage.set(Stage::Ready(id));
                self.save();
            }
            Ok(id) => discard(settings, &id).await,
            Err(failure) => {
                cockpit.check(&failure);
                item.fail(failure.message(), true);
            }
        }
    }
}

/// The images of one chat's draft, as the prompt box sees them.
#[derive(Clone, Copy)]
pub struct Attachments {
    cockpit: Cockpit,
    shelf: StoredValue<Shelf>,
    /// The user wants to send as soon as everything is uploaded.
    waiting: RwSignal<bool>,
    /// What the prompt on its way to the daemon contains.
    sending: StoredValue<Vec<u32>>,
    /// Something the user should know about the last attempt to attach.
    notice: RwSignal<Option<String>>,
}

impl Attachments {
    pub fn new(folder: &str, session: &str) -> Self {
        Self {
            cockpit: use_cockpit(),
            shelf: StoredValue::new(Shelf::of(folder, session)),
            waiting: RwSignal::new(false),
            sending: StoredValue::default(),
            notice: RwSignal::new(None),
        }
    }

    fn items(self) -> Vec<Item> {
        self.shelf.with_value(|shelf| shelf.items.get())
    }

    fn any(self, test: impl Fn(&Stage) -> bool) -> bool {
        self.items().iter().any(|item| item.stage.with(&test))
    }

    pub fn is_empty(self) -> bool {
        self.items().is_empty()
    }

    /// Sends nothing by itself any more, as what it was meant for has changed.
    pub fn hold(self) {
        self.waiting.set(false);
    }

    /// Uploaded images return to the draft.
    pub fn put_back(self, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        let items = ids.into_iter().map(|id| {
            Item::new(
                id.split_once(".file.")
                    .map_or("Image", |(_, name)| name)
                    .into(),
                None,
                Stage::Ready(id),
            )
        });
        self.shelf.with_value(|shelf| {
            shelf.items.update(|shown| {
                shown.extend(items);
                shown.truncate(MAX_PROMPT_IMAGES);
            });
            shelf.save();
        });
    }

    /// Whether there is something to send, given whether there is any text.
    pub fn can_send(self, has_text: bool) -> bool {
        let sendable = has_text || !self.items().is_empty();
        sendable && !self.any(|stage| matches!(stage, Stage::Failed { .. }))
    }

    /// The images for a prompt that is being sent now. `None` while uploads are going on;
    /// then `on_ready` calls back.
    pub fn take(self) -> Option<Vec<String>> {
        let items = untrack(|| self.items());
        let ids: Option<Vec<String>> = items
            .iter()
            .map(|item| match item.stage.get_untracked() {
                Stage::Ready(id) => Some(id),
                _ => None,
            })
            .collect();
        self.waiting.set(ids.is_none());
        self.notice.set(None);
        self.sending
            .set_value(items.iter().map(|item| item.key).collect());
        ids
    }

    /// Calls `send` once the uploads that a prompt was waiting for are over.
    pub fn on_ready(self, send: impl Fn() + 'static) {
        Effect::new(move || {
            if self.waiting.get() && !self.any(Stage::is_busy) {
                self.waiting.set(false);
                untrack(&send);
            }
        });
    }

    /// The daemon has accepted the prompt, so its images leave the draft.
    pub fn accepted(self) {
        let sent = self.sending.try_update_value(std::mem::take);
        let sent = sent.unwrap_or_default();
        if !sent.is_empty() {
            self.shelf.with_value(|shelf| {
                shelf
                    .items
                    .update(|items| items.retain(|item| !sent.contains(&item.key)));
                shelf.save();
            });
        }
    }

    fn add(self, files: Vec<(String, Blob)>) {
        self.notice.set(None);
        let shelf = self.shelf.get_value();

        let mut added: Vec<Item> = files
            .into_iter()
            .map(|(name, blob)| Item::new(name, Some(blob), Stage::Preparing))
            .collect();
        let room = MAX_PROMPT_IMAGES.saturating_sub(shelf.items.with_untracked(Vec::len));
        if added.len() > room {
            added.truncate(room);
            self.notice.set(Some(format!(
                "A message can have at most {MAX_PROMPT_IMAGES} attachments"
            )));
        }
        if added.is_empty() {
            return;
        }
        shelf.items.update(|items| items.extend(added.clone()));
        self.process(shelf, added);
    }

    /// One after the other: several large photos at once would not fit a tablet's memory.
    fn process(self, shelf: Shelf, items: Vec<Item>) {
        let (cockpit, settings) = (self.cockpit, self.cockpit.settings.get_value());
        spawn_local(async move {
            for item in items {
                shelf.process(cockpit, &settings, &item).await;
            }
        });
    }

    fn retry(self, item: Item) {
        self.process(self.shelf.get_value(), vec![item]);
    }

    fn remove(self, item: &Item) {
        self.notice.set(None);
        self.waiting.set(false);
        self.shelf.with_value(|shelf| {
            shelf
                .items
                .update(|items| items.retain(|other| other.key != item.key));
            shelf.save();
        });
        if let Some(request) = item.request.replace(None) {
            let _ = request.abort();
        }
        if let Stage::Ready(id) = item.stage.get_untracked() {
            let settings = self.cockpit.settings.get_value();
            spawn_local(async move { discard(&settings, &id).await });
        }
    }

    /// Fetches the picture of an image restored from an earlier visit.
    fn restore(self, item: &Item) {
        let Stage::Ready(id) = item.stage.get_untracked() else {
            return;
        };
        if item.document() || item.thumbnail.with_untracked(Option::is_some) {
            return;
        }
        let (cockpit, settings, item) = (
            self.cockpit,
            self.cockpit.settings.get_value(),
            item.clone(),
        );
        spawn_local(async move {
            match load_thumbnail(&settings, &id).await {
                Ok(url) => item.thumbnail.set(Some(url)),
                Err(Failure::NotFound) => item.fail("Expired".into(), false),
                // The image itself is most likely fine.
                Err(failure) => cockpit.check(&failure),
            }
        });
    }

    /// For the clipboard of iPadOS, which offers no pasting of pictures into a text field.
    fn paste_from_clipboard(self) {
        // Has to happen within the tap.
        let items = window().navigator().clipboard().read();
        spawn_local(async move {
            let Ok(items) = JsFuture::from(items).await else {
                let _ = self.notice.try_set(Some(
                    "The browser did not give access to the clipboard".into(),
                ));
                return;
            };
            let mut images = Vec::new();
            for item in Array::from(&items) {
                images.extend(clipboard_image(&item).await);
            }
            if self.notice.is_disposed() {
                return;
            }
            if images.is_empty() {
                self.notice
                    .set(Some("There is no image on the clipboard".into()));
            } else {
                self.add(images);
            }
        });
    }

    fn note(self) -> Option<String> {
        if let Some(notice) = self.notice.get() {
            Some(notice)
        } else if self.any(|stage| matches!(stage, Stage::Failed { .. })) {
            Some("Try again or remove what could not be attached".into())
        } else if self.waiting.get() {
            Some("Sends when the files are uploaded".into())
        } else {
            None
        }
    }
}

async fn clipboard_image(item: &JsValue) -> Option<(String, Blob)> {
    let types = Array::from(&Reflect::get(item, &"types".into()).ok()?);
    let mime = types
        .iter()
        .filter_map(|mime| mime.as_string())
        .find(|mime| mime.starts_with("image/"))?;
    let get: Function = Reflect::get(item, &"getType".into())
        .ok()?
        .dyn_into()
        .ok()?;
    let blob: Promise = get.call1(item, &mime.into()).ok()?.dyn_into().ok()?;
    let blob = JsFuture::from(blob).await.ok()?.dyn_into().ok()?;
    Some(("Pasted image".to_owned(), blob))
}

pub fn list(files: Option<FileList>) -> Vec<(String, Blob)> {
    let Some(files) = files else {
        return Vec::new();
    };
    (0..files.length())
        .filter_map(|i| files.get(i))
        .map(|file: File| (file.name(), file.into()))
        .collect()
}

pub fn has_files(transfer: &DataTransfer) -> bool {
    transfer.types().includes(&"Files".into(), 0)
}

// ---------------------------------------------------------------- views

/// Drawn here so that this module stands on its own.
#[component]
fn Shape(path: &'static str) -> impl IntoView {
    view! {
        <svg class="icon" viewBox="0 0 16 16" width="16" height="16" aria-hidden="true" focusable="false">
            <path d=path />
        </svg>
    }
}

const CLIP: &str =
    "M13 7.2 8.2 12a3 3 0 0 1-4.3-4.3l5-4.9a2 2 0 0 1 2.9 2.9l-4.9 4.8a1 1 0 0 1-1.4-1.4L10 4.7";
const CLIPBOARD: &str = "M5.5 3.5H3.5v10h9v-10h-2M5.5 2.5h5v2.5h-5zM5.5 11l2-2.5 1.5 1.5 1-1 1 2";
const CROSS: &str = "m4 4 8 8M12 4l-8 8";

/// The images above the prompt. Goes into the prompt box's form, and also takes care of
/// pasting into the form and of dropping files on the chat around it.
#[component]
pub fn AttachmentTray(images: Attachments, disabled: Signal<bool>) -> impl IntoView {
    let root = NodeRef::<html::Div>::new();
    Effect::new(move || {
        let Some(root) = root.get() else { return };
        if let Ok(Some(form)) = root.closest("form") {
            listen_to_form(images, disabled, &form);
        }
        if let Ok(Some(chat)) = root.closest(".chat") {
            accept_drops(images, disabled, chat);
        }
    });
    let summary = move || {
        images.note().unwrap_or_else(|| match images.items().len() {
            0 => String::new(),
            _ if images.any(Stage::is_busy) => "Uploading files".into(),
            1 => "1 file attached".into(),
            n => format!("{n} files attached"),
        })
    };
    view! {
        <div class="shots-tray" node_ref=root>
            <Show when=move || !images.items().is_empty()>
                <ul class="shots" aria-label="Attachments">
                    <For each=move || images.items() key=|item| item.key let:item>
                        <Tile images=images item=item />
                    </For>
                </ul>
            </Show>
            {move || images.note().map(|note| view! { <p class="shots-note" aria-hidden="true">{note}</p> })}
            <span class="visually-hidden" role="status">{summary}</span>
        </div>
    }
}

fn listen_to_form(images: Attachments, disabled: Signal<bool>, form: &web_sys::Element) {
    listen(form, "paste", move |event| {
        let event: web_sys::ClipboardEvent = event.unchecked_into();
        let Some(clipboard) = event.clipboard_data() else {
            return;
        };
        let files = list(clipboard.files());
        let text = |kind| clipboard.get_data(kind).unwrap_or_default();
        if !files.is_empty()
            && !disabled.get_untracked()
            && (files
                .iter()
                .any(|(name, blob)| !is_image(&blob_mime(blob), name))
                || is_about_images(&text("text/plain"), &text("text/html")))
        {
            event.prevent_default();
            images.add(files);
        }
    });
    // Somebody who types on has not finished the message after all.
    listen(form, "input", move |_| images.waiting.set(false));
}

fn accept_drops(images: Attachments, disabled: Signal<bool>, chat: web_sys::Element) {
    let mark = {
        let chat = chat.clone();
        move |on: bool| {
            let _ = chat.class_list().toggle_with_force("is-dropping", on);
        }
    };
    let is_welcome = move |event: &web_sys::DragEvent| {
        let target = event
            .target()
            .and_then(|t| t.dyn_into::<web_sys::Node>().ok());
        chat.contains(target.as_ref()) && !disabled.get_untracked()
    };
    // On the whole window: a file dropped beside the chat would replace the page.
    listen(&window(), "dragover", {
        let (mark, is_welcome) = (mark.clone(), is_welcome.clone());
        move |event| {
            let event: web_sys::DragEvent = event.unchecked_into();
            let Some(transfer) = event.data_transfer().filter(has_files) else {
                return;
            };
            event.prevent_default();
            let welcome = is_welcome(&event);
            transfer.set_drop_effect(if welcome { "copy" } else { "none" });
            mark(welcome);
        }
    });
    listen(&window(), "dragleave", {
        let mark = mark.clone();
        move |event| {
            let event: web_sys::DragEvent = event.unchecked_into();
            // The window of the Finder over the chat takes its drops itself.
            let to = event.related_target();
            let to = to.and_then(|t| t.dyn_into::<web_sys::Element>().ok());
            if to.is_none_or(|to| to.closest(".files").is_ok_and(|found| found.is_some())) {
                mark(false);
            }
        }
    });
    listen(&window(), "drop", move |event| {
        let event: web_sys::DragEvent = event.unchecked_into();
        mark(false);
        if let Some(transfer) = event.data_transfer().filter(has_files) {
            event.prevent_default();
            if is_welcome(&event) {
                images.add(list(transfer.files()));
            }
        }
    });
}

#[component]
fn Tile(images: Attachments, item: Item) -> impl IntoView {
    images.restore(&item);
    let (stage, thumbnail) = (item.stage.clone(), item.thumbnail.clone());
    let name = match item.name.as_str() {
        "" => "image".to_owned(),
        name => name.to_owned(),
    };
    let document = item.document();
    let failed = {
        let stage = stage.clone();
        move || match stage.get() {
            Stage::Failed { reason, retry } => Some((reason, retry)),
            _ => None,
        }
    };
    let progress = {
        let (stage, name) = (stage.clone(), name.clone());
        move || {
            let percent = match stage.get() {
                Stage::Preparing => 0,
                Stage::Uploading(percent) => percent,
                _ => return None,
            };
            Some(view! {
                <span
                    class="shot-progress"
                    role="progressbar"
                    aria-label=format!("Uploading {name}")
                    aria-valuemin="0"
                    aria-valuemax="100"
                    aria-valuenow=percent.to_string()
                >
                    <i style:width=format!("{percent}%")></i>
                </span>
            })
        }
    };
    let retried = item.clone();
    let details = {
        let failed = failed.clone();
        move || {
            let item = retried.clone();
            failed().map(|(reason, retry)| {
                view! {
                    <span class="shot-reason">{reason}</span>
                    {retry.then(|| view! {
                        <button type="button" class="shot-retry" on:click=move |_| images.retry(item.clone())>"Try again"</button>
                    })}
                }
            })
        }
    };
    let on_remove = move |event: ev::MouseEvent| {
        // The focus would be lost with the button. A click made by a key has no count.
        if event.detail() == 0 {
            focus_prompt(event.target());
        }
        images.remove(&item);
    };
    view! {
        <li class="shot" class:is-failed=move || failed().is_some() title=name.clone()>
            <span class="shot-picture">
                {
                    let name = name.clone();
                    move || match thumbnail.get() {
                        Some(url) => view! { <img src=url alt=name.clone() draggable="false" /> }.into_any(),
                        None if document => view! { <span class="shot-name">{name.clone()}</span> }.into_any(),
                        None => view! { <span class="visually-hidden">{name.clone()}</span> }.into_any(),
                    }
                }
                {progress}
            </span>
            {details}
            <button type="button" class="shot-remove" aria-label=format!("Remove {name}") on:click=on_remove>
                <span><Shape path=CROSS /></span>
            </button>
        </li>
    }
}

fn focus_prompt(from: Option<web_sys::EventTarget>) {
    let field = from
        .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
        .and_then(|button| button.closest("form").ok().flatten())
        .and_then(|form| form.query_selector("textarea").ok().flatten())
        .and_then(|field| field.dyn_into::<HtmlElement>().ok());
    if let Some(field) = field {
        let _ = field.focus();
    }
}

/// Whether to offer reading the clipboard with a button. A keyboard does it better.
fn needs_paste_button() -> bool {
    window().is_secure_context()
        && media("(any-pointer: coarse)")
        && Reflect::get(&window().navigator(), &"clipboard".into())
            .and_then(|clipboard| Reflect::has(&clipboard, &"read".into()))
            .unwrap_or(false)
}

/// Goes beside the text of the prompt.
#[component]
pub fn AttachButton(images: Attachments, disabled: Signal<bool>) -> impl IntoView {
    let input = NodeRef::<html::Input>::new();
    let choose = move |_| {
        if let Some(input) = input.get_untracked() {
            input.click();
        }
    };
    let chosen = move |_| {
        if let Some(input) = input.get_untracked() {
            images.add(list(input.files()));
            // So that the same file can be chosen again.
            input.set_value("");
        }
    };
    view! {
        <button type="button" class="shots-add" aria-label="Attach files" title="Attach files" disabled=disabled on:click=choose>
            <Shape path=CLIP />
        </button>
        <input type="file" multiple hidden node_ref=input on:change=chosen />
        {needs_paste_button().then(|| view! {
            <button type="button" class="shots-add" aria-label="Paste image" title="Paste image" disabled=disabled on:click=move |_| images.paste_from_clipboard()>
                <Shape path=CLIPBOARD />
            </button>
        })}
    }
}

#[derive(Clone, PartialEq)]
enum Shown {
    Loading,
    Picture(String),
    Expired,
    Failed(String),
}

impl From<Result<String, Failure>> for Shown {
    fn from(result: Result<String, Failure>) -> Self {
        match result {
            Ok(url) => Shown::Picture(url),
            Err(Failure::NotFound) => Shown::Expired,
            Err(failure) => Shown::Failed(failure.message()),
        }
    }
}

/// The images of a message that was sent.
#[component]
pub fn SentImages(ids: Vec<String>) -> impl IntoView {
    let count = ids.len();
    let pictures = ids.into_iter().enumerate().map(|(i, id)| {
        let label = match count {
            1 => "Attached image".to_owned(),
            _ => format!("Attached image {} of {count}", i + 1),
        };
        if let Some((_,name))=id.split_once(".file.") {
            let name=name.to_owned();
            view! { <li><span class="shot-picture" title=name.clone()><span class="shot-name">{name.clone()}</span></span></li> }.into_any()
        } else {
            view! { <li><Picture id=id label=label /></li> }.into_any()
        }
    });
    view! { <ul class="shots is-sent" aria-label="Attachments">{pictures.collect_view()}</ul> }
}

#[component]
fn Picture(id: String, label: String) -> impl IntoView {
    let cockpit = use_cockpit();
    let shown = RwSignal::new(Shown::Loading);
    let open = RwSignal::new(false);
    let id = StoredValue::new(id);
    let label = StoredValue::new(label);
    let fetch = move || {
        shown.set(Shown::Loading);
        let (settings, id) = (cockpit.settings.get_value(), id.get_value());
        spawn_local(async move {
            let result = load_thumbnail(&settings, &id).await;
            if let Err(failure) = &result {
                cockpit.check(failure);
            }
            shown.try_set(result.into());
        });
    };
    fetch();
    view! {
        {move || match shown.get() {
            Shown::Loading => view! {
                <span class="shot-picture"><span class="visually-hidden">{label.get_value()} ", loading"</span></span>
            }.into_any(),
            Shown::Picture(url) => view! {
                <button type="button" class="shot-picture" aria-haspopup="dialog" title="Show larger" on:click=move |_| open.set(true)>
                    <img src=url alt=label.get_value() draggable="false" />
                </button>
            }.into_any(),
            Shown::Expired => view! {
                <span class="shot-picture is-gone" title="Images are kept on the Mac for a week">
                    <span class="visually-hidden">{label.get_value()} ": "</span> "Expired"
                </span>
            }.into_any(),
            Shown::Failed(reason) => view! {
                <button type="button" class="shot-picture is-gone" title=reason on:click=move |_| fetch()>
                    <span class="visually-hidden">{label.get_value()} " could not be loaded. "</span> "Try again"
                </button>
            }.into_any(),
        }}
        <Show when=move || open.get()>
            <Viewer id=id.get_value() label=label.get_value() open=open />
        </Show>
    }
}

#[component]
pub fn ToolPicture(url: String) -> impl IntoView {
    let open = RwSignal::new(false);
    let src = StoredValue::new(url.clone());
    view! {
        <button type="button" class="shot-picture" aria-haspopup="dialog" title="Show larger" on:click=move |_|open.set(true)>
            <img src=url alt="Tool image" loading="lazy" />
        </button>
        <Show when=move ||open.get()>
            <Viewer id=src.get_value() label="Tool image".to_owned() open=open />
        </Show>
    }
}

/// Whether a file that an agent names is shown over the chat instead of with the files.
pub fn is_picture(path: &str) -> bool {
    let ending = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    matches!(
        ending.as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "svg")
    )
}

/// A picture that an agent names in this chat. The Mac looks for where it is.
#[component]
pub fn NamedPicture(
    folder: String,
    session: String,
    wanted: RwSignal<Option<String>>,
) -> impl IntoView {
    let open = RwSignal::new(false);
    Effect::new(move || {
        if wanted.with(Option::is_some) {
            open.set(true);
        }
    });
    Effect::new(move || {
        if !open.get() {
            wanted.set(None);
        }
    });
    let query = StoredValue::new((folder, session));
    view! {
        {move || wanted.get().map(|name| {
            let path = query.with_value(|(folder, session)| {
                format!("/api/sessions/{}/picture?folder={}&name={}", route::encode(session), route::encode(folder), route::encode(&name))
            });
            view! { <Viewer id=path label=name open=open /> }
        })}
    }
}

/// One picture over the whole page.
#[component]
fn Viewer(id: String, label: String, open: RwSignal<bool>) -> impl IntoView {
    let cockpit = use_cockpit();
    let dialog = NodeRef::<html::Dialog>::new();
    let shown = RwSignal::new(Shown::Loading);
    let settings = cockpit.settings.get_value();
    spawn_local(async move {
        if id.starts_with("data:image/") {
            shown.try_set(Shown::Picture(id));
        } else if id.starts_with("/api/") {
            // One picture can have many MB, and may have to be looked for.
            let wait = 3 * api::REQUEST_TIMEOUT_MS;
            let found = api::exchange::<String>(&settings, "GET", &id, None, wait).await;
            shown.try_set(match found {
                Ok(url) => Shown::Picture(url),
                Err(e) => Shown::Failed(e.message()),
            });
        } else {
            shown.try_set(load(&settings, &id).await.into());
        }
    });
    Effect::new(move || {
        if let Some(dialog) = dialog.get() {
            crate::dom::show_modal(&dialog);
        }
    });
    let close = move || {
        // Closing gives the focus back; the event that follows removes the dialog.
        if let Some(dialog) = dialog.get_untracked() {
            dialog.close();
        }
    };
    let alt = label.clone();
    view! {
        <dialog class="viewer" aria-label=label node_ref=dialog on:close=move |_| open.set(false) on:click=move |_| close()>
            {move || match shown.get() {
                Shown::Loading => view! { <p role="status">"Loading\u{2026}"</p> }.into_any(),
                Shown::Picture(url) => view! { <img src=url alt=alt.clone() /> }.into_any(),
                Shown::Expired => view! { <p role="alert">"This image has expired."</p> }.into_any(),
                Shown::Failed(reason) => view! { <p role="alert">{reason}</p> }.into_any(),
            }}
            <button type="button" class="viewer-close" aria-label="Close">
                <Shape path=CROSS />
            </button>
        </dialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_clipboard_is_about() {
        let img = "<meta charset='utf-8'><img src=\"https://x.example/a.png\" alt=\"A > B\">";
        for (text, html) in [
            // A screenshot; an image copied in Chrome, in Safari, and in the Finder.
            ("", ""),
            (" \n", ""),
            ("", img),
            ("A cat", img),
            ("https://x.example/cat", ""),
            ("https://x.example/cat", img),
            ("Screenshot 2026-12-24 at 04.46.14.png", ""),
            ("a.PNG\nb.heic", ""),
        ] {
            assert!(is_about_images(text, html), "{text:?} {html:?}");
        }
        for (text, html) in [
            // Cells from a spreadsheet, text around an image, and a link in a document.
            (
                "1\t2",
                "<style>td { x: y }</style><table><td>1</td><td>2</td></table>",
            ),
            ("see this", "<p>see this <img src='a.png'></p>"),
            (
                "https://x.example/",
                "<a href='https://x.example/'>https://x.example/</a>",
            ),
            ("plain words", ""),
            ("rename a.png\nplease", ""),
            ("https://a.example\nhttps://b.example", ""),
        ] {
            assert!(!is_about_images(text, html), "{text:?} {html:?}");
        }
    }

    #[test]
    fn text_in_html() {
        for html in [
            "",
            "<b> &nbsp;\n</b>",
            "<!-- x --><STYLE>p{}</STYLE><title>t</title><br>",
            "<!--StartFragment--><img src='x'><!--EndFragment-->",
            "<style>never closed",
        ] {
            assert!(!html_has_text(html), "{html}");
        }
        for html in ["x", "<p>é</p>", "<img src=x> 1", "a<style></style>"] {
            assert!(html_has_text(html), "{html}");
        }
    }

    #[test]
    fn sizes() {
        assert_eq!(fit(2000, 100, 2000), (2000, 100));
        assert_eq!(fit(4032, 3024, 2000), (2000, 1500));
        assert_eq!(fit(1000, 4000, 2000), (500, 2000));
        assert_eq!(fit(100_000, 1, 2000), (2000, 1));
    }

    #[test]
    fn files() {
        assert!(is_image("image/heic", "x") && is_image("", "x.HEIC"));
        assert!(!is_image("application/pdf", "x.png") && !is_image("", "png"));
        assert!(becomes_jpeg(None, "image/heic") && becomes_jpeg(Some(ImageKind::Jpeg), ""));
        assert!(!becomes_jpeg(None, "image/tiff") && !becomes_jpeg(Some(ImageKind::Png), ""));
    }

    #[test]
    fn signatures() {
        let ids = ["a".to_owned(), "b".to_owned()];
        assert_eq!(signature(" x ", &[]), " x ");
        assert_eq!(signature("x\n", &ids), signature("x", &ids));
        assert_ne!(signature("", &ids), signature("", &ids[..1]));
    }

    #[test]
    fn failures() {
        assert_eq!(failure(0, ""), Failure::Unreachable);
        assert_eq!(failure(401, ""), Failure::Unauthorized);
        let refused = |text: &str| Failure::Refused(text.into());
        assert_eq!(failure(415, r#"{"error":"no"}"#), refused("no"));
        assert_eq!(
            failure(502, "<html>"),
            refused("The Mac answered with status 502.")
        );
    }
}
