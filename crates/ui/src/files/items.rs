//! What the Finder says about files, and in which order.

use std::cmp::Reverse;

use js_sys::{Array, Date, Object, Reflect};
use protocol::{FileEntry, FileKind};
use wasm_bindgen::JsValue;

/// Something in a view, with its full path and how deep it is unfolded.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub path: String,
    pub depth: usize,
    pub entry: FileEntry,
}

pub fn join(folder: &str, name: &str) -> String {
    format!("{}/{name}", folder.trim_end_matches('/'))
}

pub fn parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(at) => &path[..at],
    }
}

pub fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Whether something is this folder or in it.
pub fn is_within(path: &str, folder: &str) -> bool {
    let rest = path.strip_prefix(folder);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The folders from home down to `path`, with their paths.
pub fn crumbs(home: &str, path: &str) -> Vec<(String, String)> {
    let mut all = vec![("Home".to_owned(), home.to_owned())];
    let mut at = home.to_owned();
    let inside = path.strip_prefix(home).unwrap_or_default();
    for name in inside.split('/').filter(|name| !name.is_empty()) {
        at = join(&at, name);
        all.push((name.to_owned(), at.clone()));
    }
    all
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    Name,
    Date,
    Size,
    Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Order {
    pub by: By,
    pub is_reversed: bool,
}

impl Order {
    pub const USUAL: Self = Self {
        by: By::Name,
        is_reversed: false,
    };

    /// The newest and the largest come first at the first press.
    pub fn press(self, by: By) -> Self {
        Self {
            by,
            is_reversed: if self.by == by {
                !self.is_reversed
            } else {
                matches!(by, By::Date | By::Size)
            },
        }
    }

    pub fn save(self) -> String {
        format!("{:?}{}", self.by, if self.is_reversed { "-" } else { "" })
    }

    pub fn load(text: &str) -> Option<Self> {
        let all = [By::Name, By::Date, By::Size, By::Kind];
        let by = all
            .into_iter()
            .find(|by| *text.trim_end_matches('-') == format!("{by:?}"))?;
        Some(Self {
            by,
            is_reversed: text.ends_with('-'),
        })
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Number(u64),
    Text(String),
}

/// `a 2` comes before `a 10`, and case does not matter.
fn natural(name: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut rest = name;
    while let Some(first) = rest.chars().next() {
        let is_number = first.is_ascii_digit();
        let end = rest.find(|c: char| c.is_ascii_digit() != is_number);
        let (part, after) = rest.split_at(end.unwrap_or(rest.len()));
        parts.push(if is_number {
            Part::Number(part.parse().unwrap_or(u64::MAX))
        } else {
            Part::Text(part.to_lowercase())
        });
        rest = after;
    }
    parts
}

/// Those with `needle` in their name. Folders are sorted in with the files.
pub fn arrange(entries: &[FileEntry], needle: &str, hidden: bool, order: Order) -> Vec<FileEntry> {
    let needle = needle.trim().to_lowercase();
    let mut found: Vec<_> = entries
        .iter()
        .filter(|entry| hidden || !entry.hidden)
        .filter(|entry| entry.name.to_lowercase().contains(&needle))
        .cloned()
        .collect();
    found.sort_by_cached_key(|entry| natural(&entry.name));
    let size = |e: &FileEntry| (e.kind == FileKind::File).then_some(e.size);
    match order.by {
        By::Name => {}
        By::Date => found.sort_by_key(|e| e.modified_ms),
        By::Size => found.sort_by_key(size),
        By::Kind => found.sort_by_cached_key(kind),
    }
    match (order.by, order.is_reversed) {
        (_, false) => {}
        (By::Name, true) => found.reverse(),
        // The same date or kind stays in the order of names.
        (By::Date, true) => found.sort_by_key(|e| Reverse(e.modified_ms)),
        (By::Size, true) => found.sort_by_key(|e| Reverse(size(e))),
        (By::Kind, true) => found.sort_by_cached_key(|e| Reverse(kind(e))),
    }
    found
}

pub fn extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(at) if at > 0 => &name[at + 1..],
        _ => "",
    }
}

pub fn kind(entry: &FileEntry) -> String {
    let extension = extension(&entry.name).to_lowercase();
    match entry.kind {
        FileKind::Folder if extension == "app" => return "Application".into(),
        FileKind::Folder => return "Folder".into(),
        FileKind::Other => return "Alias".into(),
        FileKind::File => {}
    }
    let known = match extension.as_str() {
        "png" => "PNG image",
        "jpg" | "jpeg" => "JPEG image",
        "gif" => "GIF image",
        "webp" => "WebP image",
        "heic" => "HEIF image",
        "svg" => "SVG document",
        "pdf" => "PDF document",
        "txt" | "text" => "Plain text",
        "md" | "markdown" => "Markdown document",
        "html" | "htm" => "HTML text",
        "css" => "CSS style sheet",
        "json" => "JSON document",
        "toml" => "TOML document",
        "yml" | "yaml" => "YAML document",
        "xml" => "XML text",
        "csv" => "CSV document",
        "log" => "Log file",
        "rs" => "Rust source",
        "js" | "mjs" | "cjs" => "JavaScript",
        "ts" | "tsx" | "jsx" => "TypeScript",
        "py" => "Python script",
        "sh" | "zsh" | "bash" => "Shell script",
        "c" | "h" | "cpp" | "swift" | "go" | "java" | "rb" | "sol" => "Source code",
        "mp4" | "m4v" => "MPEG-4 movie",
        "mov" => "QuickTime movie",
        "mp3" => "MP3 audio",
        "m4a" => "Apple MPEG-4 audio",
        "wav" => "Waveform audio",
        "zip" => "ZIP archive",
        "gz" | "tgz" | "tar" | "xz" => "Archive",
        "dmg" => "Disk Image",
        "pkg" => "Installer package",
        "doc" | "docx" => "Word document",
        "xls" | "xlsx" => "Excel workbook",
        "ppt" | "pptx" => "PowerPoint presentation",
        "" => "Document",
        other => return format!("{} file", other.to_uppercase()),
    };
    known.into()
}

/// In steps of a thousand, as the Finder counts.
pub fn size(entry: &FileEntry) -> String {
    if entry.kind != FileKind::File {
        return "--".into();
    }
    let bytes = entry.size as f64;
    match entry.size {
        0 => "Zero bytes".into(),
        1 => "1 byte".into(),
        2..1_000 => format!("{} bytes", entry.size),
        1_000..1_000_000 => format!("{:.0} KB", bytes / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes / 1e6),
        _ => format!("{:.2} GB", bytes / 1e9),
    }
}

thread_local! {
    /// Making one for each row takes most of the time.
    static FORMATS: [js_sys::Intl::DateTimeFormat; 2] = [
        &[("day", "numeric"), ("month", "short"), ("year", "numeric")][..],
        &[("hour", "numeric"), ("minute", "2-digit")][..],
    ].map(|parts| {
        let options = Object::new();
        for (name, value) in parts {
            let _ = Reflect::set(&options, &JsValue::from(*name), &JsValue::from(*value));
        }
        js_sys::Intl::DateTimeFormat::new(&Array::new(), &options)
    });
}

/// `Today at 16:58`, as the user's language writes times.
pub fn date(at_ms: u64, now_ms: u64) -> String {
    if at_ms == 0 {
        return "--".into();
    }
    let of = |ms: u64| Date::new(&JsValue::from_f64(ms as f64));
    let day = |date: &Date| (date.get_full_year(), date.get_month(), date.get_date());
    let at = of(at_ms);
    FORMATS.with(|[days, times]| {
        let text = |format: &js_sys::Intl::DateTimeFormat| {
            let text = format.format().call1(&JsValue::UNDEFINED, &at);
            text.ok().and_then(|t| t.as_string()).unwrap_or_default()
        };
        let shown = if day(&at) == day(&of(now_ms)) {
            "Today".into()
        } else if day(&at) == day(&of(now_ms.saturating_sub(86_400_000))) {
            "Yesterday".into()
        } else {
            text(days)
        };
        format!("{shown} at {}", text(times))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, kind: FileKind, size: u64, modified_ms: u64) -> FileEntry {
        FileEntry {
            name: name.into(),
            kind,
            size,
            modified_ms,
            hidden: false,
        }
    }

    #[test]
    fn paths() {
        let names = |path| -> Vec<_> { crumbs("/h/me", path).into_iter().map(|c| c.1).collect() };
        assert_eq!(names("/h/me"), ["/h/me"]);
        assert_eq!(names("/h/me/a/b"), ["/h/me", "/h/me/a", "/h/me/a/b"]);
        assert_eq!(
            (parent("/a/b"), parent("/a"), name_of("/a/b")),
            ("/a", "/", "b")
        );
        assert!(is_within("/a/b", "/a") && is_within("/a", "/a") && !is_within("/ab", "/a"));
        assert_eq!((extension("a.tar.gz"), extension(".env")), ("gz", ""));
    }

    #[test]
    fn order() {
        let all = [
            entry("b 10.txt", FileKind::File, 5, 3),
            entry("Dir", FileKind::Folder, 0, 1),
            entry("b 2.txt", FileKind::File, 9, 3),
            entry("alpha.png", FileKind::File, 7, 2),
        ];
        let names = |needle: &str, by, is_reversed| -> Vec<String> {
            let found = arrange(&all, needle, true, Order { by, is_reversed });
            found.into_iter().map(|entry| entry.name).collect()
        };
        let usual = ["alpha.png", "b 2.txt", "b 10.txt", "Dir"];
        assert_eq!(names("", By::Name, false), usual);
        assert_eq!(names("", By::Name, true)[0], "Dir");
        assert_eq!(
            names("", By::Date, true),
            ["b 2.txt", "b 10.txt", "alpha.png", "Dir"]
        );
        assert_eq!(
            names("", By::Size, true),
            ["b 2.txt", "alpha.png", "b 10.txt", "Dir"]
        );
        assert_eq!(names("", By::Kind, false)[0], "Dir");
        assert_eq!(names(" ALP", By::Name, false), ["alpha.png"]);
        let secret = [FileEntry {
            hidden: true,
            ..all[0].clone()
        }];
        assert_eq!(arrange(&secret, "", true, Order::USUAL).len(), 1);
        assert!(arrange(&secret, "", false, Order::USUAL).is_empty());

        let date = Order::USUAL.press(By::Date);
        assert!(date.is_reversed && !date.press(By::Date).is_reversed);
        assert_eq!(Order::load(&date.save()), Some(date));
        assert_eq!(Order::load("x"), None);
    }

    #[test]
    fn sizes() {
        let of = |bytes| size(&entry("a", FileKind::File, bytes, 0));
        assert_eq!(
            [of(0), of(999), of(4_100), of(1_250_000)],
            ["Zero bytes", "999 bytes", "4 KB", "1.2 MB"]
        );
        assert_eq!(size(&entry("a", FileKind::Folder, 96, 0)), "--");
    }
}
