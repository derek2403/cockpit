//! One daemon per page. Resolve it before mounting even the sign-in screen.
use std::cell::Cell;

use protocol::{Health, HostKind};

use crate::{
    api,
    dom::{page_origin, storage},
    settings::Settings,
};

thread_local! {
    static KIND: Cell<HostKind> = const { Cell::new(HostKind::Mac) };
}

pub fn is_mac() -> bool {
    KIND.get() == HostKind::Mac
}

pub struct Labels {
    pub name: &'static str,
    pub subject: &'static str,
    pub title: &'static str,
    pub this: &'static str,
    pub yours: &'static str,
    pub possessive: &'static str,
    pub connection_check: &'static str,
    pub example: &'static str,
    pub files: &'static str,
}

pub const fn labels(kind: HostKind) -> Labels {
    match kind {
        HostKind::Mac => Labels {
            name: "the Mac",
            subject: "The Mac",
            title: "Mac",
            this: "this Mac",
            yours: "your Mac",
            possessive: "Your Mac",
            connection_check: "the Mac is awake with cockpit running",
            example: "https://mac.tailnet.ts.net",
            files: "Files on the Mac",
        },
        HostKind::Server => Labels {
            name: "the server",
            subject: "The server",
            title: "Server",
            this: "the server",
            yours: "the server",
            possessive: "Your server",
            connection_check: "cockpit is running on the server",
            example: "https://server.tailnet.ts.net",
            files: "Files on the server",
        },
    }
}

pub fn current() -> Labels {
    labels(KIND.get())
}

pub fn select(kind: HostKind) {
    KIND.set(kind);
}

/// A separately published page may connect to different hosts. Remember each
/// origin independently so a lost connection still names the right machine.
pub async fn detect(settings: &Settings) -> HostKind {
    let origin = page_origin();
    let key = format!("cockpit.host.{}", settings.origin(&origin));
    match api::health(settings).await {
        Ok(Health { host, .. }) => {
            storage::set(
                &key,
                if host == HostKind::Server {
                    "server"
                } else {
                    "mac"
                },
            );
            host
        }
        Err(_)
            if settings.origin(&origin) == origin
                && leptos::prelude::document()
                    .query_selector("meta[name='cockpit-host'][content='server']")
                    .ok()
                    .flatten()
                    .is_some() =>
        {
            HostKind::Server
        }
        Err(_) if storage::get(&key).as_deref() == Some("server") => HostKind::Server,
        Err(_) => HostKind::Mac,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_and_errors_follow_the_selected_daemon() {
        for (kind, label, heading) in [
            (HostKind::Server, "the server", "Server"),
            (HostKind::Mac, "the Mac", "Mac"),
        ] {
            select(kind);
            assert_eq!(current().name, label);
            assert_eq!(current().title, heading);
            assert_eq!(
                api::Failure::Unreachable.message(),
                format!("{} did not answer.", current().subject)
            );
            assert_eq!(is_mac(), kind == HostKind::Mac);
        }
    }
}
