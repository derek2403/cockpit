//! Showing and sending files. A page cannot give `<video>` or a download the token, so it
//! gets a ticket: a random address for one file that ends by itself.
//!
//! Nothing from here may run as a page of the app, which could then use the shell. Only what
//! begins like one of a few pictures, videos and sounds is named as such; the rest is bytes
//! to be saved.
//!
//! A page is the exception, if asked for as one. Its policy puts it into a sandbox, so that it
//! has an origin of its own wherever it is opened: its scripts run, but reach neither the app
//! nor the token, and can read nothing from the daemon.

use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{
    Json,
    body::Body,
    extract::{self, Extension, Query, State, rejection::JsonRejection, rejection::QueryRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use protocol::{FileContent, FilePreview, FileTicket, ImageKind, TicketRequest, is_page};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use super::{Area, SLOTS, WORKBOOKS, failed, json, missing, work, work_in};
use crate::{
    auth::Access,
    routes::{ApiFailure, Reply, parsed},
    server::Connection,
    state::{Shared, lock, millis},
};

/// The page renews the ticket of what it shows; a download only has to begin in time.
const TICKET_LIFE: Duration = Duration::from_secs(10 * 60);
const MAX_TICKETS: usize = 500;
const PREVIEW: usize = 512 << 10;
const CHUNK: usize = 128 << 10;
/// Goes after a page. Other sites do not open in a frame, so links to them get a tab.
const PAGE_END: &str = r#"
<script>addEventListener("click",e=>{const a=e.target.closest?.("a[href]");if(a&&/^(https?:)?\/\//i.test(a.getAttribute("href"))){a.target="_blank";a.rel="noopener"}},true)</script>
"#;

// ---------------------------------------------------------------- tickets

#[derive(Default)]
pub struct Tickets(Mutex<HashMap<Uuid, Ticket>>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Show,
    Save,
    Page,
}

/// Marks a response that may be shown in a frame of the app.
#[derive(Clone)]
pub struct Framed;

#[derive(Clone)]
struct Ticket {
    /// Real, and checked again at each use.
    path: PathBuf,
    purpose: Purpose,
    /// Whose it is. It ends when that device is signed out.
    access: Access,
    ends: Instant,
}

impl Tickets {
    fn issue(
        &self,
        path: PathBuf,
        purpose: Purpose,
        access: Access,
        renew: Option<Uuid>,
        now: Instant,
    ) -> Uuid {
        let mut tickets = lock(&self.0);
        tickets.retain(|_, ticket| ticket.ends > now);
        let ends = now + TICKET_LIFE;
        if let Some(id) = renew
            && let Some(ticket) = tickets.get_mut(&id)
            && (&ticket.path, ticket.purpose, ticket.access) == (&path, purpose, access)
        {
            ticket.ends = ends;
            return id;
        }
        if tickets.len() >= MAX_TICKETS
            && let Some(first) = tickets
                .iter()
                .min_by_key(|(_, t)| t.ends)
                .map(|(id, _)| *id)
        {
            tickets.remove(&first);
        }
        let id = Uuid::new_v4();
        let ticket = Ticket {
            path,
            purpose,
            access,
            ends,
        };
        tickets.insert(id, ticket);
        id
    }

    fn find(&self, id: &str, now: Instant) -> Option<Ticket> {
        let id = Uuid::parse_str(id).ok()?;
        let ticket = lock(&self.0).get(&id).cloned();
        ticket.filter(|ticket| ticket.ends > now)
    }
}

/// `POST /api/files/ticket`
pub async fn ticket(
    State(state): State<Shared>,
    Extension(access): Extension<Access>,
    body: Result<Json<TicketRequest>, JsonRejection>,
) -> Reply<FileTicket> {
    let wanted = json(body)?;
    work(move || {
        let path = Area::new(&state).readable(Path::new(&wanted.path))?;
        open(&path)?;
        let purpose = match wanted {
            TicketRequest { download: true, .. } => Purpose::Save,
            TicketRequest { page: true, .. } if is_page(&path.to_string_lossy()) => Purpose::Page,
            _ => Purpose::Show,
        };
        let renew = wanted.renew.as_deref();
        let renew = renew.and_then(|url| Uuid::parse_str(url.strip_prefix("/files/")?).ok());
        let now = Instant::now();
        let id = state.tickets.issue(path, purpose, access, renew, now);
        Ok(Json(FileTicket {
            url: format!("/files/{id}"),
            page: purpose == Purpose::Page,
        }))
    })
    .await
}

// ---------------------------------------------------------------- reading

/// Opens a real path. Not one with a link in it, which can only have appeared since, and
/// nothing but a file: opening a pipe would wait for its other end.
pub(super) fn open(path: &Path) -> Result<(File, std::fs::Metadata), ApiFailure> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| failed(&e))?;
    let meta = file.metadata().map_err(|e| failed(&e))?;
    if !meta.is_file() {
        return Err(missing());
    }
    Ok((file, meta))
}

fn head(file: &File) -> io::Result<Vec<u8>> {
    let mut head = vec![0; 16];
    let len = file.read_at(&mut head, 0)?;
    head.truncate(len);
    Ok(head)
}

/// The media type of what a browser may show, and nothing else.
fn sniff(head: &[u8]) -> Option<(FileContent, &'static str)> {
    if let Some(kind) = ImageKind::sniff(head) {
        return Some((FileContent::Image, kind.mime()));
    }
    let brand = head.get(4..8).filter(|tag| tag == b"ftyp");
    match brand.and_then(|_| head.get(8..12)) {
        Some(b"M4A " | b"M4B ") => return Some((FileContent::Audio, "audio/mp4")),
        Some(b"qt  ") => return Some((FileContent::Video, "video/quicktime")),
        Some(b"avc1" | b"mp41" | b"mp42" | b"M4V " | b"M4VH" | b"MSNV" | b"dash") => {
            return Some((FileContent::Video, "video/mp4"));
        }
        Some([b'i', b's', b'o', _] | [b'3', b'g', ..]) => {
            return Some((FileContent::Video, "video/mp4"));
        }
        _ => {}
    }
    match head {
        // Layer III of MPEG 1, 2 or 2.5, with or without tags in front.
        [b'I', b'D', b'3', ..] | [0xff, 0xe2 | 0xe3 | 0xf2 | 0xf3 | 0xfa | 0xfb, ..] => {
            Some((FileContent::Audio, "audio/mpeg"))
        }
        _ => None,
    }
}

/// Sent as bytes to be saved nonetheless: the app draws it by itself.
fn is_pdf(head: &[u8]) -> bool {
    head.starts_with(b"%PDF-")
}

/// The text at the beginning of a file, or `None` if it does not look like text.
fn text(mut bytes: Vec<u8>, cut: bool) -> Option<String> {
    let is_odd = |b: &u8| b.is_ascii_control() && !b"\t\n\r\x08\x0c\x1b".contains(b);
    if is_pdf(&bytes) || bytes.iter().any(is_odd) {
        return None;
    }
    if cut {
        // Not half a character at the end.
        let end = bytes.len();
        let start = (end.saturating_sub(4)..end)
            .rev()
            .find(|&i| bytes[i] & 0xc0 != 0x80);
        if let Some(start) = start.filter(|&i| std::str::from_utf8(&bytes[i..]).is_err()) {
            bytes.truncate(start);
        }
    }
    let text = String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    Some(
        text.strip_prefix('\u{feff}')
            .map_or(text.clone(), str::to_owned),
    )
}

#[derive(Deserialize)]
pub struct PreviewQuery {
    path: PathBuf,
}

/// `GET /api/files/preview`
pub async fn preview(
    State(state): State<Shared>,
    query: Result<Query<PreviewQuery>, QueryRejection>,
) -> Reply<FilePreview> {
    let PreviewQuery { path } = parsed(query)?;
    let slots = match super::sheets::is_workbook(&path) {
        true => &WORKBOOKS,
        false => &SLOTS,
    };
    work_in(slots, move || {
        let (file, meta) = open(&Area::new(&state).readable(&path)?)?;
        let known = sniff(&head(&file).map_err(|e| failed(&e))?);
        let content = match known {
            Some((content, _)) => content,
            None if is_pdf(&head(&file).map_err(|e| failed(&e))?) => FileContent::Pdf,
            None if super::sheets::is_workbook(&path) => {
                super::sheets::read(&file, meta.len()).unwrap_or(FileContent::Other)
            }
            None => {
                let mut start = Vec::new();
                let mut limited = (&file).take(PREVIEW as u64);
                limited.read_to_end(&mut start).map_err(|e| failed(&e))?;
                let cut = meta.len() > start.len() as u64;
                text(start, cut).map_or(FileContent::Other, |text| FileContent::Text { text, cut })
            }
        };
        Ok(Json(FilePreview {
            size: meta.len(),
            modified_ms: meta.modified().map_or(0, millis),
            content,
        }))
    })
    .await
}

// ---------------------------------------------------------------- sending

#[derive(Debug, PartialEq)]
enum Part {
    All,
    /// First and last byte.
    Bytes(u64, u64),
    Impossible,
}

/// What a `Range` header asks for. Several ranges at once get the whole file, as allowed.
fn part(range: Option<&str>, len: u64) -> Part {
    let Some((first, last)) = range
        .and_then(|range| range.trim().strip_prefix("bytes="))
        .filter(|range| !range.contains(','))
        .and_then(|range| range.trim().split_once('-'))
    else {
        return Part::All;
    };
    let number = |text: &str| {
        let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| text.parse::<u64>().unwrap_or(u64::MAX))
    };
    match (number(first), number(last)) {
        (Some(first), None) if last.is_empty() => match first < len {
            true => Part::Bytes(first, len - 1),
            false => Part::Impossible,
        },
        (Some(first), Some(last)) if first <= last => match first < len {
            true => Part::Bytes(first, last.min(len - 1)),
            false => Part::Impossible,
        },
        // The last so many bytes.
        (None, Some(count)) if first.is_empty() => match count.min(len) {
            0 => Part::Impossible,
            count => Part::Bytes(len - count, len - 1),
        },
        _ => Part::All,
    }
}

/// What a page may do: run its scripts and load what it needs from the web, as many reports do
/// with charts and fonts. Forms work for its scripts but are sent nowhere.
fn page_policy(origins: &[String]) -> String {
    let origins: String = origins.iter().map(|origin| format!(" {origin}")).collect();
    format!(
        "sandbox allow-scripts allow-forms allow-popups allow-popups-to-escape-sandbox; \
         default-src https: data: blob: 'unsafe-inline' 'unsafe-eval'; object-src 'none'; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'self'{origins}"
    )
}

/// All of it at once: nobody asks for parts of a page.
fn page(file: File, len: u64, origins: &[String]) -> Response {
    let reader = tokio::fs::File::from_std(file).take(len);
    let reader = reader.chain(PAGE_END.as_bytes());
    let body = Body::from_stream(ReaderStream::with_capacity(reader, CHUNK));
    let mut res = body.into_response();
    res.extensions_mut().insert(Framed);
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from(len + PAGE_END.len() as u64),
    );
    // Without it, `harden` sets one that lets nothing load and nobody frame it.
    if let Ok(policy) = HeaderValue::from_str(&page_policy(origins)) {
        headers.insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    res
}

fn disposition(path: &Path, download: bool) -> String {
    let kind = if download { "attachment" } else { "inline" };
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let plain: String = name
        .chars()
        .map(|c| match c {
            '"' | '\\' | '%' => '_',
            c if c.is_ascii_graphic() || c == ' ' => c,
            _ => '_',
        })
        .collect();
    let encoded: String = name
        .bytes()
        .map(|b| match b {
            b if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect();
    format!("{kind}; filename=\"{plain}\"; filename*=UTF-8''{encoded}")
}

/// `GET /files/{ticket}`, which needs no token.
pub async fn serve(
    State(state): State<Shared>,
    connection: Option<Extension<Connection>>,
    extract::Path(id): extract::Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiFailure> {
    let ended = || {
        ApiFailure(
            StatusCode::NOT_FOUND,
            "This link has ended. Open the file again in cockpit.".into(),
        )
    };
    let ticket = state.tickets.find(&id, Instant::now()).ok_or_else(ended)?;
    let connection = connection.map(|Extension(connection)| connection);
    if let Access::Device(id) = ticket.access
        && !state.devices.admit(id, connection.as_ref())
    {
        return Err(ended());
    }
    if let Some(connection) = connection {
        connection.authenticated(&state.guests);
    }
    let get = |name| {
        headers
            .get(name)
            .and_then(|v: &HeaderValue| v.to_str().ok())
    };
    let (range, if_range) = (
        get(header::RANGE).map(str::to_owned),
        get(header::IF_RANGE).map(str::to_owned),
    );
    work(move || {
        let path = Area::new(&state).readable(&ticket.path)?;
        if path != ticket.path {
            return Err(ended());
        }
        let (mut file, meta) = open(&path)?;
        if ticket.purpose == Purpose::Page {
            return Ok(page(file, meta.len(), &state.config.allowed_origins));
        }
        let known = sniff(&head(&file).map_err(|e| failed(&e))?);
        let mime = known.as_ref().map_or("application/octet-stream", |k| k.1);
        let modified = meta.modified().map_or(0, millis);
        let tag = format!("\"{:x}-{modified:x}\"", meta.len());
        // The rest of a file that has changed would not fit to what the client has.
        let range = range.filter(|_| if_range.is_none_or(|known| known == tag));
        let len = meta.len();
        let (status, first, count) = match part(range.as_deref(), len) {
            Part::All => (StatusCode::OK, 0, len),
            Part::Bytes(first, last) => (StatusCode::PARTIAL_CONTENT, first, last - first + 1),
            Part::Impossible => (StatusCode::RANGE_NOT_SATISFIABLE, 0, 0),
        };
        file.seek(SeekFrom::Start(first)).map_err(|e| failed(&e))?;
        let reader = tokio::fs::File::from_std(file).take(count);
        let body = Body::from_stream(ReaderStream::with_capacity(reader, CHUNK));

        let mut res = (status, body).into_response();
        let mut set = |name, value: String| {
            if let Ok(value) = HeaderValue::from_str(&value) {
                res.headers_mut().insert(name, value);
            }
        };
        set(header::CONTENT_TYPE, mime.into());
        set(header::CONTENT_LENGTH, count.to_string());
        set(header::ACCEPT_RANGES, "bytes".into());
        set(header::ETAG, tag);
        match status {
            StatusCode::PARTIAL_CONTENT => {
                let last = first + count - 1;
                set(header::CONTENT_RANGE, format!("bytes {first}-{last}/{len}"));
            }
            StatusCode::RANGE_NOT_SATISFIABLE => {
                set(header::CONTENT_RANGE, format!("bytes */{len}"));
            }
            _ => {}
        }
        let download = ticket.purpose == Purpose::Save || known.is_none();
        set(header::CONTENT_DISPOSITION, disposition(&path, download));
        Ok(res)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_end() {
        let (tickets, now) = (Tickets::default(), Instant::now());
        let (a, b) = (PathBuf::from("/a"), PathBuf::from("/b"));
        let first = tickets.issue(a.clone(), Purpose::Show, Access::Main, None, now);
        let id = first.to_string();
        let soon = now + TICKET_LIFE - Duration::from_secs(1);
        let late = now + TICKET_LIFE;
        // Good for many requests, as a player makes them, but only for a while.
        for _ in 0..3 {
            assert_eq!(tickets.find(&id, soon).unwrap().path, a);
        }
        assert!(tickets.find(&id, late).is_none());
        // Not for another file, nor for another use of this one.
        assert_ne!(
            tickets.issue(b, Purpose::Show, Access::Main, Some(first), soon),
            first
        );
        assert_ne!(
            tickets.issue(a.clone(), Purpose::Save, Access::Main, Some(first), soon),
            first
        );
        assert_ne!(
            tickets.issue(a.clone(), Purpose::Page, Access::Main, Some(first), soon),
            first
        );
        assert_eq!(
            tickets.issue(a.clone(), Purpose::Show, Access::Main, Some(first), soon),
            first
        );
        assert!(tickets.find(&id, late).is_some());
        // Nor for another device.
        let other = Access::Device(Uuid::new_v4());
        assert_ne!(
            tickets.issue(a.clone(), Purpose::Show, other, Some(first), soon),
            first
        );
        // Nothing brings one back.
        let end = soon + TICKET_LIFE;
        assert_ne!(
            tickets.issue(a.clone(), Purpose::Show, Access::Main, Some(first), end),
            first
        );
        assert!(tickets.find(&id, end).is_none());
        for _ in 0..2 * MAX_TICKETS {
            tickets.issue(a.clone(), Purpose::Show, Access::Main, None, end);
        }
        assert_eq!(lock(&tickets.0).len(), MAX_TICKETS);
    }

    #[test]
    fn ranges() {
        for (range, expected) in [
            ("bytes=0-1", Part::Bytes(0, 1)),
            ("bytes=5-", Part::Bytes(5, 9)),
            ("bytes=5-99", Part::Bytes(5, 9)),
            ("bytes=-3", Part::Bytes(7, 9)),
            ("bytes=-99", Part::Bytes(0, 9)),
            ("bytes=9-9", Part::Bytes(9, 9)),
            ("bytes=10-", Part::Impossible),
            ("bytes=99999999999999999999-", Part::Impossible),
            ("bytes=-0", Part::Impossible),
            ("bytes=5-2", Part::All),
            ("bytes=0-1,3-4", Part::All),
            ("bytes=-", Part::All),
            ("bytes=a-b", Part::All),
            ("bytes=+1-2", Part::All),
            ("lines=1-2", Part::All),
        ] {
            assert_eq!(part(Some(range), 10), expected, "{range}");
        }
        assert_eq!(part(None, 10), Part::All);
        assert_eq!(part(Some("bytes=0-"), 0), Part::Impossible);
    }

    #[test]
    fn types() {
        let mime = |head: &[u8]| sniff(head).map(|(_, mime)| mime);
        for (head, expected) in [
            (&b"\x89PNG\r\n\x1a\n"[..], Some("image/png")),
            (b"\0\0\0\x18ftypmp42", Some("video/mp4")),
            (b"\0\0\0\x18ftypisom", Some("video/mp4")),
            (b"\0\0\0\x14ftypqt  ", Some("video/quicktime")),
            (b"\0\0\0\x18ftypM4A ", Some("audio/mp4")),
            (b"ID3\x04", Some("audio/mpeg")),
            (b"\xff\xfb\x90", Some("audio/mpeg")),
            (b"\0\0\0\x18ftypheic", None),
            (b"\0\0\0\x18ftyp", None),
            (b"<!doctype html>", None),
            (b"<svg xmlns=", None),
            (b"<?xml version", None),
            (b"%PDF-1.7", None),
            (b"", None),
        ] {
            assert_eq!(mime(head), expected, "{head:?}");
        }
    }

    #[test]
    fn texts() {
        let of = |bytes: &[u8], cut| text(bytes.to_vec(), cut);
        assert_eq!(of(b"a\r\n\tb", false).as_deref(), Some("a\r\n\tb"));
        assert_eq!(of(b"", false).as_deref(), Some(""));
        assert_eq!(of("\u{feff}x".as_bytes(), false).as_deref(), Some("x"));
        assert_eq!(of(b"caf\xe9!", false).as_deref(), Some("caf\u{fffd}!"));
        let euro = "a\u{20ac}".as_bytes();
        assert_eq!(of(euro, true).as_deref(), Some("a\u{20ac}"));
        assert_eq!(of(&euro[..3], true).as_deref(), Some("a"));
        assert_eq!(of(b"%PDF-1.7\n", false), None);
        assert_eq!(of(b"\x7fELF\x02\x01\0", false), None);
    }

    #[test]
    fn saved_names() {
        let value = disposition(Path::new("/x/caf\u{e9} \"1\".txt"), true);
        let expected = "attachment; filename=\"caf_ _1_.txt\"; \
                        filename*=UTF-8''caf%C3%A9%20%221%22.txt";
        assert_eq!(value, expected);
    }
}
