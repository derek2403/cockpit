//! Tells the daemon which chat is visible here, so that it takes the flag of that chat down
//! on all devices, or raises none.

use leptos::prelude::*;
use protocol::DashboardCommand;

use crate::api::Link;
use crate::dom::{is_hidden, listen};
use crate::opener::{Standing, standing};
use crate::state::{Cockpit, Connection};

pub fn report(cockpit: Cockpit, events: StoredValue<Link, LocalStorage>) {
    let visible = RwSignal::new(!is_hidden());
    listen(&document(), "visibilitychange", move |_| {
        visible.set(!is_hidden());
    });
    let chat = Memo::new(move |_| {
        let is_shown = visible.get() && standing(cockpit) == Standing::Open;
        cockpit
            .route
            .with(|route| route.session.clone().filter(|_| is_shown))
    });
    let online = Memo::new(move |_| cockpit.connection.get() == Connection::Online);
    Effect::new(move || {
        let command = DashboardCommand::Viewing {
            session_id: chat.get(),
        };
        // The daemon forgets it along with the socket.
        if online.get()
            && let Ok(json) = serde_json::to_string(&command)
        {
            events.with_value(|link| link.send_text(&json));
        }
    });
}
