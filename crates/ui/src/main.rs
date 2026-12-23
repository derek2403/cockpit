//! Claude Deck web UI.

mod api;
mod app;
mod chat;
mod chime;
mod composer;
mod connect;
mod dom;
mod entry;
mod format;
mod header;
mod highlight;
mod icons;
mod markdown;
mod picker;
mod route;
mod settings;
mod sidebar;
mod state;
mod terminal;
mod timeline;
mod tools;

fn main() {
    console_error_panic_hook::set_once();
    leptos::mount::mount_to_body(app::App);
}
