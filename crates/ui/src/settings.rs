//! Where the daemon is and how to authenticate with it.

use leptos::prelude::document;
use protocol::{DEVICE_TOKEN_PREFIX, WS_BEARER_PREFIX, WS_PROTOCOL};

use crate::dom::storage;

const BASE_KEY: &str = "cockpit.base";
const TOKEN_KEY: &str = "cockpit.token";

/// How each chat runs its prompts, in `localStorage`.
pub mod choices {
    use protocol::{PromptOptions, RunOptions};

    use crate::dom::storage;

    /// What the last prompt was sent with, in any chat.
    const LAST_KEY: &str = "cockpit.options";

    fn key(session: &str) -> String {
        format!("{LAST_KEY}.{session}")
    }

    fn read(key: &str) -> Option<RunOptions> {
        serde_json::from_str(&storage::get(key)?).ok()
    }

    fn write(key: &str, options: &RunOptions) {
        if let Ok(json) = serde_json::to_string(options) {
            storage::set(key, &json);
        }
    }

    /// Without what the daemon does not offer, or no longer: the page could not show it.
    pub fn offered(mut choice: RunOptions, options: &PromptOptions) -> RunOptions {
        choice.fast = false;
        choice
            .model
            .take_if(|model| options.models.iter().all(|m| m.value != *model));
        choice
            .effort
            .take_if(|effort| !options.efforts.contains(effort));
        choice
    }

    pub fn codex(mut choice: RunOptions, models: &[protocol::CodexModel]) -> RunOptions {
        use protocol::CodexModel;
        if CodexModel::selected(models, choice.model.as_deref()).is_none() {
            choice.model = None;
        }
        let selected = CodexModel::selected(models, choice.model.as_deref());
        choice.fast &= selected.is_some_and(|m| m.fast);
        choice
            .effort
            .take_if(|e| !selected.is_some_and(|m| m.efforts.contains(e)));
        choice
    }

    pub fn of(session: &str) -> Option<RunOptions> {
        read(&key(session))
    }

    fn last_key(codex: bool) -> &'static str {
        if codex {
            "cockpit.codex.options"
        } else {
            LAST_KEY
        }
    }

    pub fn last(codex: bool) -> Option<RunOptions> {
        read(last_key(codex))
    }

    pub fn save(session: &str, options: &RunOptions) {
        write(&key(session), options);
    }

    pub fn used(session: &str, options: &RunOptions, codex: bool) {
        save(session, options);
        let mut shared = options.clone();
        shared.ask_first = false;
        write(last_key(codex), &shared);
    }
}

#[derive(Clone, PartialEq, Eq, Default)]
pub struct Settings {
    /// Origin of the daemon without a trailing slash; empty for the page's own origin.
    pub base: String,
    pub token: String,
}

impl Settings {
    pub fn load() -> Self {
        Self {
            base: storage::get(BASE_KEY).unwrap_or_else(published_base),
            token: storage::get(TOKEN_KEY).unwrap_or_default(),
        }
    }

    pub fn save(&self) {
        // The published address is not saved, so that publishing another one takes effect.
        let own = Some(&self.base).filter(|base| **base != published_base());
        storage::set(BASE_KEY, own.map_or("", String::as_str));
        storage::set(TOKEN_KEY, &self.token);
    }

    /// Whether the token is one of this device alone, and not the main one of the Mac.
    pub fn is_device(&self) -> bool {
        self.token.starts_with(DEVICE_TOKEN_PREFIX)
    }

    /// Whether an event of the storage is about the token, which another tab has changed.
    pub fn is_token_event(event: &web_sys::StorageEvent) -> bool {
        event.key().is_none_or(|key| key == TOKEN_KEY)
    }

    pub fn forget_token(&mut self) {
        self.token.clear();
        storage::set(TOKEN_KEY, "");
    }

    /// The daemon origin, given the origin of the page.
    pub fn origin<'a>(&'a self, page: &'a str) -> &'a str {
        if self.base.is_empty() {
            page
        } else {
            &self.base
        }
    }

    pub fn websocket_url(&self, page: &str, path: &str) -> String {
        // "http" becomes "ws", so "https" becomes "wss".
        format!(
            "ws{}{path}",
            self.origin(page).strip_prefix("http").unwrap_or_default()
        )
    }

    pub fn websocket_protocols(&self) -> [String; 2] {
        [
            WS_PROTOCOL.to_owned(),
            format!("{WS_BEARER_PREFIX}{}", self.token),
        ]
    }
}

/// The daemon this page was published for; empty when the daemon serves the page itself.
pub fn published_base() -> String {
    document()
        .query_selector("meta[name='cockpit-daemon']")
        .ok()
        .flatten()
        .and_then(|meta| meta.get_attribute("content"))
        .map(|content| check_published(&content))
        .unwrap_or_default()
}

/// Ignores an address the token must not travel to: only https, or http to this device.
fn check_published(content: &str) -> String {
    Some(content)
        .filter(|content| content.contains("://"))
        .and_then(|content| parse_base(content).ok())
        .filter(|base| {
            base.strip_prefix("http://")
                .is_none_or(|rest| is_loopback(host(rest)))
        })
        .unwrap_or_default()
}

/// Normalises what was typed into the address field. Empty means "same origin".
pub fn parse_base(input: &str) -> Result<String, &'static str> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(String::new());
    }
    let (scheme, rest) = match input.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None if is_loopback(host(input)) => ("http".into(), input),
        None => ("https".into(), input),
    };
    if scheme != "http" && scheme != "https" {
        return Err("Use an address that starts with http:// or https://.");
    }
    let authority = rest.trim_end_matches('/');
    let valid =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']');
    if authority.is_empty() || !authority.chars().all(valid) {
        return Err("Enter only the host and port, for example https://mac.tailnet.ts.net.");
    }
    Ok(format!("{scheme}://{}", authority.to_ascii_lowercase()))
}

/// The token travels as a WebSocket subprotocol, which only allows these characters.
pub fn check_token(token: &str) -> Result<(), &'static str> {
    if token.is_empty() {
        return Err("Enter the access token.");
    }
    let valid = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
    if token.chars().all(valid) {
        Ok(())
    } else {
        Err("The token contains characters it cannot have. Check that it was copied exactly.")
    }
}

fn host(authority: &str) -> &str {
    let authority = authority.split('/').next().unwrap_or("");
    match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    }
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether an origin is the very device the page is on.
pub fn is_this_device(origin: &str) -> bool {
    let authority = origin.split_once("://").map(|(_, rest)| rest);
    authority.is_some_and(|authority| is_loopback(host(authority)))
}

/// Browsers block http requests from an https page unless they go to loopback.
pub fn is_mixed_content(page_origin: &str, base: &str) -> bool {
    page_origin.starts_with("https://")
        && base
            .strip_prefix("http://")
            .is_some_and(|rest| !is_loopback(host(rest)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_that_are_not_offered_are_dropped() {
        use protocol::{ModelOption, PromptOptions, RunOptions};
        let options = PromptOptions {
            claude_manual: false,
            codex_manual: false,
            codex: false,
            models: vec![ModelOption {
                value: "opus".into(),
                label: "Opus".into(),
            }],
            efforts: vec!["low".into()],
            default_model: None,
            default_effort: None,
        };
        let choice = |model: Option<&str>, effort: Option<&str>| RunOptions {
            model: model.map(Into::into),
            effort: effort.map(Into::into),
            plan: true,
            ..Default::default()
        };
        for (chosen, kept) in [
            (choice(None, None), choice(None, None)),
            (
                choice(Some("opus"), Some("low")),
                choice(Some("opus"), Some("low")),
            ),
            (choice(Some("gone"), Some("low")), choice(None, Some("low"))),
            (
                choice(Some("opus"), Some("max")),
                choice(Some("opus"), None),
            ),
        ] {
            assert_eq!(choices::offered(chosen, &options), kept);
        }
    }

    #[test]
    fn bases() {
        assert_eq!(parse_base("  ").unwrap(), "");
        assert_eq!(
            parse_base("https://Mac.ts.net/").unwrap(),
            "https://mac.ts.net"
        );
        assert_eq!(parse_base("mac.ts.net").unwrap(), "https://mac.ts.net");
        assert_eq!(
            parse_base("127.0.0.1:4123").unwrap(),
            "http://127.0.0.1:4123"
        );
        assert_eq!(
            parse_base("http://[::1]:4123").unwrap(),
            "http://[::1]:4123"
        );
        for bad in [
            "ftp://x",
            "javascript:alert(1)",
            "https://",
            "https://u:p@x",
            "https://x/a?b",
            "https://x#y",
        ] {
            assert!(parse_base(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn published_addresses() {
        for (content, base) in [
            ("", ""),
            (" https://Mac.tail1.ts.net/ ", "https://mac.tail1.ts.net"),
            ("http://127.0.0.1:4123", "http://127.0.0.1:4123"),
            ("http://localhost:4123", "http://localhost:4123"),
            ("http://[::1]:4123", "http://[::1]:4123"),
            ("http://mac.tail1.ts.net", ""),
            ("http://100.1.2.3:4123", ""),
            ("http://127.evil.example", ""),
            ("https://u:p@evil.example", ""),
            ("javascript:alert(1)", ""),
            ("mac.tail1.ts.net", ""),
        ] {
            assert_eq!(check_published(content), base, "{content}");
        }
    }

    #[test]
    fn websocket_urls() {
        let mut s = Settings {
            base: String::new(),
            token: "t".into(),
        };
        assert_eq!(
            s.websocket_url("http://127.0.0.1:4123", "/ws/events"),
            "ws://127.0.0.1:4123/ws/events"
        );
        s.base = "https://mac.ts.net".into();
        assert_eq!(
            s.websocket_url("http://x", "/ws/events"),
            "wss://mac.ts.net/ws/events"
        );
        assert_eq!(s.websocket_protocols(), ["cockpit.v1", "bearer.t"]);
    }

    #[test]
    fn mixed_content() {
        assert!(is_mixed_content(
            "https://claude.example",
            "http://100.1.2.3:4123"
        ));
        assert!(is_mixed_content(
            "https://claude.example",
            "http://127.evil.example"
        ));
        assert!(!is_mixed_content(
            "https://claude.example",
            "http://127.0.0.1:4123"
        ));
        assert!(!is_mixed_content(
            "https://claude.example",
            "http://localhost:4123"
        ));
        assert!(!is_mixed_content(
            "https://claude.example",
            "http://[::1]:4123"
        ));
        assert!(!is_mixed_content(
            "https://claude.example",
            "https://mac.ts.net"
        ));
        assert!(!is_mixed_content("https://claude.example", ""));
        assert!(!is_mixed_content(
            "http://127.0.0.1:4123",
            "http://100.1.2.3:4123"
        ));
    }

    #[test]
    fn this_device() {
        for origin in [
            "http://localhost:4123",
            "http://[::1]:1",
            "http://127.0.0.1",
        ] {
            assert!(is_this_device(origin), "{origin}");
        }
        for origin in ["https://mac.ts.net", "http://localhost.example", ""] {
            assert!(!is_this_device(origin), "{origin}");
        }
    }

    #[test]
    fn tokens() {
        assert!(check_token("abcDEF0123456789-_.~").is_ok());
        assert!(check_token("").is_err());
        assert!(check_token("a b").is_err());
        assert!(check_token("abc/def=").is_err());
    }
}

#[test]
fn fast_follows_the_default_and_selected_codex_model() {
    use protocol::{CodexModel, RunOptions};
    let default = CodexModel {
        value: "large".into(),
        label: "Large".into(),
        efforts: vec![],
        default_effort: None,
        is_default: true,
        fast: true,
    };
    let other = CodexModel {
        value: "small".into(),
        label: "Small".into(),
        is_default: false,
        fast: false,
        ..default.clone()
    };
    let models = [other, default];
    let mut choice = RunOptions {
        fast: true,
        ..Default::default()
    };
    assert!(choices::codex(choice.clone(), &models).fast);
    choice.model = Some("small".into());
    assert!(!choices::codex(choice, &models).fast);
}

#[test]
fn changing_codex_model_keeps_only_supported_efforts() {
    use protocol::{CodexModel, RunOptions};
    let model = CodexModel {
        value: "small".into(),
        label: "Small".into(),
        efforts: vec!["low".into()],
        default_effort: None,
        is_default: true,
        fast: false,
    };
    let models = [model];
    let mut choice = RunOptions {
        model: Some("small".into()),
        effort: Some("high".into()),
        plan: true,
        ..Default::default()
    };
    let changed = choices::codex(choice.clone(), &models);
    assert!(changed.effort.is_none() && changed.plan);
    choice.effort = Some("low".into());
    assert_eq!(choices::codex(choice.clone(), &models), choice);
    choice.model = Some("gone".into());
    assert_eq!(choices::codex(choice, &models).model, None);
}
