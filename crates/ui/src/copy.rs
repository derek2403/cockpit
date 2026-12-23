//! A small button that copies text and says so.

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::dom::{copy_text, sleep};
use crate::icons::{Glyph, Icon};

/// Copies on demand; holds how that went for a moment.
#[derive(Clone, Copy)]
pub struct Copier(RwSignal<Option<bool>>);

impl Copier {
    pub fn new() -> Self {
        Self(RwSignal::new(None))
    }

    pub fn copy(self, text: String) {
        copy_text(text, move |done| {
            self.0.try_set(Some(done));
            spawn_local(async move {
                sleep(1_500).await;
                self.0.try_set(None);
            });
        });
    }

    pub fn result(self) -> Option<bool> {
        self.0.get()
    }
}

/// Copy, then a tick or a cross.
#[component]
pub fn CopyIcon(copier: Copier) -> impl IntoView {
    move || {
        let glyph = match copier.result() {
            None => Glyph::Copy,
            Some(true) => Glyph::Check,
            Some(false) => Glyph::Cross,
        };
        view! { <Icon glyph=glyph /> }
    }
}

#[component]
pub fn CopyButton(text: String, label: &'static str) -> impl IntoView {
    let copier = Copier::new();
    view! {
        <button type="button" class="icon-button copy-button" aria-label=label title=label on:click=move |_| copier.copy(text.clone())>
            <CopyIcon copier=copier />
            <span class="visually-hidden" role="status">
                {move || copier.result().map(|done| if done { "Copied" } else { "Copy failed" })}
            </span>
        </button>
    }
}
