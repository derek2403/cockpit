//! Scale the stage only. The canvas keeps native scrolling and the details stay readable.
use crate::dom::listen;
use leptos::{html, prelude::*};
use std::{cell::Cell, rc::Rc};
use wasm_bindgen::JsCast;
use web_sys::{HtmlElement, TouchEvent, WheelEvent};

type Point = (f64, f64);

fn pinch(event: &TouchEvent) -> Option<(Point, f64)> {
    let touches = event.touches();
    let (a, b) = (touches.item(0)?, touches.item(1)?);
    let mid = |x: i32, y: i32| f64::from(x + y) / 2.;
    let dx = f64::from(a.client_x() - b.client_x());
    let dy = f64::from(a.client_y() - b.client_y());
    Some((
        (
            mid(a.client_x(), b.client_x()),
            mid(a.client_y(), b.client_y()),
        ),
        dx.hypot(dy).max(1.),
    ))
}

fn anchored(start: f64, old_edge: f64, ratio: f64, new_edge: f64, end: f64) -> f64 {
    new_edge + (start - old_edge) * ratio - end
}

fn scale(canvas: &HtmlElement, zoom: RwSignal<f64>, factor: f64, start: Point, end: Point) {
    let Ok(Some(stage)) = canvas.query_selector(".flow-stage") else {
        return;
    };
    let old = zoom.get_untracked();
    let new = (old * factor).clamp(0.15, 2.);
    let before = stage.get_bounding_client_rect();
    // Apply synchronously to measure the new margins and any scroll clamping.
    let _ = canvas.style().set_property("--flow-zoom", &new.to_string());
    zoom.set(new);
    let after = stage.get_bounding_client_rect();
    let dx = anchored(start.0, before.left(), new / old, after.left(), end.0);
    let dy = anchored(start.1, before.top(), new / old, after.top(), end.1);
    canvas.scroll_by_with_x_and_y(dx, dy);
}

pub(super) fn setup(canvas: NodeRef<html::Div>) -> RwSignal<f64> {
    let zoom = RwSignal::new(1.);
    Effect::new(move || {
        let Some(el) = canvas.get() else { return };
        listen(&el, "wheel", move |event| {
            let e: WheelEvent = event.unchecked_into();
            if e.delta_y() == 0. || e.shift_key() {
                return;
            }
            let at = (f64::from(e.client_x()), f64::from(e.client_y()));
            let units = match e.delta_mode() {
                1 => 16.,
                2 => 300.,
                _ => 1.,
            };
            let speed = if e.ctrl_key() { 0.01 } else { 0.002 };
            e.prevent_default();
            if let Some(el) = canvas.get_untracked() {
                scale(&el, zoom, (-e.delta_y() * units * speed).exp(), at, at);
            }
        });
        // The wheel now zooms. Drag empty space to reach any row without a scrollbar.
        let origin = Rc::new(Cell::new((0, 0)));
        let down = origin.clone();
        listen(&el, "pointerdown", move |event| {
            let e: web_sys::PointerEvent = event.unchecked_into();
            if e.pointer_type() != "mouse" || e.button() != 0 {
                return;
            }
            let Some(target) = e
                .target()
                .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
            else {
                return;
            };
            if !target.matches(".flow-stage, .flow-canvas").unwrap_or(false) {
                return;
            }
            if let Some(el) = canvas.get_untracked() {
                down.set((
                    el.scroll_left() + e.client_x(),
                    el.scroll_top() + e.client_y(),
                ));
                let _ = el.set_pointer_capture(e.pointer_id());
                e.prevent_default();
            }
        });
        listen(&el, "pointermove", move |event| {
            let e: web_sys::PointerEvent = event.unchecked_into();
            if e.pointer_type() == "mouse"
                && let Some(el) = canvas.get_untracked()
                && el.has_pointer_capture(e.pointer_id())
            {
                let (x, y) = origin.get();
                el.set_scroll_left(x - e.client_x());
                el.set_scroll_top(y - e.client_y());
            }
        });
        let previous = Rc::new(Cell::new(None));
        for name in ["touchstart", "touchmove", "touchend", "touchcancel"] {
            let previous = previous.clone();
            listen(&el, name, move |event| {
                let e: TouchEvent = event.unchecked_into();
                let next = pinch(&e);
                let last = previous.replace(next);
                if let Some((at, span)) = next {
                    e.prevent_default();
                    if name == "touchmove"
                        && let Some((from, distance)) = last
                        && let Some(el) = canvas.get_untracked()
                    {
                        scale(&el, zoom, span / distance, from, at);
                    }
                }
            });
        }
    });
    zoom
}

#[component]
pub(super) fn Controls(canvas: NodeRef<html::Div>, zoom: RwSignal<f64>) -> impl IntoView {
    let change = move |factor| {
        let Some(el) = canvas.get_untracked() else {
            return;
        };
        let r = el.get_bounding_client_rect();
        let at = (r.left() + r.width() / 2., r.top() + r.height() / 2.);
        scale(&el, zoom, factor, at, at);
    };
    view! {
        <div class="flow-zoom" role="group" aria-label="Board zoom">
            <button type="button" aria-label="Zoom out" on:click=move |_| change(0.8)>"−"</button>
            <button type="button" aria-label="Reset zoom" on:click=move |_| change(1. / zoom.get_untracked())>
                {move || format!("{:.0}%", zoom.get()*100.)}
            </button>
            <button type="button" aria-label="Zoom in" on:click=move |_| change(1.25)>"+"</button>
        </div>
    }
}

#[test]
fn tracks_the_same_card_while_pinching_and_panning() {
    // A point 150px into a scrolled stage moves from 100 to 120 as the fingers spread.
    assert_eq!(anchored(100., -50., 2., -50., 120.), 130.);
    // Zooming out recenters a narrow stage.
    assert_eq!(anchored(200., 0., 0.5, 100., 200.), 0.);
}
