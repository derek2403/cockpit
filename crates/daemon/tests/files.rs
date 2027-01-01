//! The files section, with the real binary and a home folder made up for it.

use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use protocol::{
    FileContent, FileKind, FilePreview, FileTicket, FolderListing, LineEnding, SavedText, TextFile,
};
use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{io::AsyncWriteExt, net::TcpStream};

const TOKEN: &str = "0123456789abcdef-test-token-0123456789";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n and so on";
const MP4: &[u8] = b"\0\0\0\x18ftypmp42 and the rest of a film";

struct Mac {
    process: Child,
    address: String,
    tmp: TempDir,
    http: reqwest::Client,
    log: Arc<Mutex<String>>,
}

impl Drop for Mac {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Mac {
    fn start() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home");
        for dir in [
            "Developer/app/src",
            "Developer/other",
            "Library/x",
            "Documents/a",
            ".cockpit/state",
            ".claude",
            "notes",
        ] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        fs::create_dir(root.join("outside")).unwrap();
        fs::write(root.join("outside/secret.txt"), "outside").unwrap();
        let env = format!("AGENT_AUTH_TOKEN={TOKEN}\n");
        fs::write(home.join(".cockpit/env"), &env).unwrap();
        fs::write(home.join(".cockpit/state/push-key.json"), "key").unwrap();
        fs::write(home.join(".claude.json"), "account").unwrap();
        let open = json!([{"name": "app", "path": home.join("Developer/app"), "open": true}]);
        fs::write(
            home.join(".cockpit/state/folders.json"),
            json!({ "folders": open }).to_string(),
        )
        .unwrap();
        let mut process = Command::new(env!("CARGO_BIN_EXE_cockpit"))
            .arg("--env-file")
            .arg(home.join(".cockpit/env"))
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env(
                "CLAUDE_BIN",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-claude.sh"),
            )
            .env("COCKPIT_STATE_DIR", home.join(".cockpit/state"))
            // Its folder is read only, which would keep the temporary one from going away.
            .env("COCKPIT_COMMIT_CHECK", "off")
            .env("UI_DIR", root.join("ui"))
            .env("BIND_ADDR", "127.0.0.1:0")
            .current_dir(&root)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(process.stderr.take().unwrap())
            .lines()
            .map_while(Result::ok);
        let address = lines
            .find_map(|line| Some(line.split_once("listening on http://")?.1.to_owned()))
            .expect("the daemon did not start");
        let log = Arc::new(Mutex::new(String::new()));
        let kept = Arc::clone(&log);
        std::thread::spawn(move || {
            for line in lines {
                *kept.lock().unwrap() += &line;
            }
        });
        Self {
            process,
            address,
            tmp,
            http: reqwest::Client::new(),
            log,
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        let root = self.tmp.path().canonicalize().unwrap();
        root.join("home").join(relative)
    }

    async fn ask(&self, method: Method, path: &str, body: Option<Value>) -> Response {
        let url = format!("http://{}{path}", self.address);
        let mut request = self.http.request(method, url).bearer_auth(TOKEN);
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        request.send().await.unwrap()
    }

    async fn list(&self, path: &Path, more: &str) -> Response {
        let path = encode(path.to_str().unwrap());
        self.ask(Method::GET, &format!("/api/files?path={path}{more}"), None)
            .await
    }

    async fn preview(&self, path: &Path) -> Response {
        let path = encode(path.to_str().unwrap());
        self.ask(
            Method::GET,
            &format!("/api/files/preview?path={path}"),
            None,
        )
        .await
    }

    async fn post(&self, what: &str, body: Value) -> Response {
        self.ask(Method::POST, &format!("/api/files/{what}"), Some(body))
            .await
    }

    async fn text(&self, path: &Path, known: &str) -> Response {
        let path = encode(path.to_str().unwrap());
        let path = format!("/api/files/text?path={path}{known}");
        self.ask(Method::GET, &path, None).await
    }

    async fn save(&self, path: &Path, text: &str, version: Option<&str>) -> Response {
        let body = json!({"path": path, "text": text, "version": version});
        self.ask(Method::PUT, "/api/files/text", Some(body)).await
    }

    async fn upload(&self, folder: &Path, name: &str, body: &'static [u8]) -> Response {
        let url = format!(
            "http://{}/api/files/upload?path={}&name={}",
            self.address,
            encode(folder.to_str().unwrap()),
            encode(name)
        );
        let request = self.http.post(url).bearer_auth(TOKEN).body(body);
        request.send().await.unwrap()
    }

    async fn ticket(&self, path: &Path, download: bool) -> String {
        let res = self
            .post("ticket", json!({"path": path, "download": download}))
            .await;
        assert_eq!(res.status(), 200);
        res.json::<FileTicket>().await.unwrap().url
    }

    /// As a player does it, without the token.
    async fn fetch(&self, url: &str, headers: &[(&str, &str)]) -> Response {
        let mut request = self.http.get(format!("http://{}{url}", self.address));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.send().await.unwrap()
    }

    /// Everything in the home folder, except what the daemon writes for itself.
    fn all(&self) -> Vec<String> {
        fn walk(dir: &Path, home: &Path, out: &mut Vec<String>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                let name = path
                    .strip_prefix(home)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                if name.starts_with(".cockpit") {
                    continue;
                }
                if entry.file_type().unwrap().is_dir() {
                    walk(&path, home, out);
                }
                out.push(name);
            }
        }
        let mut all = Vec::new();
        walk(&self.path(""), &self.path(""), &mut all);
        all.sort();
        all
    }
}

fn encode(text: &str) -> String {
    text.bytes().map(|b| format!("%{b:02X}")).collect()
}

#[tokio::test]
async fn folders_are_listed() {
    let mac = Mac::start();
    fs::write(mac.path("notes/b.txt"), "12345").unwrap();
    fs::write(mac.path("notes/.dot"), "").unwrap();
    fs::create_dir(mac.path("notes/Zoo")).unwrap();
    symlink(mac.path("Developer/app"), mac.path("notes/app")).unwrap();
    symlink(mac.path("../outside"), mac.path("notes/out")).unwrap();
    symlink(mac.path("nowhere"), mac.path("notes/gone")).unwrap();
    symlink(mac.path(".cockpit/env"), mac.path("notes/keys")).unwrap();

    let names = |listing: &FolderListing| -> Vec<(String, FileKind)> {
        let entries = listing.entries.iter();
        entries.map(|e| (e.name.clone(), e.kind)).collect()
    };
    let notes: FolderListing = mac.list(&mac.path("notes"), "").await.json().await.unwrap();
    let expected = [
        ("app", FileKind::Folder),
        ("Zoo", FileKind::Folder),
        ("b.txt", FileKind::File),
        ("gone", FileKind::Other),
        ("keys", FileKind::Other),
        ("out", FileKind::Other),
    ];
    assert_eq!(names(&notes), expected.map(|(n, k)| (n.to_owned(), k)));
    assert_eq!((notes.entries[2].size, notes.total), (5, 6));
    assert!(notes.entries[2].modified_ms > 0);
    let notes: FolderListing = mac
        .list(&mac.path("notes"), "&hidden=true")
        .await
        .json()
        .await
        .unwrap();
    assert!(notes.entries.iter().any(|e| e.name == ".dot" && e.hidden));

    // The home folder comes without a path, and never shows what is the daemon's.
    let res = mac.ask(Method::GET, "/api/files?hidden=true", None).await;
    let home: FolderListing = res.json().await.unwrap();
    assert_eq!(
        home.path,
        mac.path("").to_str().unwrap().trim_end_matches('/')
    );
    assert_eq!(home.home, home.path);
    let has = |name: &str| home.entries.iter().any(|e| e.name == name);
    assert!(has(".claude") && !has(".cockpit") && !has(".claude.json"));

    fs::create_dir(mac.path("many")).unwrap();
    for n in 0..5_010 {
        fs::write(mac.path(&format!("many/{n}")), "").unwrap();
    }
    let many: FolderListing = mac.list(&mac.path("many"), "").await.json().await.unwrap();
    assert_eq!((many.entries.len(), many.total), (5_000, 5_010));
}

#[tokio::test]
async fn nothing_outside_can_be_reached() {
    let mac = Mac::start();
    symlink(mac.path("../outside"), mac.path("notes/out")).unwrap();
    symlink(
        mac.path("../outside/secret.txt"),
        mac.path("notes/link.txt"),
    )
    .unwrap();
    symlink(mac.path(".cockpit"), mac.path("notes/keys")).unwrap();
    fs::hard_link(mac.path(".cockpit/env"), mac.path("notes/copy")).unwrap();
    fs::write(mac.path("notes/a.txt"), "a").unwrap();
    let before = mac.all();
    for bad in [
        "..",
        "../outside",
        "../outside/secret.txt",
        "notes/../../outside",
        "notes/out",
        "notes/out/secret.txt",
        "notes/link.txt",
        "notes/%2e%2e/%2e%2e/outside",
        "notes/..%2f..%2foutside/secret.txt",
        "missing",
        ".cockpit",
        ".COCKPIT/env",
        ".cockpit/env",
        ".cockpit/state/push-key.json",
        "notes/keys",
        "notes/keys/env",
        "notes/copy",
        ".claude.json",
    ] {
        let path = mac.path(bad);
        let text = path.to_str().unwrap();
        for res in [
            mac.list(&path, "").await,
            mac.preview(&path).await,
            mac.post("ticket", json!({ "path": text })).await,
            mac.post("folder", json!({"path": text, "name": "new"}))
                .await,
            mac.upload(&path, "new.txt", b"new").await,
        ] {
            let status = res.status();
            assert!(status == 400 || status == 403, "{bad}: {status}");
            let error = res.text().await.unwrap();
            assert!(
                !error.contains(TOKEN) && !error.contains("outside"),
                "{error}"
            );
        }
    }
    for bad in ["notes", "/etc/hosts", "", "~/notes", "file:///etc/hosts"] {
        assert_eq!(mac.preview(Path::new(bad)).await.status(), 400, "{bad}");
        let res = mac.post("ticket", json!({ "path": bad })).await;
        assert_eq!(res.status(), 400, "{bad}");
    }
    // Encoded once by the client and once more: a name like any other, which is not there.
    let twice = encode(&encode(mac.path("notes/a.txt").to_str().unwrap()));
    let res = mac
        .ask(
            Method::GET,
            &format!("/api/files/preview?path={twice}"),
            None,
        )
        .await;
    assert_eq!(res.status(), 400);
    for name in ["../a", "a/b", "/etc/x", "..", ".", "", "a\0b"] {
        let path = mac.path("notes/a.txt");
        let res = mac
            .post("rename", json!({"path": path, "name": name}))
            .await;
        assert_eq!(res.status(), 400, "{name:?}");
        assert_eq!(
            mac.upload(&mac.path("notes"), name, b"x").await.status(),
            400
        );
    }
    // A pipe would keep whoever opens it waiting.
    let pipe = mac.path("notes/pipe");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(mac.preview(&pipe).await.status(), 400);
    fs::remove_file(pipe).unwrap();
    assert_eq!(mac.all(), before);
    assert_eq!(fs::read_dir(mac.path("../outside")).unwrap().count(), 1);
}

#[tokio::test]
async fn previews_go_by_content() {
    let mac = Mac::start();
    let content = async |name: &str, bytes: &[u8]| {
        let path = mac.path("notes").join(name);
        fs::write(&path, bytes).unwrap();
        let preview: FilePreview = mac.preview(&path).await.json().await.unwrap();
        assert_eq!(preview.size, bytes.len() as u64);
        preview.content
    };
    let whole = |text: &str| FileContent::Text {
        text: text.into(),
        cut: false,
    };
    assert_eq!(content("a.html", b"<script>").await, whole("<script>"));
    assert_eq!(content("a.txt", PNG).await, FileContent::Image);
    assert_eq!(content("a.png", b"text").await, whole("text"));
    assert_eq!(content("film.mp4", MP4).await, FileContent::Video);
    assert_eq!(content("a.pdf", b"%PDF-1.7\n").await, FileContent::Pdf);
    assert_eq!(content("a.xlsx", b"PK\x03\x04").await, FileContent::Other);
    let book = include_bytes!("book.xlsx");
    let FileContent::Sheets { sheets } = content("book.xlsx", book).await else {
        panic!("not a workbook");
    };
    assert_eq!(sheets.len(), 2);
    assert_eq!((sheets[0].name.as_str(), sheets[0].cut), ("Sales", false));
    let rows = [
        vec!["Item", "Price", "Date", "Paid"],
        vec!["Tea & cake", "4.3", "2026-12-28", "TRUE"],
        vec![],
        vec!["", "0.3", "2026-12-28 15:30"],
    ];
    assert_eq!(sheets[0].rows, rows);
    // One cell far away must not take the memory for all those before it.
    assert_eq!(sheets[1].rows, [["near"]]);
    assert!(sheets[1].cut);
    assert_eq!(content("a.bin", b"a\0b").await, FileContent::Other);
    let long = "\u{e9}".repeat(300 << 10);
    let FileContent::Text { text, cut } = content("long.txt", long.as_bytes()).await else {
        panic!("not text");
    };
    assert!(cut && text.len() == 512 << 10 && long.starts_with(&text));
}

#[tokio::test]
async fn files_are_sent_in_parts_and_never_as_pages() {
    let mac = Mac::start();
    let film = mac.path("notes/caf\u{e9}.mp4");
    fs::write(&film, MP4).unwrap();
    let url = mac.ticket(&film, false).await;
    let header = |res: &Response, name: &str| res.headers()[name].to_str().unwrap().to_owned();

    let res = mac.fetch(&url, &[]).await;
    assert_eq!(res.status(), 200);
    assert_eq!(header(&res, "content-type"), "video/mp4");
    assert_eq!(header(&res, "accept-ranges"), "bytes");
    assert_eq!(header(&res, "x-content-type-options"), "nosniff");
    assert_eq!(header(&res, "content-length"), MP4.len().to_string());
    let tag = header(&res, "etag");
    assert_eq!(res.bytes().await.unwrap(), MP4);

    let len = MP4.len();
    for (range, from, to) in [
        ("bytes=0-1", 0, 2),
        ("bytes=4-", 4, len),
        ("bytes=-5", len - 5, len),
        ("bytes=3-9999", 3, len),
    ] {
        let res = mac.fetch(&url, &[("range", range)]).await;
        assert_eq!(res.status(), 206, "{range}");
        let expected = format!("bytes {from}-{}/{len}", to - 1);
        assert_eq!(header(&res, "content-range"), expected);
        assert_eq!(res.bytes().await.unwrap(), &MP4[from..to]);
    }
    let res = mac.fetch(&url, &[("range", "bytes=9999-")]).await;
    assert_eq!(res.status(), 416);
    assert_eq!(header(&res, "content-range"), format!("bytes */{len}"));
    for (known, status) in [(tag.as_str(), 206), ("\"other\"", 200)] {
        let headers = [("range", "bytes=0-1"), ("if-range", known)];
        assert_eq!(mac.fetch(&url, &headers).await.status(), status);
    }

    for (name, bytes) in [
        ("a.html", &b"<!doctype html><script>alert(1)</script>"[..]),
        ("a.svg", b"<svg xmlns='http://www.w3.org/2000/svg'/>"),
        ("a.xml", b"<?xml version='1.0'?><x/>"),
        ("a.pdf", b"%PDF-1.7"),
        ("a.png", b"<html>"),
        ("a.js", b"alert(1)"),
        ("empty", b""),
    ] {
        let path = mac.path("notes").join(name);
        fs::write(&path, bytes).unwrap();
        for download in [false, true] {
            let res = mac.fetch(&mac.ticket(&path, download).await, &[]).await;
            assert_eq!(header(&res, "content-type"), "application/octet-stream");
            assert_eq!(header(&res, "x-content-type-options"), "nosniff");
            assert!(header(&res, "content-disposition").starts_with("attachment;"));
            let policy = header(&res, "content-security-policy");
            assert!(policy.contains("default-src 'none'"));
            assert_eq!(res.bytes().await.unwrap(), bytes);
        }
    }
    let res = mac.fetch(&mac.ticket(&film, true).await, &[]).await;
    assert_eq!(
        header(&res, "content-disposition"),
        "attachment; filename=\"caf_.mp4\"; filename*=UTF-8''caf%C3%A9.mp4"
    );
}

#[tokio::test]
async fn a_page_is_sent_in_a_sandbox() {
    let mac = Mac::start();
    let header = |res: &Response, name: &str| res.headers()[name].to_str().unwrap().to_owned();
    let ticket = async |path: &Path, page: bool| {
        let body = json!({"path": path, "page": page});
        let res = mac.post("ticket", body).await;
        assert_eq!(res.status(), 200);
        res.json::<FileTicket>().await.unwrap()
    };
    let html = "<!doctype html><title>R</title><script>run()</script>";
    let root = mac.tmp.path().canonicalize().unwrap();
    // Also from the temporary folders that agents work in, where this test is too.
    for path in [mac.path("notes/r.html"), root.join("outside/r.HTM")] {
        fs::write(&path, html).unwrap();
        assert_eq!(mac.preview(&path).await.status(), 200);
        let page = ticket(&path, true).await;
        assert!(page.page);
        let res = mac.fetch(&page.url, &[]).await;
        assert_eq!(res.status(), 200);
        assert_eq!(header(&res, "content-type"), "text/html; charset=utf-8");
        assert_eq!(header(&res, "x-content-type-options"), "nosniff");
        assert!(!res.headers().contains_key("x-frame-options"));
        let policy = header(&res, "content-security-policy");
        assert!(policy.starts_with("sandbox allow-scripts "), "{policy}");
        assert!(!policy.contains("allow-same-origin") && !policy.contains("allow-top"));
        assert!(policy.ends_with("frame-ancestors 'self'"), "{policy}");
        let length: usize = header(&res, "content-length").parse().unwrap();
        let body = res.text().await.unwrap();
        assert!(body.starts_with(html) && body.len() == length);

        // Not without being asked for as one.
        let plain = ticket(&path, false).await;
        assert!(!plain.page && plain.url != page.url);
        let res = mac.fetch(&plain.url, &[]).await;
        assert_eq!(header(&res, "content-type"), "application/octet-stream");
        assert_eq!(header(&res, "x-frame-options"), "DENY");
    }

    // Nothing else is a page, and nothing else is read outside of the home folder.
    let text = mac.path("notes/r.svg");
    fs::write(&text, html).unwrap();
    assert!(!ticket(&text, true).await.page);
    std::os::unix::fs::symlink(root.join("outside/secret.txt"), root.join("outside/s.html"))
        .unwrap();
    fs::hard_link(mac.path(".cockpit/env"), root.join("outside/env.html")).unwrap();
    fs::write(mac.path(".cockpit/state/x.html"), html).unwrap();
    for path in [
        root.join("outside/secret.txt"),
        root.join("outside/s.html"),
        root.join("outside/env.html"),
        mac.path(".cockpit/state/x.html"),
    ] {
        let res = mac
            .post("ticket", json!({"path": path, "page": true}))
            .await;
        assert!(!res.status().is_success(), "{path:?}");
        assert!(!mac.preview(&path).await.status().is_success(), "{path:?}");
    }
    // Such a page can be read, but not changed.
    let page = root.join("outside/r.HTM");
    let res = mac.post("trash", json!({ "path": page })).await;
    assert!(!res.status().is_success() && page.exists());

    // One that a chat names without its folder is looked for.
    let find = async |name: &str| {
        let id = "00000000-0000-4000-8000-000000000000";
        let url = format!("/api/sessions/{id}/page?folder=app&name={}", encode(name));
        mac.ask(Method::GET, &url, None).await
    };
    let page = mac.path("Developer/app/src/found.html");
    fs::write(&page, html).unwrap();
    let res = find("found.html").await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.json::<PathBuf>().await.unwrap(), page);
    for bad in ["none.html", "Cargo.toml"] {
        assert_eq!(find(bad).await.status(), 400, "{bad}");
    }
}

#[tokio::test]
async fn a_ticket_is_for_one_file() {
    let mac = Mac::start();
    let (film, other) = (mac.path("notes/a.mp4"), mac.path("notes/b.mp4"));
    fs::write(&film, MP4).unwrap();
    fs::write(&other, "other").unwrap();
    let url = mac.ticket(&film, false).await;
    for bad in [
        "/files/x".to_owned(),
        "/files/00000000-0000-4000-8000-000000000000".into(),
        format!("{url}/../b.mp4"),
        format!("{url}/notes/b.mp4"),
        format!("/files/{TOKEN}"),
    ] {
        let res = mac.fetch(&bad, &[]).await;
        let is_file = res.headers().contains_key("accept-ranges");
        assert!(!res.status().is_success() && !is_file, "{bad}");
    }
    // It opens nothing else either.
    let ticket = url.rsplit('/').next().unwrap();
    let list = format!("http://{}/api/files", mac.address);
    let res = mac.http.get(list).bearer_auth(ticket).send().await.unwrap();
    assert_eq!(res.status(), 401);

    // A page that shows the file for long keeps its address, but only of that file.
    let renewed = async |path: &Path| {
        let body = json!({"path": path, "renew": url});
        let ticket: FileTicket = mac.post("ticket", body).await.json().await.unwrap();
        ticket.url
    };
    assert_eq!(renewed(&film).await, url);
    assert_ne!(renewed(&other).await, url);

    // What the path leads to is looked at each time.
    fs::remove_file(&film).unwrap();
    for target in [
        other,
        mac.path(".cockpit/env"),
        mac.path("../outside/secret.txt"),
    ] {
        symlink(&target, &film).unwrap();
        let res = mac.fetch(&url, &[]).await;
        assert!(res.status().is_client_error());
        fs::remove_file(&film).unwrap();
    }
    assert!(mac.fetch(&url, &[]).await.status().is_client_error());
}

#[tokio::test]
async fn uploads_replace_nothing_and_leave_nothing() {
    let mac = Mac::start();
    let notes = mac.path("notes");
    for (expected, body) in [
        ("a b.txt", &b"one"[..]),
        ("a b 2.txt", b"two"),
        ("a b 3.txt", b""),
    ] {
        let res = mac.upload(&notes, "a b.txt", body).await;
        assert_eq!(res.status(), StatusCode::CREATED);
        assert_eq!(res.json::<Value>().await.unwrap()["name"], expected);
        assert_eq!(fs::read(notes.join(expected)).unwrap(), body);
    }
    // A link in the way is not followed.
    symlink(mac.path("../outside/new"), notes.join("link")).unwrap();
    let res = mac.upload(&notes, "link", b"x").await;
    assert_eq!(res.json::<Value>().await.unwrap()["name"], "link 2");
    assert!(!mac.path("../outside/new").exists());

    let path = encode(notes.to_str().unwrap());
    let start = async |length: u64| {
        let mut stream = TcpStream::connect(&mac.address).await.unwrap();
        let head = format!(
            "POST /api/files/upload?path={path}&name=big HTTP/1.1\r\nhost: x\r\n\
             authorization: Bearer {TOKEN}\r\ncontent-length: {length}\r\n\r\nsome"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream
    };
    let temporary = || {
        let names = fs::read_dir(&notes).unwrap().flatten();
        names
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .unwrap()
                    .starts_with(".cockpit-upload-")
            })
            .count()
    };
    let become_ = async |count: usize| {
        let begin = Instant::now();
        while temporary() != count {
            assert!(begin.elapsed() < Duration::from_secs(10), "timed out");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let cut_off = start(1_000).await;
    become_(1).await;
    // Nobody sees it before it is whole.
    let listing: FolderListing = mac.list(&notes, "&hidden=true").await.json().await.unwrap();
    assert_eq!(listing.entries.len(), 5);
    drop(cut_off);
    become_(0).await;
    let stream = start((2 << 30) + 1).await;
    let mut answer = [0; 12];
    stream.readable().await.unwrap();
    assert_eq!(stream.try_read(&mut answer).unwrap(), 12);
    assert_eq!(&answer, b"HTTP/1.1 413");
    assert_eq!(temporary(), 0);
    assert!(!notes.join("big").exists());
}

#[tokio::test]
async fn renaming_and_making_folders() {
    let mac = Mac::start();
    let (a, b) = (mac.path("notes/a.txt"), mac.path("notes/b.txt"));
    fs::write(&a, "a").unwrap();
    fs::write(&b, "b").unwrap();
    let rename = async |path: &Path, name: &str| {
        let body = json!({"path": path, "name": name});
        mac.post("rename", body).await.status()
    };
    assert_eq!(rename(&a, "b.txt").await, StatusCode::CONFLICT);
    assert_eq!(fs::read(&b).unwrap(), b"b");
    assert_eq!(rename(&a, "A.txt").await, StatusCode::OK);
    assert_eq!(
        rename(&mac.path("notes/A.txt"), "c.txt").await,
        StatusCode::OK
    );
    assert_eq!(rename(&a, "d.txt").await, StatusCode::BAD_REQUEST);
    // Of a link, only the link.
    symlink(mac.path("../outside"), mac.path("notes/out")).unwrap();
    assert_eq!(rename(&mac.path("notes/out"), "way").await, StatusCode::OK);
    assert!(mac.path("notes/way").is_symlink() && mac.path("../outside").exists());

    let folder = async |name: &str| {
        let body = json!({"path": mac.path("notes"), "name": name});
        mac.post("folder", body).await.status()
    };
    assert_eq!(folder("new").await, StatusCode::OK);
    assert_eq!(folder("new").await, StatusCode::CONFLICT);
    assert_eq!(folder("b.txt").await, StatusCode::CONFLICT);
    assert!(mac.path("notes/new").is_dir());
}

#[tokio::test]
async fn a_text_file_is_saved_as_it_was() {
    let mac = Mac::start();
    let path = mac.path("notes/run.sh");
    fs::write(&path, "\u{feff}one\r\ntwo").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o754)).unwrap();
    #[cfg(target_os = "macos")]
    let tag = |args: &[&str]| {
        let done = Command::new("/usr/bin/xattr")
            .args(args)
            .arg(&path)
            .output();
        String::from_utf8(done.unwrap().stdout).unwrap()
    };
    #[cfg(target_os = "macos")]
    tag(&["-w", "com.example.tag", "blue"]);
    symlink(&path, mac.path("notes/link.sh")).unwrap();

    // Through a link, which stays one.
    let read: TextFile = mac
        .text(&mac.path("notes/link.sh"), "")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(read.text.as_deref(), Some("one\r\ntwo"));
    assert_eq!((read.ending, &read.locked), (LineEnding::Crlf, &None));
    let first = read.version.unwrap();
    let saved = mac
        .save(&mac.path("notes/link.sh"), "one\r\n2", Some(&first))
        .await;
    assert_eq!(saved.status(), 200);
    let second = saved.json::<SavedText>().await.unwrap().version;
    assert_eq!(fs::read(&path).unwrap(), "\u{feff}one\r\n2".as_bytes());
    assert_eq!(
        path.metadata().unwrap().permissions().mode() & 0o7777,
        0o754
    );
    #[cfg(target_os = "macos")]
    assert_eq!(tag(&["-p", "com.example.tag"]).trim(), "blue");
    assert!(mac.path("notes/link.sh").is_symlink());

    let same = mac.text(&path, &format!("&known={second}")).await;
    let same: TextFile = same.json().await.unwrap();
    assert_eq!((same.version.as_ref(), same.text), (Some(&second), None));

    // Somebody else was faster.
    assert_eq!(mac.save(&path, "late", Some(&first)).await.status(), 409);
    assert_eq!(mac.save(&path, "new", None).await.status(), 409);
    fs::remove_file(&path).unwrap();
    assert_eq!(mac.save(&path, "late", Some(&second)).await.status(), 409);
    let gone: TextFile = mac.text(&path, "").await.json().await.unwrap();
    assert_eq!(gone, TextFile::default());
    assert_eq!(mac.save(&path, "", None).await.status(), 200);
    assert_eq!(fs::read(&path).unwrap(), b"");
    assert_eq!(
        mac.all()
            .iter()
            .filter(|name| name.starts_with("notes/"))
            .count(),
        2
    );
    assert!(!mac.log.lock().unwrap().contains("run.sh"));
}

#[tokio::test]
async fn what_is_no_own_text_cannot_be_edited() {
    let mac = Mac::start();
    symlink(mac.path("../outside"), mac.path("notes/out")).unwrap();
    symlink(mac.path("../outside/secret.txt"), mac.path("notes/way.txt")).unwrap();
    fs::hard_link(mac.path(".cockpit/env"), mac.path("notes/env")).unwrap();
    let before = fs::read(mac.path(".cockpit/env")).unwrap();
    for closed in [
        "../outside/secret.txt",
        "../outside/new.txt",
        "notes/out/secret.txt",
        "notes/out/new.txt",
        "notes/way.txt",
        "notes/env",
        ".cockpit/env",
        ".cockpit/new",
        ".cockpit/state/push-key.json",
        ".claude.json",
        "notes",
        "nowhere/new.txt",
    ] {
        let path = mac.path(closed);
        let status = mac.text(&path, "").await.status();
        assert!(status == 400 || status == 403, "{closed}: {status}");
        for version in [None, Some("x")] {
            let status = mac.save(&path, "x", version).await.status();
            assert!(
                matches!(status.as_u16(), 400 | 403 | 409),
                "{closed}: {status}"
            );
        }
    }
    assert_eq!(fs::read(mac.path(".cockpit/env")).unwrap(), before);
    assert!(!mac.path("../outside/new.txt").exists() && !mac.path(".cockpit/new").exists());
    assert_eq!(
        fs::read(mac.path("../outside/secret.txt")).unwrap(),
        b"outside"
    );

    let path = mac.path("notes/odd.txt");
    fs::write(&path, b"caf\xe9").unwrap();
    assert_eq!(mac.text(&path, "").await.status(), 400);
    fs::write(&path, vec![b'a'; (2 << 20) + 1]).unwrap();
    assert_eq!(mac.text(&path, "").await.status(), 413);
    fs::write(&path, vec![b'\n'; 2 << 20]).unwrap();
    let read: TextFile = mac.text(&path, "").await.json().await.unwrap();
    let (text, version) = (read.text.unwrap(), read.version.unwrap());
    assert_eq!(
        mac.save(&path, &format!("{text}x"), Some(&version))
            .await
            .status(),
        413
    );
    let changed = format!("x{}", &text[1..]);
    assert_eq!(
        mac.save(&path, &changed, Some(&version)).await.status(),
        200
    );

    fs::write(&path, "fixed").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    let read: TextFile = mac.text(&path, "").await.json().await.unwrap();
    assert!(read.locked.unwrap().contains("read-only"));
    let status = mac.save(&path, "x", read.version.as_deref()).await.status();
    assert_eq!(
        (status.as_u16(), fs::read(&path).unwrap()),
        (403, b"fixed".to_vec())
    );
}

#[tokio::test]
async fn the_trash_keeps_everything() {
    let mac = Mac::start();
    let trash = async |path: &Path| mac.post("trash", json!({ "path": path })).await.status();
    for text in ["one", "two"] {
        fs::write(mac.path("notes/a.txt"), text).unwrap();
        let status = trash(&mac.path("notes/a.txt")).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    let kept = |name: &str| fs::read_to_string(mac.path(".Trash").join(name)).unwrap();
    assert_eq!(
        (kept("a.txt"), kept("a 2.txt")),
        ("one".into(), "two".into())
    );
    assert_eq!(trash(&mac.path(".Trash/a.txt")).await, 400);
    assert_eq!(trash(&mac.path("Developer/other")).await, 204);
    assert!(mac.path(".Trash/other").is_dir());

    let before = mac.all();
    for needed in [
        "",
        "Library",
        "library",
        "Documents",
        "notes/../Library",
        "Developer",
        "Developer/app",
        ".Trash",
        ".claude",
        ".cockpit",
        ".cockpit/state",
        ".cockpit/state/folders.json",
        "../outside/secret.txt",
        "..",
    ] {
        let path = mac.path(needed);
        let status = trash(&path).await;
        assert!(status == 403 || status == 400, "{needed}: {status}");
        let res = mac.post("rename", json!({"path": path, "name": "x"})).await;
        assert!(res.status() == 403 || res.status() == 400, "{needed}");
    }
    assert_eq!(mac.all(), before);
    // What is in them is the user's.
    assert_eq!(trash(&mac.path("Developer/app/src")).await, 204);
    assert_eq!(trash(&mac.path("Documents/a")).await, 204);
    let log = mac.log.lock().unwrap();
    assert!(!log.contains("a.txt") && !log.contains("notes"), "{log}");
}

#[tokio::test]
async fn moving_and_copying() {
    let mac = Mac::start();
    let place = async |what: &str, from: &str, into: &str| {
        let body = json!({"path": mac.path(from), "into": mac.path(into)});
        let res = mac.post(what, body).await;
        let status = res.status().as_u16();
        let body: Value = res.json().await.unwrap_or_default();
        (status, body["name"].as_str().unwrap_or_default().to_owned())
    };
    let named = |name: &str| (200, name.to_owned());
    fs::create_dir_all(mac.path("notes/deep/er")).unwrap();
    fs::write(mac.path("notes/a.txt"), "a").unwrap();
    fs::write(mac.path("notes/deep/a.txt"), "other").unwrap();

    // Never in place of something else.
    assert_eq!(place("move", "notes/a.txt", "notes/deep").await.0, 409);
    // To where it is already, which changes nothing.
    assert_eq!(place("move", "notes/a.txt", "notes").await, named("a.txt"));
    let copy = place("copy", "notes/a.txt", "notes/deep").await;
    assert_eq!(copy, named("a 2.txt"));
    for name in ["a copy.txt", "a copy 2.txt"] {
        assert_eq!(place("copy", "notes/a.txt", "notes").await, named(name));
    }
    let read = |path: &str| fs::read_to_string(mac.path(path)).unwrap();
    assert_eq!(read("notes/deep/a.txt"), "other");
    assert_eq!(read("notes/deep/a 2.txt"), "a");
    let moved = place("move", "notes/a.txt", "Documents/a").await;
    assert_eq!(moved, named("a.txt"));
    assert!(!mac.path("notes/a.txt").exists() && read("Documents/a/a.txt") == "a");

    // Whole folders, but not into themselves, whatever they are called.
    assert_eq!(
        place("copy", "notes/deep", "Documents").await,
        named("deep")
    );
    assert_eq!(read("Documents/deep/a.txt"), "other");
    symlink(mac.path("notes/deep/er"), mac.path("Documents/way")).unwrap();
    for what in ["move", "copy"] {
        for into in [
            "notes/deep",
            "notes/deep/er",
            "Notes/Deep/er",
            "Documents/way",
        ] {
            assert_eq!(place(what, "notes/deep", into).await.0, 400, "{into}");
        }
    }
    // Of a link, only the link.
    symlink(mac.path("../outside"), mac.path("notes/out")).unwrap();
    assert_eq!(place("copy", "notes/out", "Documents").await, named("out"));
    assert_eq!(
        place("move", "notes/out", "Documents/a").await,
        named("out")
    );
    assert!(mac.path("Documents/out").is_symlink() && mac.path("Documents/a/out").is_symlink());

    fs::hard_link(mac.path(".cockpit/env"), mac.path("notes/hard")).unwrap();
    let before = mac.all();
    for what in ["move", "copy"] {
        for from in [
            "",
            ".cockpit",
            ".cockpit/env",
            ".claude.json",
            ".claude",
            "Library",
            "Developer",
            "Developer/app",
            "notes/hard",
            "notes/missing",
            "../outside/secret.txt",
        ] {
            let status = place(what, from, "Documents/a").await.0;
            assert!(status == 403 || status == 400, "{what} {from}: {status}");
        }
        for into in [
            ".cockpit",
            ".cockpit/state",
            "../outside",
            "Documents/out",
            "Documents/a/a.txt",
            "missing",
        ] {
            let status = place(what, "Developer/other", into).await.0;
            assert!(
                status == 403 || status == 400,
                "{what} into {into}: {status}"
            );
        }
    }
    assert_eq!(mac.all(), before);
}
