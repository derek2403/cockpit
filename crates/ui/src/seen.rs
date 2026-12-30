//! Tells the daemon which chat the user has opened, so that it takes the flag of that chat
//! down on all devices. As with unread messages, being on screen is not enough: the user may
//! be elsewhere. Opening the chat counts, and pressing or typing in it.

use leptos::prelude::*;
use protocol::DashboardCommand;
use wasm_bindgen::JsCast;
use web_sys::{Element, KeyboardEvent};

use crate::api::Link;
use crate::dom::listen;
use crate::opener::{Standing, standing};
use crate::state::{Cockpit, Connection};

pub fn report(cockpit: Cockpit, events: StoredValue<Link, LocalStorage>) {
    let chat = Memo::new(move |_| {
        let is_shown = !cockpit.planning() && standing(cockpit) == Standing::Open;
        cockpit
            .route
            .with(|route| route.session.clone().filter(|_| is_shown))
    });
    // What the page returns to by itself after a reload was not opened by anybody.
    let touched = StoredValue::new(false);
    Effect::new(move || {
        let chat = chat.get();
        if touched.get_value() && chat.is_some() {
            cockpit.looked_at.update(|chats| chats.extend(chat));
        }
    });
    let on_press = move |event: &web_sys::Event| {
        touched.set_value(true);
        let target = event.target().and_then(|t| t.dyn_into::<Element>().ok());
        let is_in_chat =
            target.is_some_and(|t| matches!(t.closest(".chat, .composer"), Ok(Some(_))));
        let Some(chat) = chat.get_untracked().filter(|_| is_in_chat) else {
            return;
        };
        let is_flagged = cockpit.sessions.with_untracked(|sessions| {
            let mut list = sessions.value.iter().flatten();
            list.any(|s| s.session_id == chat && s.flag.is_some())
        });
        if is_flagged {
            cockpit.looked_at.update(|chats| chats.push(chat));
        }
    };
    listen(&window(), "pointerdown", move |event| on_press(&event));
    listen(&window(), "keydown", move |event| {
        // Such as the shortcut that leaves for another app.
        let key = event.unchecked_ref::<KeyboardEvent>();
        if !key.meta_key() && !key.ctrl_key() && !key.alt_key() {
            on_press(&event);
        }
    });

    let visible = RwSignal::new(!document().hidden());
    listen(&document(), "visibilitychange", move |_| {
        visible.set(!document().hidden())
    });
    let online = Memo::new(move |_| cockpit.connection.get() == Connection::Online);
    Effect::new(move || {
        if online.get() {
            let session_id = chat.get().filter(|_| visible.get());
            if let Ok(json) = serde_json::to_string(&DashboardCommand::Watching { session_id }) {
                events.with_value(|link| link.send_text(&json));
            }
        }
    });
    Effect::new(move || {
        let chats = cockpit.looked_at.get();
        // Without a connection they wait for the next one.
        if chats.is_empty() || !online.get() {
            return;
        }
        for chat in chats {
            let command = DashboardCommand::Viewing {
                session_id: Some(chat),
            };
            if let Ok(json) = serde_json::to_string(&command) {
                events.with_value(|link| link.send_text(&json));
            }
        }
        cockpit.looked_at.set(vec![]);
    });
}
