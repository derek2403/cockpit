//! cockpit web UI.

mod api;
mod app;
mod ask;
mod attachments;
mod blocks;
mod btw;
mod changes;
mod chat;
mod chime;
mod chunks;
mod composer;
mod connect;
mod copy;
mod dom;
mod entry;
mod explorer;
mod files;
mod filetypes;
mod fold;
mod format;
mod header;
mod highlight;
mod icons;
mod keyrow;
mod left;
mod mac;
mod markdown;
mod mascot;
mod mention;
mod opener;
mod panel;
mod picker;
mod previews;
mod push;
mod quick;
mod route;
mod screen;
mod seen;
mod settings;
mod sidebar;
mod signin;
mod state;
mod status;
mod tabbar;
mod tabs;
mod tasks;
mod terminal;
mod terminals;
mod theme;
mod timeline;
mod tools;
mod working;

fn main() {
    console_error_panic_hook::set_once();
    leptos::mount::mount_to_body(app::App);
}
