//! Markdown to HTML for untrusted text.
//!
//! The result is assigned to `innerHTML` on a page that can open a shell, so the only
//! tags in it are ones written here or by pulldown-cmark for Markdown syntax: raw HTML
//! becomes text, and only absolute http, https and mailto links become anchors.
//! Code goes through [`highlight::to_html`], which escapes it.

use pulldown_cmark::{
    CodeBlockKind, CowStr, Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd, html,
};

use crate::highlight;

fn options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS | Options::ENABLE_STRIKETHROUGH
}

pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// An allowlist on the start of the URL, so nothing a browser normalises later
/// (control characters, case, entities) can turn a rejected URL into an accepted one.
fn safe_url(url: &str, kind: LinkType) -> Option<String> {
    if kind == LinkType::Email {
        return Some(format!("mailto:{url}"));
    }
    ["http://", "https://", "mailto:"]
        .iter()
        .any(|scheme| {
            url.get(..scheme.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(scheme))
        })
        .then(|| url.to_owned())
}

fn anchor(url: &str, title: &str, class: &str) -> CowStr<'static> {
    let title = if title.is_empty() { url } else { title };
    format!(
        r#"<a href="{}" title="{}"{class} target="_blank" rel="noopener noreferrer">"#,
        escape(url),
        escape(title),
    )
    .into()
}

/// Headings start at h3: the page and the chat own the levels above.
fn demote(level: HeadingLevel) -> HeadingLevel {
    match level {
        HeadingLevel::H1 => HeadingLevel::H3,
        HeadingLevel::H2 => HeadingLevel::H4,
        HeadingLevel::H3 => HeadingLevel::H5,
        _ => HeadingLevel::H6,
    }
}

/// A local file with an optional :line, :line:column or #Lline. These are
/// buttons handled on a tap. They can never become URLs that the browser loads.
pub fn file_reference(reference: &str) -> Option<(&str, Option<usize>)> {
    let mut path = reference;
    let mut line = None;
    if let Some((file, suffix)) = reference.split_once("#L") {
        line = Some(suffix.split('-').next()?.parse().ok()?);
        path = file;
    } else {
        for _ in 0..2 {
            let Some((file, suffix)) = path.rsplit_once(':') else {
                break;
            };
            line = Some(suffix.split('-').next()?.parse().ok()?);
            path = file;
        }
    }
    if path.is_empty()
        || path.starts_with("//")
        || path.contains([':', '?', '#', '\\', '"', '<', '>'])
        || path.chars().any(char::is_control)
        || path.split('/').any(|part| part == "..")
    {
        return None;
    }
    let leaf = path.rsplit('/').next()?;
    let known = matches!(
        leaf,
        "Makefile" | "Dockerfile" | "LICENSE" | "README" | "Justfile"
    );
    if !known
        && !leaf.rsplit_once('.').is_some_and(|(_, ext)| {
            !ext.is_empty() && ext.len() <= 12 && ext.chars().all(|c| c.is_ascii_alphanumeric())
        })
    {
        return None;
    }
    Some((path, line.filter(|n| *n > 0)))
}

fn file_button(path: &str) -> String {
    format!(
        r#"<button type="button" class="chat-file" data-file="{}" title="Open {}">"#,
        escape(path),
        escape(path)
    )
}

/// Where the text is from, which decides what a path in it means.
#[derive(Clone, Copy, PartialEq)]
enum Origin {
    Other,
    /// Paths are of the project, or wherever the agent works.
    Chat,
    /// Paths begin at the folder of the file.
    File,
}

/// A path from a Markdown file to one beside it, without what the web adds to it.
fn neighbour(url: &str) -> Option<String> {
    let path = url.split(['#', '?']).next()?;
    let path = unescape(path);
    let is_path = !path.is_empty()
        && !path.starts_with("//")
        && !path.contains([':', '\\'])
        && !path.chars().any(char::is_control)
        && path.rsplit('/').next()?.contains('.');
    (is_path && !path.ends_with('.')).then_some(path)
}

/// `%20` and the like.
fn unescape(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, after)) = rest.split_first() {
        let code = after.get(..2).filter(|_| first == b'%');
        let code = code.and_then(|c| std::str::from_utf8(c).ok());
        match code.and_then(|c| u8::from_str_radix(c, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                rest = &after[2..];
            }
            None => {
                out.push(first);
                rest = after;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// `path` as seen from the folder of `file`.
pub fn beside(file: &str, path: &str) -> String {
    let mut parts: Vec<&str> = if path.starts_with('/') {
        Vec::new()
    } else {
        let folder = file.rsplit_once('/').map_or("", |(folder, _)| folder);
        folder.split('/').filter(|part| !part.is_empty()).collect()
    };
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// Has no address yet, so nothing loads. The viewer gives it one.
fn local_picture(path: &str, alt: &str) -> String {
    format!(
        r#"<img class="beside-picture" data-picture="{}" alt="{}">"#,
        escape(path),
        escape(alt)
    )
}

/// The pictures and the text of HTML in a file, as most README files have a little.
fn text_of_html(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(at) = rest.find('<') {
        out += &escape(&rest[..at]);
        rest = &rest[at..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.split_once("-->").map_or("", |(_, after)| after);
            continue;
        }
        let is_tag = rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || "/!?".contains(c));
        let Some(end) = rest.find('>').filter(|_| is_tag) else {
            out += "&lt;";
            rest = &rest[1..];
            continue;
        };
        let tag = &rest[1..end];
        rest = &rest[end + 1..];
        let name = tag.split([' ', '\n', '\t', '/']).next().unwrap_or("");
        if name.eq_ignore_ascii_case("br") {
            out += "<br>";
        } else if name.eq_ignore_ascii_case("img") {
            let source = attribute(tag, "src").unwrap_or_default();
            let alt = attribute(tag, "alt").unwrap_or_default();
            if let Some(path) = neighbour(source) {
                out += &local_picture(&path, alt);
            } else if let Some(url) = safe_url(source, LinkType::Inline) {
                let alt = if alt.is_empty() { "image" } else { alt };
                out += &anchor(&url, "", r#" class="image-link""#);
                out += &escape(alt);
                out += "</a>";
            }
        }
    }
    out + &escape(rest)
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    // ASCII lowering keeps all offsets.
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(at) = lower[from..].find(name).map(|at| from + at) {
        from = at + name.len();
        let is_whole = tag[..at].ends_with(char::is_whitespace);
        let Some(value) = tag[from..].trim_start().strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start();
        if !is_whole {
            continue;
        }
        return match value.chars().next()? {
            quote @ ('"' | '\'') => value[1..].split(quote).next(),
            _ => value.split(char::is_whitespace).next(),
        };
    }
    None
}

struct Sanitize<'a, I> {
    events: I,
    /// One flag per open link or image: whether it wrote an anchor.
    anchors: Vec<&'static str>,
    origin: Origin,
    image_text: Vec<bool>,
    queued: Option<Event<'a>>,
}

impl<'a, I: Iterator<Item = Event<'a>>> Sanitize<'a, I> {
    fn open(&mut self, url: Option<String>, title: &str, class: &str) -> Event<'a> {
        // Anchors cannot nest: `[![alt](img)](link)` keeps the outer one only.
        let url = url.filter(|_| self.anchors.is_empty());
        self.anchors.push(if url.is_some() { "</a>" } else { "" });
        Event::InlineHtml(match url {
            Some(url) => anchor(&url, title, class),
            None => "".into(),
        })
    }

    fn close(&mut self) -> Event<'a> {
        Event::InlineHtml(self.anchors.pop().unwrap_or_default().into())
    }
}

impl<'a, I: Iterator<Item = Event<'a>>> Iterator for Sanitize<'a, I> {
    type Item = Event<'a>;

    fn next(&mut self) -> Option<Event<'a>> {
        if let Some(event) = self.queued.take() {
            return Some(event);
        }
        let event = self.events.next()?;
        if self.origin == Origin::File {
            match event {
                Event::Start(Tag::HtmlBlock) => {
                    let mut raw = String::new();
                    for event in self.events.by_ref() {
                        match event {
                            Event::End(TagEnd::HtmlBlock) => break,
                            Event::Html(part) | Event::Text(part) => raw += &part,
                            _ => {}
                        }
                    }
                    let text = text_of_html(&raw);
                    return Some(Event::Html(match text.trim() {
                        "" => "".into(),
                        text => format!("<p>{text}</p>\n").into(),
                    }));
                }
                Event::InlineHtml(raw) => {
                    return Some(Event::InlineHtml(text_of_html(&raw).into()));
                }
                Event::Start(Tag::Image { ref dest_url, .. })
                    if let Some(path) = neighbour(dest_url) =>
                {
                    let (mut alt, mut depth) = (String::new(), 0);
                    for event in self.events.by_ref() {
                        match event {
                            Event::Start(Tag::Image { .. }) => depth += 1,
                            Event::End(TagEnd::Image) if depth == 0 => break,
                            Event::End(TagEnd::Image) => depth -= 1,
                            Event::Text(text) | Event::Code(text) => alt += &text,
                            _ => {}
                        }
                    }
                    return Some(Event::InlineHtml(local_picture(&path, &alt).into()));
                }
                Event::Start(Tag::Link { ref dest_url, .. })
                    if self.anchors.is_empty()
                        && let Some(path) = neighbour(dest_url) =>
                {
                    self.anchors.push("</button>");
                    return Some(Event::InlineHtml(file_button(&path).into()));
                }
                _ => {}
            }
        }
        let is_chat = self.origin == Origin::Chat;
        if let Some(seen) = self.image_text.last_mut()
            && matches!(event, Event::Text(_) | Event::Code(_))
        {
            *seen = true;
        }
        Some(match event {
            Event::Html(raw) | Event::InlineHtml(raw) => Event::Text(raw),
            Event::Start(Tag::HtmlBlock) => Event::Start(Tag::Paragraph),
            Event::End(TagEnd::HtmlBlock) => Event::End(TagEnd::Paragraph),
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                ..
            }) => {
                if is_chat && self.anchors.is_empty() && file_reference(&dest_url).is_some() {
                    self.anchors.push("</button>");
                    Event::InlineHtml(file_button(&dest_url).into())
                } else {
                    self.open(safe_url(&dest_url, link_type), &title, "")
                }
            }
            Event::Code(code)
                if is_chat && self.anchors.is_empty() && file_reference(&code).is_some() =>
            {
                Event::InlineHtml(
                    format!(
                        "{}<code>{}</code></button>",
                        file_button(&code),
                        escape(&code)
                    )
                    .into(),
                )
            }
            Event::Text(text) if is_chat && self.anchors.is_empty() && text.contains('.') => {
                let mut html = String::new();
                for word in text.split_inclusive(char::is_whitespace) {
                    let candidate = word.trim_end().trim_matches(['(', ')', ',', '.', ';']);
                    if file_reference(candidate).is_some()
                        && !candidate.contains('@')
                        && !candidate.starts_with("www.")
                        && !candidate.chars().all(|c| c.is_ascii_digit() || c == '.')
                    {
                        let pos = word.find(candidate).unwrap_or(0);
                        html += &escape(&word[..pos]);
                        html += &file_button(candidate);
                        html += &escape(candidate);
                        html += "</button>";
                        html += &escape(&word[pos + candidate.len()..]);
                    } else {
                        html += &escape(word);
                    }
                }
                Event::InlineHtml(html.into())
            }
            Event::End(TagEnd::Link) => self.close(),
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                ..
            }) => {
                self.image_text.push(false);
                if is_chat && self.anchors.is_empty() && file_reference(&dest_url).is_some() {
                    self.anchors.push("</button>");
                    return Some(Event::InlineHtml(file_button(&dest_url).into()));
                }
                self.open(
                    safe_url(&dest_url, link_type),
                    &title,
                    r#" class="image-link""#,
                )
            }
            Event::End(TagEnd::Image) => {
                let close = self.close();
                if self.image_text.pop() == Some(false) {
                    self.queued = Some(close);
                    Event::Text("image".into())
                } else {
                    close
                }
            }
            Event::Start(Tag::Heading { level, .. }) => Event::Start(Tag::Heading {
                level: demote(level),
                id: None,
                classes: vec![],
                attrs: vec![],
            }),
            Event::End(TagEnd::Heading(level)) => Event::End(TagEnd::Heading(demote(level))),
            Event::Start(Tag::Table(columns)) => {
                self.queued = Some(Event::Start(Tag::Table(columns)));
                Event::Html(r#"<div class="table-wrap" tabindex="0">"#.into())
            }
            Event::End(TagEnd::Table) => {
                self.queued = Some(Event::Html("</div>".into()));
                Event::End(TagEnd::Table)
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let language = match &kind {
                    CodeBlockKind::Fenced(info) => info.split([' ', ',']).next().unwrap_or(""),
                    CodeBlockKind::Indented => "",
                };
                let head = format!(
                    concat!(
                        r#"<div class="code"{}><div class="code-head"><span>{}</span>"#,
                        r#"<button type="button" class="copy" data-copy>Copy</button></div>"#,
                        r#"<pre tabindex="0"><code>"#
                    ),
                    match language {
                        "mermaid" => " data-diagram",
                        _ => "",
                    },
                    escape(language)
                );
                let mut code = String::new();
                for event in self.events.by_ref() {
                    match event {
                        Event::End(TagEnd::CodeBlock) => break,
                        Event::Text(text) => code += &text,
                        _ => {}
                    }
                }
                Event::Html(
                    (head + &highlight::to_html(language, &code) + "</code></pre></div>\n").into(),
                )
            }
            event => event,
        })
    }
}

pub fn to_html(text: &str) -> String {
    render(text, Origin::Other)
}

pub fn reply_html(text: &str) -> String {
    render(text, Origin::Chat)
}

/// A Markdown file. See [`beside`] for the paths in `data-picture` and `data-file`.
pub fn file_html(text: &str) -> String {
    render(text, Origin::File)
}

fn render(text: &str, origin: Origin) -> String {
    let events = Sanitize {
        origin,
        events: Parser::new_ext(text, options()),
        anchors: Vec::new(),
        image_text: Vec::new(),
        queued: None,
    };
    let mut out = String::with_capacity(text.len() * 3 / 2);
    html::push_html(&mut out, events);
    out
}

/// Byte offset of the last top-level block. While text is streaming, everything before
/// it can no longer change and need not be rendered again.
pub fn last_block_start(text: &str) -> usize {
    let mut depth = 0usize;
    let mut last = 0;
    for (event, range) in Parser::new_ext(text, options()).into_offset_iter() {
        match event {
            Event::Start(_) => {
                if depth == 0 {
                    last = range.start;
                }
                depth += 1;
            }
            Event::End(_) => depth -= 1,
            _ if depth == 0 => last = range.start,
            _ => {}
        }
    }
    // An indented block starts after its indentation; keep whole lines together.
    text[..last].rfind('\n').map_or(0, |newline| newline + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every tag in `html` must be one of ours, and no attribute may be a handler.
    fn assert_inert(html: &str) {
        const TAGS: &[&str] = &[
            "p",
            "a",
            "em",
            "strong",
            "del",
            "code",
            "pre",
            "div",
            "span",
            "button",
            "ul",
            "ol",
            "li",
            "table",
            "thead",
            "tbody",
            "tr",
            "th",
            "td",
            "blockquote",
            "h3",
            "h4",
            "h5",
            "h6",
            "hr",
            "br",
            "input",
            "img",
        ];
        for tag in html.split('<').skip(1) {
            let tag = &tag[..tag.find('>').expect("closed tag")];
            let name = tag
                .trim_start_matches('/')
                .split([' ', '/'])
                .next()
                .unwrap();
            assert!(TAGS.contains(&name), "unexpected <{name}> in {html}");
            let mut outside_quotes = tag.split('"').step_by(2);
            assert!(
                !outside_quotes.any(|s| s.contains(" on")),
                "handler in {html}"
            );
        }
        for href in html.split("href=\"").skip(1) {
            let href = href.to_ascii_lowercase();
            assert!(
                ["http://", "https://", "mailto:"]
                    .iter()
                    .any(|s| href.starts_with(s)),
                "unsafe href in {html}"
            );
        }
    }

    #[test]
    fn a_file_shows_what_lies_beside_it() {
        let html = file_html(concat!(
            "![A *plan*](img/a%20b.png) [guide](../GUIDE.md#top) [web](https://e.com/a.md)\n\n",
            "![far](https://e.com/x.png) [here](#top) ![x](javascript:a.png)\n\n",
            "<p align=\"center\">\n  <img width=20 data-src=\"no.png\" src='logo.svg' alt=\"L\">\n</p>\n\n",
            "<!-- hidden -->\n\na<br>b <script>alert(1)</script> 1 < 2\n",
        ));
        assert!(html.contains(r#"data-picture="img/a b.png" alt="A plan""#));
        assert!(html.contains(r#"data-picture="logo.svg" alt="L""#));
        assert_eq!(html.matches("<img").count(), 2);
        assert!(html.contains(r#"data-file="../GUIDE.md""#) && !html.contains("hidden"));
        assert!(html.contains("a<br>b") && html.contains("1 &lt; 2"));
        assert!(!html.contains(" src=") && !html.contains("<script"));
        assert_inert(&html);
        for source in [
            "<img src=x.png onerror=alert(1)>",
            "<img src='a.png\" onerror=\"x'>",
            "![\"><b onload=x>](a.png)",
            "<img alt='<' src=\"a.png\"><svg/onload=x>",
        ] {
            assert_inert(&file_html(source));
        }
    }

    #[test]
    fn paths_begin_at_the_folder_of_the_file() {
        for (path, whole) in [
            ("a.png", "/x/docs/a.png"),
            ("./img/a.png", "/x/docs/img/a.png"),
            ("../../../a.png", "/a.png"),
            ("/y/a.png", "/y/a.png"),
        ] {
            assert_eq!(beside("/x/docs/README.md", path), whole);
        }
    }

    #[test]
    fn diagrams_are_marked() {
        let html = reply_html("```mermaid\ngraph TD; A-->B\n```\n\n```rust\nx\n```");
        assert_eq!(html.matches("data-diagram").count(), 1);
        assert_inert(&html);
    }

    #[test]
    fn a_picture_on_the_mac_opens_with_a_tap() {
        let html = reply_html("![New page](/private/tmp/a/new.png) and ![](b.png)");
        assert_eq!(html.matches("data-file=").count(), 2);
        assert_eq!(html.matches("</button>").count(), 2);
        assert!(html.contains("New page</button>") && html.contains("image</button>"));
        assert_inert(&html);
        let html = reply_html("![x](https://example.com/a.png)");
        assert!(!html.contains("data-file") && html.contains("</a>"));
    }

    #[test]
    fn links_to_files_need_a_tap_and_keep_the_line() {
        let html = reply_html("[source](src/a.rs#L22) and b.txt:3 plus `Cargo.toml`");
        assert_eq!(html.matches("data-file=").count(), 3);
        assert_eq!(
            file_reference("src/a.rs:17:9"),
            Some(("src/a.rs", Some(17)))
        );
        assert_eq!(file_reference("a.md#L22"), Some(("a.md", Some(22))));
        for bad in [
            "file:///a.md",
            "../a.md",
            "//example.com/a.rs",
            "x\\n.md",
            "javascript:alert.md",
        ] {
            assert!(file_reference(bad).is_none(), "{bad}");
        }
        assert_inert(&html);
    }

    #[test]
    fn raw_html_is_text() {
        for source in [
            "<script>alert(1)</script>",
            "a <img src=x onerror=alert(1)> b",
            "<div onclick=\"x()\">\n\n*hi*\n\n</div>",
            "<!-- c --><svg/onload=alert(1)>",
            "<iframe src=\"javascript:alert(1)\"></iframe>",
            "| a |\n|---|\n| <b onmouseover=x>y</b> |",
            "- <style>*{display:none}</style>",
            "<![CDATA[<script>x</script>]]>",
        ] {
            assert_inert(&to_html(source));
        }
        assert!(to_html("<script>alert(1)</script>").contains("&lt;script&gt;"));
    }

    #[test]
    fn unsafe_links_become_text() {
        for source in [
            "[x](javascript:alert(1))",
            "[x](JaVaScRiPt:alert(1))",
            "[x](java&#115;cript:alert(1))",
            "[x](<java\tscript:alert(1)>)",
            "[x](<\u{1}javascript:alert(1)>)",
            "[x](data:text/html;base64,PHNjcmlwdD4=)",
            "[x](vbscript:x)",
            "[x](file:///etc/passwd)",
            "[x](//evil.example)",
            "[x](/api/folders)",
            "[x](#token=evil)",
            "[x][r]\n\n[r]: javascript:alert(1)",
            "<javascript:alert(1)>",
            "![x](javascript:alert(1))",
            "![x](data:image/svg+xml,<svg/onload=alert(1)>)",
        ] {
            let html = to_html(source);
            assert_inert(&html);
            assert!(!html.contains("<a"), "{source} -> {html}");
        }
    }

    #[test]
    fn attributes_cannot_be_escaped() {
        for source in [
            "[x](https://e.com/\"onmouseover=\"alert(1))",
            "[x](<https://e.com/\" onmouseover=\"alert(1)>)",
            "[x](https://e.com 'a\" onfocus=\"alert(1)')",
            "```\"><img/src/onerror=alert(1)>\nx\n```",
            "```rust\"onclick=\"x\nx\n```",
            "[x](https://e.com/&quot;&gt;&lt;script&gt;)",
        ] {
            assert_inert(&to_html(source));
        }
    }

    #[test]
    fn safe_links() {
        let html = to_html("[x](https://e.com/?a=1&b=2)");
        assert!(html.contains(r#"href="https://e.com/?a=1&amp;b=2""#));
        assert!(html.contains(r#"target="_blank" rel="noopener noreferrer""#));
        assert!(to_html("<me@example.com>").contains(r#"href="mailto:me@example.com""#));
        assert!(to_html("[m](mailto:me@example.com)").contains("<a"));
        assert!(to_html("[H](HTTPS://E.com)").contains("<a"));
    }

    #[test]
    fn images_are_links_and_never_load() {
        let html = to_html("![a *cat*](https://e.com/c.png)");
        assert!(
            !html.contains("<img") && html.contains("class=\"image-link\"") && html.contains("cat")
        );
        assert!(to_html("![](https://e.com/c.png)").contains(">image</a>"));
        let html = to_html("[![alt](https://e.com/i.png)](https://e.com)");
        assert_eq!(
            (html.matches("<a ").count(), html.matches("</a>").count()),
            (1, 1)
        );
        let html = to_html("![[in](https://a.com)](https://b.com)");
        assert_eq!(
            (html.matches("<a ").count(), html.matches("</a>").count()),
            (1, 1)
        );
    }

    #[test]
    fn code_blocks() {
        let html = to_html("```rust\nlet a = \"<b>\";\n```");
        assert!(html.contains("<span>rust</span>") && html.contains("data-copy"));
        assert!(html.contains("&lt;b&gt;"));
        assert_inert(&html);
        assert_inert(&to_html("    <script>indented</script>"));
    }

    #[test]
    fn code_is_escaped_inside_its_colours() {
        let evil = "</span></code></pre><script>alert(1)</script><img src=x onerror=\"a()\">";
        for lang in [
            "bash", "console", "rust", "js", "python", "json", "toml", "yaml", "html", "css",
            "diff", "go", "sql", "none", "",
        ] {
            for code in [
                evil.to_owned(),
                format!("# {evil}\n// {evil}\n/* {evil} */"),
                format!("echo \"{evil}\" '{evil}' `{evil}` ${{{evil}}} --x={evil}"),
                format!("cat <<{evil}\n{evil}\n<!-- {evil} -->"),
                format!("{evil}: {evil}\n+{evil}\n-{evil}\n@@{evil}"),
            ] {
                let html = to_html(&format!("```{lang}\n{code}\n```\n\nafter *it*"));
                assert_inert(&html);
                assert!(
                    !html.contains("<script") && !html.contains("<img"),
                    "{lang}"
                );
                assert_eq!(html.matches("</pre>").count(), 1, "{lang}");
                assert!(
                    html.ends_with("<p>after <em>it</em></p>\n"),
                    "{lang}: {html}"
                );
            }
        }
        let html = to_html("```bash\nls -l | wc\n```");
        assert!(html.contains(r#"<code><span class="tk-command">ls</span>"#));
        assert!(html.contains(r#"<span class="tk-flag">-l</span>"#));
        assert!(to_html("    ls -l").contains("<code>ls -l"));
        // A fence that is still being written, also inside a list.
        assert!(to_html("- a\n  ```sh\n  ls").contains(r#"<span class="tk-command">ls</span>"#));
    }

    #[test]
    fn extensions() {
        let html = to_html("| a | b |\n|---|--:|\n| 1 | 2 |\n\n- [x] done\n- [ ] todo\n\n~~old~~");
        assert!(html.contains("<table>") && html.contains("table-wrap"));
        assert_eq!(html.matches("type=\"checkbox\"").count(), 2);
        assert!(html.contains("<del>old</del>"));
        assert_inert(&html);
        assert!(to_html("# Title").contains("<h3>Title</h3>"));
    }

    #[test]
    fn stable_prefix_renders_the_same() {
        let text =
            "# One\n\npara *two*\n\n```\ncode\n\nmore\n```\n\n- a\n- b\n\n    indented\n\ntail";
        for end in (0..=text.len()).filter(|&i| text.is_char_boundary(i)) {
            let part = &text[..end];
            let cut = last_block_start(part);
            assert_eq!(
                to_html(&part[..cut]) + &to_html(&part[cut..]),
                to_html(part),
                "at {end}"
            );
        }
        let fence = "intro\n\n```rust\nfn main() {}\n\nstill code";
        assert_eq!(&fence[last_block_start(fence)..], &fence[7..]);
        assert_eq!(last_block_start(""), 0);
    }
}
