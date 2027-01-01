//! Settings from the environment, with an optional `.env` file underneath.

use std::{
    collections::HashMap,
    ffi::OsString,
    fmt,
    net::{IpAddr, SocketAddr},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use axum::http::Uri;
use base64::{Engine, prelude::BASE64_STANDARD};
use protocol::HostKind;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{push, screen, secrets};

const MIN_TOKEN_LEN: usize = 32;
const DEFAULT_BIND: &str = "127.0.0.1:4123";

/// Settings of this daemon; none of them belong in the environment of its children.
const OWN_KEYS: &[&str] = &[
    "AGENT_AUTH_TOKEN",
    "CODEX_BIN",
    "WATCH_ROOT",
    "BIND_ADDR",
    "ALLOWED_ORIGIN",
    "COCKPIT_HOST",
    "COCKPIT_ROLE_FILE",
    "COCKPIT_TAKE_OVER",
    "COCKPIT_PEER_URL",
    "COCKPIT_PEER_KEY",
    "COCKPIT_PEER_SEND_KEY",
    "COCKPIT_PEER_ALERT_MINUTES",
    "COCKPIT_STATE_DIR",
    "COCKPIT_COMMIT_CHECK",
    "UI_DIR",
    "COCKPIT_TERMINAL_KEEP_MINUTES",
    "SCREEN_ADDR",
    "COCKPIT_SPEECH_BIN",
];

/// Adapt daemon messages only. Pass paths, command output and agent replies through unchanged.
pub(crate) fn host_text(host: HostKind, message: impl Into<String>) -> String {
    let text = message.into();
    match host {
        HostKind::Mac => text,
        HostKind::Server => text
            .replace("the Mac", "the server")
            .replace("The Mac", "The server")
            .replace("this Mac", "the server")
            .replace("macOS", "the server"),
    }
}

/// The bearer token. Its `Debug` form never shows the value.
#[derive(Clone)]
pub struct Token(String);

impl Token {
    pub fn parse(raw: &str) -> Result<Self, String> {
        const HINT: &str = "generate one with `openssl rand -hex 32`";
        let lower = raw.to_ascii_lowercase();
        if [
            "replace-with",
            "changeme",
            "change-me",
            "placeholder",
            "your-token",
        ]
        .iter()
        .any(|p| lower.contains(p))
        {
            return Err(format!("AGENT_AUTH_TOKEN is still a placeholder; {HINT}"));
        }
        if raw.len() < MIN_TOKEN_LEN {
            return Err(format!(
                "AGENT_AUTH_TOKEN must have at least {MIN_TOKEN_LEN} characters; {HINT}"
            ));
        }
        // It travels as a WebSocket subprotocol, which must be an HTTP "token".
        if !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        {
            return Err(format!(
                "AGENT_AUTH_TOKEN may only contain letters, digits and !#$%&'*+-.^_`|~; {HINT}"
            ));
        }
        let mut distinct = raw.as_bytes().to_vec();
        distinct.sort_unstable();
        distinct.dedup();
        if distinct.len() < 6 {
            return Err(format!("AGENT_AUTH_TOKEN is too easy to guess; {HINT}"));
        }
        Ok(Self(raw.to_owned()))
    }

    /// For the header of a request to the daemon itself.
    pub fn bearer(&self) -> String {
        format!("Bearer {}", self.0)
    }

    pub fn matches(&self, candidate: &str) -> bool {
        self.0.as_bytes().ct_eq(candidate.as_bytes()).into()
    }

    /// Tells whether the token has changed, without giving it away.
    pub fn fingerprint(&self) -> String {
        BASE64_STANDARD.encode(Sha256::digest(&self.0))
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

#[derive(Debug, Clone)]
pub struct Peer {
    pub url: String,
    pub key: Token,
    pub send_key: Token,
}

impl Peer {
    fn read(get: impl Fn(&str) -> Option<String>, main: &Token) -> Result<Option<Self>, String> {
        let settings = (
            get("COCKPIT_PEER_URL"),
            get("COCKPIT_PEER_KEY"),
            get("COCKPIT_PEER_SEND_KEY"),
        );
        let (url, key, send_key) = match settings {
            (None, None, None) => return Ok(None),
            (Some(url), Some(key), Some(send)) => (url, key, send),
            _ => {
                return Err(
                    "Set COCKPIT_PEER_URL, COCKPIT_PEER_KEY and COCKPIT_PEER_SEND_KEY together"
                        .into(),
                );
            }
        };
        let url = url.trim_end_matches('/');
        if !url.parse::<Uri>().is_ok_and(|uri| {
            matches!(uri.scheme_str(), Some("https" | "http"))
                && uri.host().is_some_and(|h| !h.is_empty())
                && !url.contains(['@', '#', '?'])
                && uri.path() == "/"
        }) {
            return Err("COCKPIT_PEER_URL must be an HTTP or HTTPS origin".into());
        }
        let validate = |name: &str, key: String| {
            if key.len() < MIN_TOKEN_LEN || !key.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(format!(
                    "{name} must have at least {MIN_TOKEN_LEN} visible ASCII characters"
                ));
            }
            if main.matches(&key) {
                return Err(format!("{name} must differ from AGENT_AUTH_TOKEN"));
            }
            Ok(Token(key))
        };
        Ok(Some(Self {
            url: url.into(),
            key: validate("COCKPIT_PEER_KEY", key)?,
            send_key: validate("COCKPIT_PEER_SEND_KEY", send_key)?,
        }))
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub host: HostKind,
    pub role_file: Option<PathBuf>,
    pub take_over: bool,
    pub peer: Option<Peer>,
    /// How long the Mac may be silent before the standby server tells the devices.
    pub peer_alert: crate::host::alert::After,
    /// Canonical.
    pub home: PathBuf,
    /// Canonical.
    pub watch_root: PathBuf,
    /// Canonical as far as it exists.
    pub claude_dir: PathBuf,
    /// The CLI's own state, credentials included: never write to it or show its contents.
    pub claude_json: PathBuf,
    /// Set when `claude_dir` is not the CLI's default and it has to be told.
    pub claude_dir_is_custom: bool,
    pub bind: Vec<SocketAddr>,
    pub token: Token,
    pub allowed_origins: Vec<String>,
    pub codex_bin: Option<PathBuf>,
    pub claude_bin: PathBuf,
    pub permission_mode: Option<String>,
    /// The only `tailscale` to use. Without it the usual places are searched.
    pub tailscale_bin: Option<PathBuf>,
    /// Turns speech into text. The installer puts it beside this program, if it can be built.
    pub speech_bin: Option<PathBuf>,
    /// How long it may take for one recording. Only tests change it.
    pub speech_limit: Duration,
    pub state_dir: PathBuf,
    /// The program that looks for secrets before commits of agents and in terminals, which is
    /// this one. `None` if that is switched off.
    pub commit_checker: Option<PathBuf>,
    /// Where the token was read from.
    pub env_file: Option<PathBuf>,
    pub ui_dir: PathBuf,
    /// How long a terminal lives on without a client.
    pub terminal_keep: Duration,
    /// How long a command in a terminal has to take for its end to be told. Only tests
    /// change it.
    pub terminal_notice_after: Duration,
    /// Screen Sharing of this Mac. Only tests change it, and never to another host.
    pub screen_addr: SocketAddr,
    /// Whether notifications may be sent to this address. Only tests change it.
    pub push_service: fn(&Uri) -> bool,
    /// Free and total bytes of the disk that a folder is on. Only tests change it.
    pub disk: fn(&Path) -> Option<(u64, u64)>,
}

impl Config {
    /// Real environment variables win over the file. Without `env_file`, a `.env` in the
    /// working directory is used if there is one.
    pub fn load(env_file: Option<&Path>) -> Result<Self, String> {
        let cwd = std::env::current_dir().map_err(|e| format!("no working directory: {e}"))?;
        let path = env_file.map_or_else(|| cwd.join(".env"), Path::to_path_buf);
        let is_there = env_file.is_some() || path.exists();
        let file = if is_there {
            read_env_file(&path)?
        } else {
            HashMap::new()
        };
        let mut config = Self::from_lookup(&cwd, |key| {
            std::env::var(key).ok().or_else(|| file.get(key).cloned())
        })?;
        config.env_file = is_there.then(|| cwd.join(path));
        Ok(config)
    }

    pub fn from_lookup(
        cwd: &Path,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let get = |key: &str| {
            lookup(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let home = get("HOME").map(PathBuf::from).ok_or("HOME is not set")?;
        let optional_path = |key: &str| {
            get(key).map(|raw| match raw.strip_prefix("~/") {
                Some(rest) => home.join(rest),
                None => cwd.join(raw),
            })
        };

        let path = |key: &str, default: PathBuf| optional_path(key).unwrap_or(default);
        let watch_root = path("WATCH_ROOT", home.join("Developer"));
        let watch_root = watch_root
            .canonicalize()
            .ok()
            .filter(|p| p.is_dir())
            .ok_or_else(|| format!("WATCH_ROOT {} is not a directory", watch_root.display()))?;

        let default_claude_dir = home.join(".claude");
        let claude_dir = canonical_prefix(&path("CLAUDE_DIR", default_claude_dir.clone()));

        let claude_dir_is_custom = claude_dir != canonical_prefix(&default_claude_dir);

        let token = get("AGENT_AUTH_TOKEN")
            .ok_or("AGENT_AUTH_TOKEN is not set; generate one with `openssl rand -hex 32`")?;

        let token = Token::parse(&token)?;
        let permission_mode = get("CLAUDE_PERMISSION_MODE");
        if permission_mode
            .as_ref()
            .is_some_and(|m| !m.bytes().all(|b| b.is_ascii_alphabetic()))
        {
            return Err("CLAUDE_PERMISSION_MODE must be a single word such as acceptEdits".into());
        }

        Ok(Self {
            host: match get("COCKPIT_HOST").as_deref() {
                None | Some("mac") => HostKind::Mac,
                Some("server") => HostKind::Server,
                Some(_) => return Err("COCKPIT_HOST must be mac or server".into()),
            },
            take_over: get("COCKPIT_TAKE_OVER").as_deref() == Some("on"),
            role_file: optional_path("COCKPIT_ROLE_FILE"),
            home: canonical_prefix(&home),
            watch_root,
            // Beside the default directory, but inside one set with CLAUDE_CONFIG_DIR.
            claude_json: if claude_dir_is_custom {
                claude_dir.join(".claude.json")
            } else {
                home.join(".claude.json")
            },
            claude_dir_is_custom,
            claude_dir,
            bind: parse_bind(get("BIND_ADDR").as_deref().unwrap_or(DEFAULT_BIND))?,
            peer_alert: crate::host::alert::After::parse(
                get("COCKPIT_PEER_ALERT_MINUTES").as_deref(),
            )?,
            peer: Peer::read(get, &token)?,
            token,
            allowed_origins: parse_origins(get("ALLOWED_ORIGIN").as_deref().unwrap_or(""))?,
            codex_bin: find_executable(
                Some(get("CODEX_BIN").unwrap_or_else(|| "codex".into())),
                get("PATH"),
                &home,
                cwd,
            )
            .ok(),
            claude_bin: find_executable(get("CLAUDE_BIN"), get("PATH"), &home, cwd)?,
            permission_mode,
            tailscale_bin: get("TAILSCALE_BIN").map(|bin| cwd.join(bin)),
            speech_bin: optional_path("COCKPIT_SPEECH_BIN").or_else(|| {
                let own = std::env::current_exe().ok()?;
                Some(own.with_file_name("cockpit-speech"))
            }),
            // Ten minutes of speech take a few seconds.
            speech_limit: Duration::from_secs(120),
            state_dir: path("COCKPIT_STATE_DIR", home.join(".cockpit")),
            commit_checker: match get(secrets::SWITCH).as_deref() {
                None | Some("on") => std::env::current_exe().ok(),
                Some("off") => None,
                Some(_) => return Err("COCKPIT_COMMIT_CHECK must be on or off".into()),
            },
            env_file: None,
            ui_dir: path("UI_DIR", cwd.join("dist")),
            terminal_keep: parse_keep(get("COCKPIT_TERMINAL_KEEP_MINUTES").as_deref())?,
            terminal_notice_after: Duration::from_secs(30),
            screen_addr: parse_screen(get("SCREEN_ADDR").as_deref())?,
            push_service: push::is_known_service,
            disk: crate::mac::disk,
        })
    }

    pub(crate) fn is_peer_key(&self, token: &str) -> bool {
        self.peer
            .as_ref()
            .is_some_and(|peer| peer.key.matches(token) || peer.send_key.matches(token))
    }

    pub fn projects_dir(&self) -> PathBuf {
        self.claude_dir.join("projects")
    }

    pub fn codex_home(&self) -> PathBuf {
        let home = std::env::var_os("CODEX_HOME").map(PathBuf::from);
        canonical_prefix(&home.unwrap_or_else(|| self.home.join(".codex")))
    }

    pub fn live_sessions_dir(&self) -> PathBuf {
        self.claude_dir.join("sessions")
    }
}

/// What the permission hook needs to reach the daemon.
pub struct HookAccess {
    pub address: SocketAddr,
    pub token: Token,
    /// Claude Code's directory, if it is not the usual one.
    pub claude_dir: Option<PathBuf>,
}

impl HookAccess {
    /// Only from the file: the environment of a hook belongs to the project it runs in, which
    /// must not choose where the token goes. The address is a loopback one for the same
    /// reason.
    pub fn load(env_file: &Path) -> Result<Self, String> {
        let file = read_env_file(env_file)?;
        let get = |key: &str| {
            let value = file.get(key).map(|v| v.trim().to_owned());
            value.filter(|v| !v.is_empty())
        };
        let token = get("AGENT_AUTH_TOKEN").ok_or("AGENT_AUTH_TOKEN is not in the file")?;
        let bind = parse_bind(get("BIND_ADDR").as_deref().unwrap_or(DEFAULT_BIND))?;
        let mut bind = bind.into_iter();
        Ok(Self {
            address: bind
                .find(|address| address.ip().is_loopback())
                .ok_or("BIND_ADDR has no loopback address, which the hook needs")?,
            token: Token::parse(&token)?,
            claude_dir: get("CLAUDE_DIR").map(PathBuf::from),
        })
    }
}

/// Inherited variables that must not reach `claude` or a terminal: a Claude session's own
/// markers (a nested CLI misbehaves with them) and this daemon's settings and secret.
pub fn scrubbed_env() -> Vec<OsString> {
    std::env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| {
            key.as_encoded_bytes().starts_with(b"CLAUDE") || OWN_KEYS.iter().any(|own| key == own)
        })
        .collect()
}

fn read_env_file(path: &Path) -> Result<HashMap<String, String>, String> {
    let fail = |e: &dyn fmt::Display| format!("cannot read {}: {e}", path.display());
    // dotenvy quotes the offending line in parse errors, and that line may hold the token.
    let vars = dotenvy::from_path_iter(path)
        .map_err(|e| fail(&e))?
        .collect::<Result<HashMap<_, _>, _>>()
        .map_err(|e| match e {
            dotenvy::Error::LineParse(..) => fail(&"a line is not KEY=value"),
            other => fail(&other),
        })?;
    let mode = std::fs::metadata(path)
        .map_err(|e| fail(&e))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 && vars.contains_key("AGENT_AUTH_TOKEN") {
        tracing::warn!(
            "{} holds the token but others can read it; chmod 600 it",
            path.display()
        );
    }
    Ok(vars)
}

fn parse_bind(raw: &str) -> Result<Vec<SocketAddr>, String> {
    let mut addrs = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let addr: SocketAddr = part
            .parse()
            .map_err(|_| format!("BIND_ADDR: {part:?} is not an ip:port"))?;
        if !is_private(addr.ip()) {
            return Err(format!(
                "BIND_ADDR: refusing {addr}; only loopback, private (RFC 1918) and Tailscale \
                 addresses are allowed"
            ));
        }
        if !addrs.contains(&addr) {
            addrs.push(addr);
        }
    }
    if addrs.is_empty() {
        return Err("BIND_ADDR is empty".into());
    }
    Ok(addrs)
}

fn is_private(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback() || ip.is_private() || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(ip) => ip.is_loopback() || matches!(ip.segments(), [0xfd7a, 0x115c, 0xa1e0, ..]),
    }
}

fn parse_origins(raw: &str) -> Result<Vec<String>, String> {
    raw.split(',')
        .map(|o| o.trim().trim_end_matches('/'))
        .filter(|o| !o.is_empty())
        .map(|origin| {
            let host = origin
                .strip_prefix("https://")
                .or_else(|| origin.strip_prefix("http://"));
            match host {
                Some(host)
                    if !host.is_empty()
                        && host
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-.:[]".contains(&b)) =>
                {
                    Ok(origin.to_ascii_lowercase())
                }
                _ => Err(format!(
                    "ALLOWED_ORIGIN: {origin:?} is not an origin such as https://cockpit.example.com"
                )),
            }
        })
        .collect()
}

fn parse_screen(raw: Option<&str>) -> Result<SocketAddr, String> {
    raw.map_or(Some(screen::ADDRESS), |raw| raw.parse().ok())
        .filter(|address| address.ip().is_loopback())
        .ok_or_else(|| "SCREEN_ADDR must be a loopback ip:port".into())
}

/// Minutes, possibly with a fraction.
fn parse_keep(raw: Option<&str>) -> Result<Duration, String> {
    const DEFAULT: f64 = 30.0;
    const MAX: f64 = 7.0 * 24.0 * 60.0;
    raw.map_or(Some(DEFAULT), |raw| raw.parse().ok())
        .filter(|minutes| (0.0..=MAX).contains(minutes))
        .map(|minutes| Duration::from_secs_f64(minutes * 60.0))
        .ok_or_else(|| {
            format!("COCKPIT_TERMINAL_KEEP_MINUTES must be a number of minutes from 0 to {MAX}")
        })
}

fn find_executable(
    configured: Option<String>,
    path: Option<String>,
    home: &Path,
    cwd: &Path,
) -> Result<PathBuf, String> {
    let name = configured.as_deref().unwrap_or("claude");
    if name.contains('/') {
        let bin = match name.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => cwd.join(name),
        };
        return if is_executable(&bin) {
            Ok(bin)
        } else {
            Err(format!(
                "CLAUDE_BIN {} is not an executable file",
                bin.display()
            ))
        };
    }
    let path = path.unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|bin| is_executable(bin))
        .ok_or_else(|| {
            format!(
                "{name:?} was not found on PATH ({path}). Set CLAUDE_BIN to its absolute path, \
                 as printed by `which claude`; launchd starts programs with a minimal PATH"
            )
        })
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Canonicalizes the part that exists, since FSEvents reports canonical paths and the
/// directory may only be created later.
pub(crate) fn canonical_prefix(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => canonical_prefix(parent).join(name),
        _ => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_host() {
        let dir = tempfile::tempdir().unwrap();
        let read = |host: Option<&str>| {
            Config::from_lookup(dir.path(), |key| match key {
                "HOME" | "WATCH_ROOT" => Some(dir.path().display().to_string()),
                "CLAUDE_BIN" => Some("/bin/sh".into()),
                "AGENT_AUTH_TOKEN" => Some("test-0123456789".repeat(3)),
                "COCKPIT_HOST" => host.map(str::to_owned),
                _ => None,
            })
            .map(|config| config.host)
        };
        assert_eq!(read(None).unwrap(), HostKind::Mac);
        assert_eq!(read(Some("mac")).unwrap(), HostKind::Mac);
        assert_eq!(read(Some("server")).unwrap(), HostKind::Server);
        assert!(read(Some("other")).unwrap_err().contains("COCKPIT_HOST"));
    }

    #[test]
    fn peer_settings_are_optional_complete_and_separate_from_dashboard_access() {
        let main = "test-dashboard-token-0123456789abcdef";
        let token = Token::parse(main).unwrap();
        let settings = |url: &str, key: &str, send: &str| {
            Peer::read(
                |name| {
                    let value = match name {
                        "COCKPIT_PEER_URL" => url,
                        "COCKPIT_PEER_KEY" => key,
                        "COCKPIT_PEER_SEND_KEY" => send,
                        _ => unreachable!(),
                    };
                    (!value.is_empty()).then(|| value.to_owned())
                },
                &token,
            )
        };
        let url = "https://standby.example/";
        let key = "a".repeat(32);
        let send = "b".repeat(32);
        assert!(settings("", "", "").unwrap().is_none());
        for bad in ["", &key[..31], main, "invalid key with whitespace inside"] {
            assert!(settings(url, bad, &send).is_err());
            assert!(settings(url, &key, bad).is_err());
        }
        for bad in [
            "",
            "file:///tmp",
            "https://me@host",
            "https://host/path",
            "https://host?query",
        ] {
            assert!(settings(bad, &key, &send).is_err());
        }
        let peer = settings(url, &key, &send).unwrap().unwrap();
        assert_eq!(peer.url, "https://standby.example");
        assert!(!format!("{peer:?}").contains(&key));
        assert!(!format!("{peer:?}").contains(&send));
    }

    #[test]
    fn only_private_addresses_bind() {
        for ok in [
            "127.0.0.1:1",
            "10.1.2.3:1",
            "172.16.0.1:1",
            "192.168.1.1:1",
            "100.64.0.1:1",
            "100.127.255.254:1",
            "[::1]:1",
            "[fd7a:115c:a1e0::1]:1",
            "127.0.0.1:1, 100.100.1.1:1",
        ] {
            assert!(parse_bind(ok).is_ok(), "{ok}");
        }
        for bad in [
            "0.0.0.0:1",
            "[::]:1",
            "8.8.8.8:1",
            "172.32.0.1:1",
            "100.63.0.1:1",
            "100.128.0.1:1",
            "[fd7a:115c:a1e1::1]:1",
            "[fe80::1]:1",
            "127.0.0.1:1,0.0.0.0:1",
            "localhost:1",
            "",
        ] {
            assert!(parse_bind(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn weak_tokens_are_refused() {
        assert!(Token::parse("short").is_err());
        assert!(Token::parse("replace-with-long-random-secret-0123456789").is_err());
        assert!(Token::parse(&"a".repeat(64)).is_err());
        assert!(Token::parse("0123456789abcdef0123456789abcde/").is_err());
        let token = Token::parse("0123456789abcdef0123456789abcdef").unwrap();
        assert!(token.matches("0123456789abcdef0123456789abcdef"));
        assert!(!token.matches("0123456789abcdef0123456789abcdeF"));
        assert!(!token.matches(""));
        assert!(!format!("{token:?}").contains("0123"));
    }

    #[test]
    fn origins_are_exact() {
        assert_eq!(
            parse_origins("https://a.example, http://localhost:8080/").unwrap(),
            ["https://a.example", "http://localhost:8080"]
        );
        assert!(parse_origins("*").is_err());
        assert!(parse_origins("https://a.example/path").is_err());
    }

    #[test]
    fn the_screen_is_this_macs_own() {
        assert_eq!(parse_screen(None).unwrap().to_string(), "127.0.0.1:5900");
        assert!(parse_screen(Some("127.0.0.1:1")).is_ok());
        for bad in ["100.64.0.1:5900", "0.0.0.0:5900", "localhost:5900", "x"] {
            assert!(parse_screen(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn terminal_keep_time() {
        assert_eq!(parse_keep(None), Ok(Duration::from_secs(1800)));
        assert_eq!(parse_keep(Some("0")), Ok(Duration::ZERO));
        assert_eq!(parse_keep(Some("0.5")), Ok(Duration::from_secs(30)));
        for bad in ["-1", "NaN", "inf", "1e9", "30m"] {
            assert!(parse_keep(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn missing_claude_is_explained() {
        let err = find_executable(
            None,
            Some("/nonexistent".into()),
            Path::new("/"),
            Path::new("/"),
        );
        assert!(err.unwrap_err().contains("CLAUDE_BIN"));
    }
}
