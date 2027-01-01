//! Speech for the prompt box, with a script in place of the helper, and with the real one on
//! a Mac that has a model. Nothing here makes a sound or uses a microphone.

use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use cockpit::{Daemon, config::Config};
use protocol::{ApiError, MAX_VOICE_BYTES, UpdateStatus, VoiceInfo, VoiceText};
use reqwest::{Response, StatusCode};
use serde_json::json;
use tempfile::TempDir;

const TOKEN: &str = "0123456789abcdef-test-token-0123456789";
const PATIENCE: Duration = Duration::from_secs(15);
const TEXT: &str = "Nobody may log this sentence.";
/// German is there once it was loaded, which takes a moment.
const HELPER: &str = r#"#!/bin/sh
cd "${0%/*}" || exit 1
echo "$*" >> calls
case $1 in
languages)
    [ ! -e broken ] || { echo "dyld: no such thing" >&2; exit 134; }
    there=false; [ ! -e loaded ] || there=true
    echo "[{\"id\":\"de-DE\",\"name\":\"German (Germany)\",\"installed\":$there},
        {\"id\":\"fr-FR\",\"name\":\"French (France)\",\"installed\":false},
        {\"id\":\"en-US\",\"name\":\"English (United States)\",\"installed\":true}]" ;;
load)
    sleep 0.5
    while [ -e slow ]; do sleep 0.05; done
    [ ! -e offline ] || { echo "The Internet connection appears to be offline." >&2; exit 1; }
    touch loaded ;;
transcribe)
    [ ! -e hangs ] || { echo $$ > pid; exec sleep 60; }
    [ ! -e fails ] || { echo "[noise of macOS]" >&2; echo "No such model." >&2; exit 1; }
    cat > heard
    echo '{"text":"Nobody may log this sentence."}' ;;
esac
"#;

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Cockpit {
    _process: Running,
    url: String,
    home: TempDir,
    log: Arc<Mutex<String>>,
}

fn script(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn prepare() -> TempDir {
    let home = tempfile::tempdir().unwrap();
    for dir in ["Developer", "cc", "ui", "state", "tmp", "helper"] {
        fs::create_dir_all(home.path().join(dir)).unwrap();
    }
    script(&home.path().join("helper/speech"), HELPER);
    home
}

fn settings(home: &Path, helper: &Path) -> Vec<(&'static str, String)> {
    let at = |path: &str| home.join(path).display().to_string();
    vec![
        ("HOME", at("")),
        ("TMPDIR", at("tmp")),
        ("PATH", "/usr/bin:/bin".into()),
        ("WATCH_ROOT", at("Developer")),
        ("CLAUDE_DIR", at("cc")),
        (
            "CLAUDE_BIN",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-claude.sh").into(),
        ),
        ("TAILSCALE_BIN", "/nonexistent/tailscale".into()),
        ("COCKPIT_STATE_DIR", at("state")),
        // Its folder is read only, which would keep the temporary one from going away.
        ("COCKPIT_COMMIT_CHECK", "off".into()),
        ("COCKPIT_SPEECH_BIN", helper.display().to_string()),
        ("UI_DIR", at("ui")),
        ("BIND_ADDR", "127.0.0.1:0".into()),
        ("AGENT_AUTH_TOKEN", TOKEN.into()),
    ]
}

/// A recording as the page makes it.
fn wav(samples: &[u8]) -> Vec<u8> {
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + samples.len() as u32).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend(16_000_u32.to_le_bytes());
    wav.extend(32_000_u32.to_le_bytes());
    wav.extend(b"\x02\0\x10\0data");
    wav.extend((samples.len() as u32).to_le_bytes());
    wav.extend(samples);
    wav
}

async fn speak(url: &str, language: &str, body: Vec<u8>) -> Response {
    reqwest::Client::new()
        .post(format!("{url}/api/voice?language={language}"))
        .bearer_auth(TOKEN)
        .header("content-type", "audio/wav")
        .body(body)
        .send()
        .await
        .unwrap()
}

async fn refusal(response: Response) -> (u16, String) {
    let status = response.status().as_u16();
    (status, response.json::<ApiError>().await.unwrap().error)
}

async fn eventually(mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < PATIENCE, "timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

impl Cockpit {
    fn start() -> Self {
        let home = prepare();
        let helper = home.path().join("helper/speech");
        Self::start_with(home, &helper, "mac")
    }

    fn start_with(home: TempDir, helper: &Path, host: &str) -> Self {
        let mut process = Command::new(env!("CARGO_BIN_EXE_cockpit"))
            .env_clear()
            .envs(settings(home.path(), helper))
            .env("COCKPIT_HOST", host)
            .current_dir(home.path())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(process.stderr.take().unwrap())
            .lines()
            .map_while(Result::ok);
        let url = lines
            .find_map(|line| Some(line.split_once("listening on ")?.1.to_owned()))
            .expect("the daemon did not start");
        let log = Arc::new(Mutex::new(String::new()));
        let kept = Arc::clone(&log);
        std::thread::spawn(move || lines.for_each(|line| *kept.lock().unwrap() += &line));
        Self {
            _process: Running(process),
            url,
            home,
            log,
        }
    }

    fn helper(&self, file: &str) -> PathBuf {
        self.home.path().join("helper").join(file)
    }

    fn calls(&self, what: &str) -> usize {
        let calls = fs::read_to_string(self.helper("calls")).unwrap_or_default();
        calls.lines().filter(|call| call.starts_with(what)).count()
    }

    async fn get(&self, path: &str) -> Response {
        let request = reqwest::Client::new().get(format!("{}{path}", self.url));
        request.bearer_auth(TOKEN).send().await.unwrap()
    }

    async fn info(&self) -> VoiceInfo {
        let answer = self.get("/api/voice").await;
        assert_eq!(answer.status(), StatusCode::OK);
        answer.json().await.unwrap()
    }

    /// What a full update would wait for.
    async fn at_work(&self) -> Vec<String> {
        let answer = self.get("/api/update").await;
        answer.json::<UpdateStatus>().await.unwrap().running
    }

    /// Makes it look installed from a checkout that has a newer daemon.
    fn has_an_update(&self) {
        let repo = self.home.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=a", "-c", "user.email=a@example.com"])
                .args(args)
                .current_dir(&repo)
                .env("HOME", self.home.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        git(&["init", "-qb", "main"]);
        git(&["commit", "-qm", "old", "--allow-empty"]);
        let old = git(&["rev-parse", "HEAD"]);
        fs::write(repo.join("Cargo.toml"), "").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "new"]);
        let source = format!("{}\n{old}{}\n", repo.display(), repo.display());
        fs::write(self.home.path().join("state/source"), source).unwrap();
    }

    async fn load(&self, id: &str) -> Response {
        reqwest::Client::new()
            .post(format!("{}/api/voice/language", self.url))
            .bearer_auth(TOKEN)
            .json(&json!({ "id": id }))
            .send()
            .await
            .unwrap()
    }

    /// By a page that goes away once the helper is at it.
    async fn begin_to_load(&self, id: &str) {
        let before = self.calls("load");
        tokio::select! {
            answer = self.load(id) => panic!("{answer:?}"),
            () = eventually(|| self.calls("load") > before) => {}
        }
    }

    /// Files below the folder for temporary ones and in the state folder.
    fn files(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut dirs = ["tmp", "state"]
            .map(|dir| self.home.path().join(dir))
            .to_vec();
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                match entry.path().is_dir() {
                    true => dirs.push(entry.path()),
                    false => found.push(entry.path()),
                }
            }
        }
        found.sort();
        found
    }
}

#[tokio::test]
async fn a_recording_becomes_text_and_leaves_nothing_behind() {
    let cockpit = Cockpit::start();
    let info = cockpit.info().await;
    assert!(info.available);
    let names: Vec<_> = info
        .languages
        .iter()
        .map(|l| (&*l.id, l.installed))
        .collect();
    let expected = [("en-US", true), ("fr-FR", false), ("de-DE", false)];
    assert_eq!(names, expected);
    cockpit.info().await;
    assert_eq!(cockpit.calls("languages"), 1);

    let before = cockpit.files();
    // More than a pipe holds.
    let samples: Vec<u8> = (0..400_000_u32).map(|n| (n % 251) as u8).collect();
    let answer = speak(&cockpit.url, "en-US", wav(&samples)).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(answer.json::<VoiceText>().await.unwrap().text, TEXT);
    assert!(fs::read(cockpit.helper("heard")).unwrap() == samples);
    let calls = fs::read_to_string(cockpit.helper("calls")).unwrap();
    assert_eq!(calls, "languages\ntranscribe en-US\n");

    // Nobody has to be asked about nothing.
    let silent = speak(&cockpit.url, "en-US", wav(&[])).await;
    assert_eq!(silent.json::<VoiceText>().await.unwrap().text, "");
    assert_eq!(cockpit.calls("transcribe"), 1);

    fs::write(cockpit.helper("fails"), "").unwrap();
    let (status, why) = refusal(speak(&cockpit.url, "en-US", wav(&samples)).await).await;
    assert_eq!(status, 500);
    assert!(why.ends_with("into text: No such model."), "{why}");
    assert_eq!(cockpit.files(), before);
    let log = cockpit.log.lock().unwrap();
    assert!(
        log.contains("speech helper failed") && !log.contains(TEXT),
        "{log}"
    );
}

#[tokio::test]
async fn bad_requests_never_reach_the_helper() {
    let cockpit = Cockpit::start();
    let good = wav(&[1; 320]);
    for id in ["it-IT", "en-us", "--help", "en-US%0A", "en-US;ls", ""] {
        let (status, why) = refusal(speak(&cockpit.url, id, good.clone()).await).await;
        assert_eq!((status, why.contains("language")), (400, true), "{id}");
        assert_eq!(cockpit.load(id).await.status(), 400, "{id}");
    }
    let (status, why) = refusal(speak(&cockpit.url, "de-DE", good.clone()).await).await;
    assert_eq!((status, why.contains("not on the Mac yet")), (409, true));
    for body in [b"OggS and so on".to_vec(), Vec::new(), good[..100].to_vec()] {
        let (status, why) = refusal(speak(&cockpit.url, "en-US", body).await).await;
        assert_eq!((status, why.contains("WAV")), (415, true));
    }
    let large = wav(&vec![0; MAX_VOICE_BYTES]);
    let (status, why) = refusal(speak(&cockpit.url, "en-US", large).await).await;
    assert_eq!((status, why.contains("10 minutes")), (413, true));
    // The largest that is allowed.
    let most = wav(&vec![0; MAX_VOICE_BYTES - 44]);
    assert_eq!(speak(&cockpit.url, "en-US", most).await.status(), 200);
    assert_eq!((cockpit.calls("transcribe"), cockpit.calls("load")), (1, 0));
}

#[tokio::test]
async fn a_language_is_loaded_once_for_all_who_ask() {
    let cockpit = Cockpit::start();
    fs::write(cockpit.helper("offline"), "").unwrap();
    let (status, why) = refusal(cockpit.load("de-DE").await).await;
    assert_eq!((status, why.contains("to be offline")), (500, true));
    fs::remove_file(cockpit.helper("offline")).unwrap();

    // The first page goes away while it waits.
    cockpit.begin_to_load("de-DE").await;
    let (one, two) = tokio::join!(cockpit.load("de-DE"), cockpit.load("de-DE"));
    for answer in [one, two] {
        let info: VoiceInfo = answer.json().await.unwrap();
        let german = info.languages.iter().find(|l| l.id == "de-DE");
        assert!(german.unwrap().installed);
    }
    assert_eq!(cockpit.calls("load"), 2);
    let answer = speak(&cockpit.url, "de-DE", wav(&[1; 320])).await;
    assert_eq!(answer.status(), StatusCode::OK);
}

#[tokio::test]
async fn another_language_does_not_wait_in_silence() {
    let cockpit = Cockpit::start();
    fs::write(cockpit.helper("slow"), "").unwrap();
    cockpit.begin_to_load("de-DE").await;
    let (status, why) = refusal(cockpit.load("fr-FR").await).await;
    assert_eq!(status, 429);
    assert!(why.contains("still loading German (Germany)"), "{why}");
    // What is there already has nothing to wait for.
    assert_eq!(cockpit.load("en-US").await.status(), StatusCode::OK);

    fs::remove_file(cockpit.helper("slow")).unwrap();
    assert_eq!(cockpit.load("de-DE").await.status(), StatusCode::OK);
    assert_eq!(cockpit.calls("load"), 1);
    // French never comes here, but it is tried now.
    assert_eq!(cockpit.load("fr-FR").await.status(), 500);
    assert_eq!(cockpit.calls("load"), 2);
}

#[tokio::test]
async fn an_update_waits_for_dictations_and_languages() {
    let cockpit = Cockpit::start();
    cockpit.has_an_update();
    assert_eq!(cockpit.at_work().await, [""; 0]);

    fs::write(cockpit.helper("slow"), "").unwrap();
    fs::write(cockpit.helper("hangs"), "").unwrap();
    let url = cockpit.url.clone();
    let speaking = tokio::spawn(async move { speak(&url, "en-US", wav(&[1; 320])).await.status() });
    cockpit.begin_to_load("de-DE").await;
    eventually(|| cockpit.calls("transcribe") == 1).await;
    let both = ["A dictation", "Loading German (Germany) for Dictate"];
    assert_eq!(cockpit.at_work().await, both);

    speaking.abort();
    fs::remove_file(cockpit.helper("slow")).unwrap();
    let start = Instant::now();
    while !cockpit.at_work().await.is_empty() {
        assert!(start.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_helper_that_fails_for_once_takes_nothing_away() {
    let cockpit = Cockpit::start();
    let before = cockpit.info().await;
    fs::write(cockpit.helper("broken"), "").unwrap();
    fs::write(cockpit.helper("fails"), "").unwrap();
    // After a failure the helper is asked for its languages again.
    assert_eq!(
        speak(&cockpit.url, "en-US", wav(&[1; 320])).await.status(),
        500
    );
    assert_eq!(cockpit.info().await, before);
    assert_eq!(cockpit.calls("languages"), 2);
    fs::remove_file(cockpit.helper("fails")).unwrap();
    let answer = speak(&cockpit.url, "en-US", wav(&[1; 320])).await;
    assert_eq!(answer.status(), StatusCode::OK);
}

#[tokio::test]
async fn two_at_a_time_and_none_for_a_page_that_has_gone() {
    let cockpit = Cockpit::start();
    fs::write(cockpit.helper("hangs"), "").unwrap();
    let hang = || {
        let url = cockpit.url.clone();
        tokio::spawn(async move { speak(&url, "en-US", wav(&[1; 320])).await })
    };
    let waiting = [hang(), hang()];
    eventually(|| cockpit.calls("transcribe") == 2).await;
    let (status, why) = refusal(speak(&cockpit.url, "en-US", wav(&[1; 320])).await).await;
    assert_eq!((status, why.contains("busy")), (429, true));
    eventually(|| cockpit.helper("pid").exists()).await;
    for request in waiting {
        request.abort();
    }
    // Both places are free again once the helpers are dead.
    fs::remove_file(cockpit.helper("hangs")).unwrap();
    let start = Instant::now();
    while speak(&cockpit.url, "en-US", wav(&[1; 320])).await.status() != StatusCode::OK {
        assert!(start.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pid = fs::read_to_string(cockpit.helper("pid")).unwrap();
    eventually(|| !is_alive(&pid)).await;
}

fn is_alive(pid: &str) -> bool {
    let signal = Command::new("/bin/kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status();
    signal.unwrap().success()
}

#[tokio::test]
async fn a_helper_that_hangs_is_ended() {
    let home = prepare();
    let helper = home.path().join("helper/speech");
    fs::write(home.path().join("helper/hangs"), "").unwrap();
    let settings = settings(home.path(), &helper);
    let mut config = Config::from_lookup(home.path(), |key| {
        let found = settings.iter().find(|(name, _)| *name == key);
        found.map(|(_, value)| value.clone())
    })
    .unwrap();
    config.speech_limit = Duration::from_millis(500);
    let daemon = Daemon::start(config).await.unwrap();
    let url = format!("http://{}", daemon.addresses[0]);
    let (status, why) = refusal(speak(&url, "en-US", wav(&[1; 320])).await).await;
    assert_eq!((status, why.contains("too long")), (504, true));
    let pid = fs::read_to_string(home.path().join("helper/pid")).unwrap();
    eventually(|| !is_alive(&pid)).await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn without_a_helper_there_is_no_microphone() {
    let missing = prepare();
    let nowhere = missing.path().join("helper/none");
    let server = prepare();
    let unused = server.path().join("helper/speech");
    for (home, helper, host) in [(missing, nowhere, "mac"), (server, unused, "server")] {
        let cockpit = Cockpit::start_with(home, &helper, host);
        assert_eq!(cockpit.info().await, VoiceInfo::default());
        let (status, why) = refusal(speak(&cockpit.url, "en-US", wav(&[1; 320])).await).await;
        let named = match host {
            "mac" => "The Mac cannot",
            _ => "The server cannot",
        };
        assert_eq!((status, why.starts_with(named)), (501, true), "{why}");
        assert_eq!(cockpit.load("en-US").await.status(), 501);
        assert_eq!(cockpit.calls("languages"), 0);
    }
}

/// A page keeps what it knows then, instead of taking this for a host without speech.
#[tokio::test]
async fn a_helper_that_never_gave_a_list_is_an_error() {
    let home = prepare();
    fs::write(home.path().join("helper/broken"), "").unwrap();
    let helper = home.path().join("helper/speech");
    let cockpit = Cockpit::start_with(home, &helper, "mac");
    let (status, why) = refusal(cockpit.get("/api/voice").await).await;
    assert_eq!((status, why.contains("could not say")), (500, true));
    let spoken = speak(&cockpit.url, "en-US", wav(&[1; 320])).await;
    assert_eq!(spoken.status(), 500);
    assert_eq!(cockpit.load("en-US").await.status(), 500);
    // It is not asked again each time.
    assert_eq!(cockpit.calls("languages"), 1);
}

/// Builds `deploy/speech.swift` as the installer does and lets it hear `say`, which writes a
/// file here instead of speaking.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn the_real_helper_hears_what_was_said() {
    let run = |program: &str, args: &[&str]| {
        let out = Command::new(program).args(args).output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    let version = run("/usr/bin/sw_vers", &["-productVersion"]).1;
    let major = version.split('.').next().and_then(|v| v.parse().ok());
    // Without the tools xcrun would open a window.
    let can_build =
        run("/usr/bin/xcode-select", &["-p"]).0 && run("/usr/bin/xcrun", &["--find", "swiftc"]).0;
    if major.unwrap_or(0) < 26 || !can_build {
        eprintln!("skipped: this needs macOS 26 and swiftc");
        return;
    }
    let home = prepare();
    let helper = home.path().join("helper/real");
    let machine = run("/usr/bin/uname", &["-m"]).1;
    let target = format!("{}-apple-macosx26.0", machine.trim());
    let source = concat!(env!("CARGO_MANIFEST_DIR"), "/../../deploy/speech.swift");
    let built = Command::new("/usr/bin/xcrun")
        .args([
            "swiftc",
            "-parse-as-library",
            "-O",
            "-target",
            &target,
            "-o",
        ])
        .arg(&helper)
        .arg(source)
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");

    let cockpit = Cockpit::start_with(home, &helper, "mac");
    let info = cockpit.info().await;
    let english = info.languages.iter().find(|l| l.id == "en-US");
    if !english.is_some_and(|l| l.installed) {
        eprintln!("skipped: this Mac has no model for en-US");
        return;
    }
    assert_eq!(english.unwrap().name, "English (United States)");
    let file = cockpit.home.path().join("said.wav");
    let said = Command::new("/usr/bin/say")
        .arg("-o")
        .arg(&file)
        .args(["--data-format=LEI16@16000", "-v", "Samantha"])
        .arg("Open the settings page. [[slnc 3000]] Then write a test.")
        .status()
        .unwrap();
    if !said.success() {
        eprintln!("skipped: this Mac does not have the voice");
        return;
    }
    let answer = speak(&cockpit.url, "en-US", fs::read(&file).unwrap()).await;
    assert_eq!(answer.status(), StatusCode::OK);
    let heard = answer.json::<VoiceText>().await.unwrap().text;
    let plain = heard.to_lowercase().replace(['.', ','], "");
    assert_eq!(plain, "open the settings page then write a test", "{heard}");

    // Silence, and less than a sound.
    for silence in [64_000, 2] {
        let answer = speak(&cockpit.url, "en-US", wav(&vec![0; silence])).await;
        assert_eq!(answer.json::<VoiceText>().await.unwrap().text, "");
    }
}
