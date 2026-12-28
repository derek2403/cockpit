//! Small wrappers around browser APIs.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use js_sys::{Array, Function, Promise};
use leptos::prelude::*;
use send_wrapper::SendWrapper;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{HtmlElement, HtmlTextAreaElement, ResizeObserver};

pub mod storage {
    //! `localStorage`, which may be unavailable or full; callers then just lose
    //! persistence.

    fn open() -> Option<web_sys::Storage> {
        web_sys::window()?.local_storage().ok()?
    }

    pub fn get(key: &str) -> Option<String> {
        open()?
            .get_item(key)
            .ok()?
            .filter(|value| !value.is_empty())
    }

    /// An empty value removes the key.
    pub fn set(key: &str, value: &str) {
        if let Some(storage) = open() {
            let _ = if value.is_empty() {
                storage.remove_item(key)
            } else {
                storage.set_item(key, value)
            };
        }
    }
}

pub fn now_ms() -> u64 {
    js_sys::Date::now() as u64
}

pub fn local_time(at_ms: u64) -> String {
    js_sys::Date::new(&JsValue::from_f64(at_ms as f64))
        .to_locale_string("default", &JsValue::UNDEFINED)
        .into()
}

/// Like [`local_time`], but without the seconds.
pub fn local_minute(at_ms: u64) -> String {
    in_style(at_ms, &[("dateStyle", "medium"), ("timeStyle", "short")])
}

/// Only hour and minute.
pub fn local_clock(at_ms: u64) -> String {
    in_style(at_ms, &[("timeStyle", "short")])
}

fn in_style(at_ms: u64, style: &[(&str, &str)]) -> String {
    let options = js_sys::Object::new();
    for &(key, value) in style {
        let _ = js_sys::Reflect::set(&options, &key.into(), &value.into());
    }
    js_sys::Date::new(&JsValue::from_f64(at_ms as f64))
        .to_locale_string("default", &options)
        .into()
}

/// As `<input type="datetime-local">` has it: `2026-12-25T22:30`, in the time zone of this
/// device.
pub fn local_field(at_ms: u64) -> String {
    let date = js_sys::Date::new(&JsValue::from_f64(at_ms as f64));
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}",
        date.get_full_year(),
        date.get_month() + 1,
        date.get_date(),
        date.get_hours(),
        date.get_minutes()
    )
}

pub fn parse_local(field: &str) -> Option<u64> {
    let at = js_sys::Date::parse(field);
    (at.is_finite() && at > 0.0).then_some(at as u64)
}

pub fn page_origin() -> String {
    window().location().origin().unwrap_or_default()
}

pub fn fragment() -> String {
    window().location().hash().unwrap_or_default()
}

/// Always in place of the entry before: with nothing to go back to, a swipe from the edge does
/// not change what is on screen.
pub fn set_fragment(fragment: &str) {
    if let Ok(history) = window().history() {
        let _ = history.replace_state_with_url(&JsValue::NULL, "", Some(fragment));
    }
}

pub fn is_hidden() -> bool {
    document().visibility_state() == web_sys::VisibilityState::Hidden
}

pub fn media(query: &str) -> bool {
    window()
        .match_media(query)
        .ok()
        .flatten()
        .is_some_and(|list| list.matches())
}

/// Opens a dialog. The browser would focus its close button, with a ring around
/// it on a touch screen; the first field left to fill in is of more use.
pub fn show_modal(dialog: &web_sys::HtmlDialogElement) {
    let _ = dialog.show_modal();
    let is_close = document()
        .active_element()
        .is_some_and(|el| el.matches(".dialog-head button").unwrap_or(false));
    if !is_close {
        return;
    }
    // On a touch screen that would bring up the keyboard.
    let field = (!media("(pointer: coarse)"))
        .then(|| dialog.query_selector("input:invalid, textarea:invalid"))
        .and_then(|found| found.ok().flatten())
        .and_then(|field| field.dyn_into::<web_sys::HtmlElement>().ok());
    if let Some(field) = field {
        let _ = field.focus();
    } else {
        let _ = dialog.set_attribute("tabindex", "-1");
        let _ = dialog.focus();
    }
}

pub async fn sleep(ms: u32) {
    let promise = Promise::new(&mut |resolve, _| {
        let _ = window().set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms as i32);
    });
    let _ = JsFuture::from(promise).await;
}

/// Waits until the browser has nothing better to do.
pub async fn idle() {
    let promise = Promise::new(&mut |resolve, _| {
        // Safari has no idle callbacks.
        if window().request_idle_callback(&resolve).is_err() {
            let _ = window().set_timeout_with_callback(&resolve);
        }
    });
    let _ = JsFuture::from(promise).await;
}

/// Listens on any target until the current reactive owner is cleaned up.
pub fn listen(
    target: &web_sys::EventTarget,
    event: &'static str,
    handler: impl Fn(web_sys::Event) + 'static,
) {
    let closure = Closure::<dyn Fn(web_sys::Event)>::new(handler);
    let _ = target.add_event_listener_with_callback(event, closure.as_ref().unchecked_ref());
    let held = SendWrapper::new((target.clone(), closure));
    on_cleanup(move || {
        let (target, closure) = held.take();
        let _ = target.remove_event_listener_with_callback(event, closure.as_ref().unchecked_ref());
    });
}

/// Calls `handler` after layout and before paint whenever one of `elements` changes size.
pub fn on_resize(elements: &[&web_sys::Element], handler: impl Fn() + 'static) {
    let closure = Closure::<dyn Fn()>::new(handler);
    let Ok(observer) = ResizeObserver::new(closure.as_ref().unchecked_ref()) else {
        return;
    };
    for element in elements {
        observer.observe(element);
    }
    let held = SendWrapper::new((observer, closure));
    on_cleanup(move || held.take().0.disconnect());
}

/// After a longer pause than this, open sockets cannot be trusted.
pub const TRUSTED_MS: u64 = 20_000;

/// Runs `wake` when the page becomes usable again. The argument is true when open
/// sockets can no longer be trusted: the network changed or the page slept.
pub fn on_wake(wake: impl Fn(bool) + 'static) {
    let wake = Rc::new(wake);
    let hidden_at = Rc::new(std::cell::Cell::new(None::<u64>));
    listen(&document(), "visibilitychange", {
        let wake = wake.clone();
        move |_| {
            if is_hidden() {
                hidden_at.set(Some(now_ms()));
            } else {
                let slept = hidden_at
                    .take()
                    .is_some_and(|at| now_ms().saturating_sub(at) > TRUSTED_MS);
                wake(slept);
            }
        }
    });
    listen(&window(), "online", move |_| wake(true));
}

/// Safari takes a clipboard item only during the tap, so it gets a promise of the text.
fn write_later(text: &js_sys::Promise) -> Option<js_sys::Promise> {
    if !window().is_secure_context() {
        return None;
    }
    let content = js_sys::Object::new();
    js_sys::Reflect::set(&content, &"text/plain".into(), text).ok()?;
    let item = web_sys::ClipboardItem::new_with_record_from_str_to_blob_promise(&content).ok()?;
    let items = js_sys::Array::of1(&item);
    let clipboard = window().navigator().clipboard();
    js_sys::Reflect::get(&clipboard, &"write".into())
        .ok()?
        .dyn_into::<Function>()
        .ok()?;
    Some(clipboard.write(&items))
}

fn blob(text: &str) -> Result<JsValue, JsValue> {
    let options = web_sys::BlobPropertyBag::new();
    options.set_type("text/plain");
    let parts = js_sys::Array::of1(&text.into());
    web_sys::Blob::new_with_str_sequence_and_options(&parts, &options).map(Into::into)
}

/// Start the write during the tap. Return the text for a second tap if the
/// browser refuses the write, or has no Clipboard API (plain HTTP).
pub fn copy_later<E: 'static>(
    fetch: impl Future<Output = Result<String, E>> + 'static,
    done: impl FnOnce(Result<Option<String>, E>) + 'static,
) {
    let fetched = Rc::new(RefCell::new(None));
    let keep = Rc::clone(&fetched);
    let text = wasm_bindgen_futures::future_to_promise(async move {
        let answer = fetch.await;
        let result = match &answer {
            Ok(text) => blob(text),
            Err(_) => Err(JsValue::NULL),
        };
        *keep.borrow_mut() = Some(answer);
        result
    });
    let written = write_later(&text);
    spawn_local(async move {
        let copied = match written {
            Some(written) => JsFuture::from(written).await.is_ok(),
            None => false,
        };
        // The browser may refuse before the text is there.
        let _ = JsFuture::from(text).await;
        if let Some(answer) = fetched.take() {
            done(answer.map(|text| (!copied).then_some(text)));
        }
    });
}

/// Copies text, also on plain-http origins where the Clipboard API does not exist.
pub fn copy_text(text: String, done: impl FnOnce(bool) + 'static) {
    if window().is_secure_context() {
        let promise = window().navigator().clipboard().write_text(&text);
        spawn_local(async move { done(JsFuture::from(promise).await.is_ok()) });
    } else {
        done(copy_by_selection(&text).is_some());
    }
}

fn copy_by_selection(text: &str) -> Option<()> {
    let focused = document()
        .active_element()
        .and_then(|e| e.dyn_into::<HtmlElement>().ok());
    let area: HtmlTextAreaElement = document()
        .create_element("textarea")
        .ok()?
        .dyn_into()
        .ok()?;
    area.set_class_name("visually-hidden");
    area.set_value(text);
    document().body()?.append_child(&area).ok()?;
    area.select();
    let command = js_sys::Reflect::get(&document(), &"execCommand".into())
        .ok()?
        .dyn_into::<Function>();
    let copied = command
        .ok()
        .and_then(|f| f.call1(&document(), &"copy".into()).ok());
    area.remove();
    if let Some(element) = focused {
        let _ = element.focus();
    }
    copied.filter(JsValue::is_truthy).map(|_| ())
}

thread_local! {
    /// Scripts that are loaded or on their way.
    static SCRIPTS: RefCell<HashMap<&'static str, Promise>> = RefCell::default();
}

/// Loads a same-origin script that defines `global`. Loads it once, however many ask;
/// after a failure the next call tries again.
pub async fn load_script(src: &'static str, global: &str) -> Result<(), ()> {
    let known = SCRIPTS.with_borrow(|scripts| scripts.get(src).cloned());
    let promise = match known {
        Some(promise) => promise,
        None => {
            let promise = insert_script(src)?;
            SCRIPTS.with_borrow_mut(|scripts| scripts.insert(src, promise.clone()));
            promise
        }
    };
    let loaded = JsFuture::from(promise.clone()).await.is_ok();
    // An expired sign-in can answer with a page, which "loads" without defining anything.
    if loaded && js_sys::Reflect::has(&window(), &global.into()).unwrap_or(false) {
        return Ok(());
    }
    SCRIPTS.with_borrow_mut(|scripts| {
        // Someone else may have started the next attempt already.
        if scripts
            .get(src)
            .is_some_and(|current| js_sys::Object::is(current, &promise))
        {
            scripts.remove(src);
        }
    });
    Err(())
}

fn insert_script(src: &str) -> Result<Promise, ()> {
    let script: web_sys::HtmlScriptElement = document()
        .create_element("script")
        .map_err(drop)?
        .dyn_into()
        .map_err(drop)?;
    script.set_src(src);
    let promise = Promise::new(&mut |resolve, reject| {
        script.set_onload(Some(&resolve));
        script.set_onerror(Some(&reject));
    });
    document()
        .head()
        .ok_or(())?
        .append_child(&script)
        .map_err(drop)?;
    Ok(promise)
}

pub fn string_array(items: &[String]) -> Array {
    items.iter().map(|item| JsValue::from_str(item)).collect()
}
