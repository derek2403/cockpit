//! Waking the Mac for scheduled prompts, with fakes for `sudo`, `pmset` and `caffeinate`.
//! Nothing here reaches the real ones.

#![cfg(target_os = "macos")]

use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use protocol::{Job, WakeStatus};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;

const TOKEN: &str = "0123456789abcdef-test-token-0123456789";
const PLUGGED: &str = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t80%; charging; 0:30 remaining present: true\n";
const EMPTY: &str = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t9%; discharging; 0:30 remaining present: true\n";
const MINUTE: u64 = 60_000;

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Mac {
    daemon: Running,
    url: String,
    home: TempDir,
}

fn fake(home: &Path, name: &str, script: &str) {
    let path = home.join("tools").join(name);
    let script = format!("#!/bin/sh\ncd '{}'\n{script}\n", home.display());
    fs::write(&path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Mac {
    fn prepare(allowed: bool) -> TempDir {
        let home = tempfile::tempdir().unwrap();
        for dir in ["tools", "w/app", "cc", "ui", "state"] {
            fs::create_dir_all(home.path().join(dir)).unwrap();
        }
        let path = home.path().canonicalize().unwrap();
        fs::write(path.join("battery"), PLUGGED).unwrap();
        fake(&path, "pmset", "cat battery");
        fake(
            &path,
            "caffeinate",
            "echo \"$@\" > held; echo $$ > caffeinate.pid\nwhile kill -0 \"$3\"; do sleep 0.05; done",
        );
        fake(
            &path,
            "sudo",
            "echo \"$@\" >> asked
             if ! [ -e allowed ]; then echo 'sudo: a password is required' >&2; exit 1; fi
             if [ \"$2\" != -l ] && [ -e broken ]; then echo 'Error in scheduling operation'; fi",
        );
        if allowed {
            fs::write(path.join("allowed"), "").unwrap();
        }
        let app = path.join("w/app");
        let open = json!({"folders": [{"name": "app", "path": app, "open": true}]});
        fs::write(path.join("state/folders.json"), open.to_string()).unwrap();
        let trust = json!({"projects": {app.to_str().unwrap(): {"hasTrustDialogAccepted": true}}});
        fs::write(path.join("cc/.claude.json"), trust.to_string()).unwrap();
        home
    }

    fn start_in(home: TempDir) -> Self {
        let path = home.path();
        let tools = path.join("tools");
        let mut process = Command::new(env!("CARGO_BIN_EXE_cockpit"))
            .env_clear()
            .env("HOME", path)
            .env("PATH", format!("{}:/usr/bin:/bin", tools.display()))
            .env("WATCH_ROOT", path.join("w"))
            .env("CLAUDE_DIR", path.join("cc"))
            .env(
                "CLAUDE_BIN",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-claude.sh"),
            )
            .env("COCKPIT_STATE_DIR", path.join("state"))
            // Its folder is read only, which would keep the temporary one from going away.
            .env("COCKPIT_COMMIT_CHECK", "off")
            .env("UI_DIR", path.join("ui"))
            .env("BIND_ADDR", "127.0.0.1:0")
            .env("AGENT_AUTH_TOKEN", TOKEN)
            .current_dir(path)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(process.stderr.take().unwrap())
            .lines()
            .map_while(Result::ok);
        let url = lines
            .find_map(|line| Some(line.split_once("listening on ")?.1.to_owned()))
            .expect("the daemon did not start");
        std::thread::spawn(move || lines.for_each(drop));
        Self {
            daemon: Running(process),
            url,
            home,
        }
    }

    fn start(allowed: bool) -> Self {
        Self::start_in(Self::prepare(allowed))
    }

    /// The daemon gets no chance to clean up.
    fn restart(self) -> Self {
        let Self { daemon, home, .. } = self;
        drop(daemon);
        Self::start_in(home)
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> Value {
        let request = reqwest::Client::new()
            .request(method, format!("{}/api{path}", self.url))
            .bearer_auth(TOKEN);
        let answer = request.json(&body).send().await.unwrap();
        let status = answer.status();
        let body = answer.json().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn status(&self) -> WakeStatus {
        let status = self.call(Method::GET, "/wake", Value::Null).await;
        serde_json::from_value(status).unwrap()
    }

    /// Adds a job, or changes the one with this id, and returns its id.
    async fn job(&self, id: u64, text: &str, when: Value) -> u64 {
        let job = json!({"id": id, "folder": "app", "text": text, "when": when});
        let jobs = self.call(Method::POST, "/jobs", job).await;
        let jobs: Vec<Job> = serde_json::from_value(jobs).unwrap();
        let ids = jobs.iter().map(|job| job.id);
        if id == 0 { ids.max().unwrap() } else { id }
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.home.path().join(file)).unwrap_or_default()
    }

    fn write(&self, file: &str, content: &str) {
        fs::write(self.home.path().join(file), content).unwrap();
    }

    /// What `pmset` was told to do, without what was only asked about.
    fn plans(&self) -> Vec<String> {
        let asked = self.read("asked");
        let plans = asked
            .lines()
            .filter_map(|line| line.strip_prefix("-n /usr/bin/pmset schedule "));
        plans.map(str::to_owned).collect()
    }

    async fn plans_become(&self, expected: &[String]) {
        eventually(|| self.plans().len() >= expected.len()).await;
        self.calm().await;
        assert_eq!(self.plans(), expected);
    }

    /// Lets the daemon do what it might still do.
    async fn calm(&self) {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    fn is_held(&self) -> bool {
        let pid = self.read("caffeinate.pid");
        let pid = pid.trim().parse();
        pid.is_ok_and(|pid| cockpit::live::process_start_ms(pid).is_some())
    }
}

async fn eventually(mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(15), "timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A full minute, so many minutes from now.
fn minutes(n: u64) -> u64 {
    (cockpit::state::now_ms() / MINUTE + n) * MINUTE
}

fn once(at_ms: u64) -> Value {
    json!({"type": "once", "at_ms": at_ms})
}

/// The date of the wake time for a prompt at this time, by the Mac's own `date`.
fn wake(at_ms: u64) -> String {
    let seconds = (at_ms / 1000 - 120).to_string();
    let output = Command::new("/bin/date")
        .args(["-r", &seconds, "+%m/%d/%y %H:%M:%S"])
        .output()
        .unwrap();
    let date = String::from_utf8(output.stdout).unwrap();
    format!("wake {} cockpit", date.trim())
}

fn cancel(at_ms: u64) -> String {
    format!("cancel {}", wake(at_ms))
}

#[tokio::test]
async fn wake_times_follow_the_schedule_across_restarts() {
    let mac = Mac::start(true);
    let status = mac.status().await;
    assert!(status.allowed && status.on && status.next_ms.is_none());
    let [a, b, c] = [60, 90, 120].map(minutes);
    let first = mac.job(0, "a", once(a)).await;
    let mut plans = vec![wake(a)];
    mac.plans_become(&plans).await;
    assert_eq!(mac.status().await.next_ms, Some(a - 2 * MINUTE));
    // The same time twice is one wake.
    let second = mac.job(0, "b", once(a)).await;
    mac.job(second, "b", once(b)).await;
    plans.push(wake(b));
    mac.plans_become(&plans).await;

    // Moved.
    mac.job(first, "a", once(c)).await;
    plans.extend([cancel(a), wake(c)]);
    mac.plans_become(&plans).await;

    let mac = mac.restart();
    mac.calm().await;
    assert_eq!(mac.plans(), plans);
    assert_eq!(mac.status().await.next_ms, Some(b - 2 * MINUTE));
    mac.call(Method::DELETE, &format!("/jobs/{second}"), Value::Null)
        .await;
    plans.push(cancel(b));
    mac.plans_become(&plans).await;

    // Off and on again.
    let status = mac.call(Method::PUT, "/wake", json!({"on": false})).await;
    assert_eq!(status["next_ms"], Value::Null);
    plans.push(cancel(c));
    mac.plans_become(&plans).await;
    let mac = mac.restart();
    assert!(!mac.status().await.on);
    mac.call(Method::PUT, "/wake", json!({"on": true})).await;
    plans.push(wake(c));
    mac.plans_become(&plans).await;
    assert!(!mac.is_held());
    let mode = fs::metadata(mac.home.path().join("state/wake.json")).unwrap();
    assert_eq!(mode.permissions().mode() & 0o777, 0o600);
}

#[tokio::test]
async fn one_that_was_being_set_is_neither_lost_nor_doubled() {
    let home = Mac::prepare(true);
    let at = minutes(60);
    let job = json!({"id": 1, "folder": "app", "text": "a", "when": once(at), "next_ms": at});
    let jobs = json!({"last_id": 1, "jobs": [job]});
    fs::write(home.path().join("state/jobs.json"), jobs.to_string()).unwrap();
    let saved = json!({"on": true, "set": [], "trying": at - 2 * MINUTE});
    fs::write(home.path().join("state/wake.json"), saved.to_string()).unwrap();
    let mac = Mac::start_in(home);
    mac.plans_become(&[cancel(at), wake(at)]).await;
}

#[tokio::test]
async fn only_the_soonest_are_planned() {
    let mac = Mac::start(true);
    for n in 1..=6 {
        mac.job(0, "a", once(minutes(n * 30))).await;
        eventually(|| mac.plans().len() as u64 == n.min(5)).await;
    }
    mac.calm().await;
    assert_eq!(mac.plans().len(), 5);
    let at = minutes(20);
    mac.job(0, "a", once(at)).await;
    eventually(|| mac.plans().len() == 7).await;
    assert_eq!(mac.plans()[5..], [cancel(minutes(150)), wake(at)]);
}

#[tokio::test]
async fn without_permission_it_only_stays_awake() {
    let mac = Mac::start(false);
    for n in 0..4 {
        mac.job(0, "a", once(minutes(60 + n))).await;
    }
    eventually(|| !mac.read("asked").is_empty()).await;
    mac.calm().await;
    // Asked once, however often the schedule changes, and never told anything.
    assert_eq!(mac.read("asked").lines().count(), 1);
    assert!(mac.read("asked").starts_with("-n -l /usr/bin/pmset "));
    assert!(!mac.is_held());
    let status = mac.status().await;
    assert!(!status.allowed && status.next_ms.is_none() && status.problem.is_none());
    let command = status.command;
    assert!(command.starts_with("sudo '/") && command.ends_with("/cockpit' wake install"));

    mac.job(0, "a", once(minutes(3))).await;
    eventually(|| mac.is_held()).await;
    assert_eq!(mac.read("held"), format!("-i -w {}\n", mac.daemon.0.id()));

    // Looking again is enough once it is allowed.
    mac.write("allowed", "");
    assert!(mac.status().await.allowed);
    eventually(|| mac.plans().len() == 4).await;
}

#[tokio::test]
async fn a_failure_is_told_and_tried_again_on_request() {
    let mac = Mac::start(true);
    mac.write("broken", "");
    let at = minutes(60);
    mac.job(0, "a", once(at)).await;
    mac.plans_become(&[wake(at)]).await;
    let problem = mac.status().await.problem.unwrap();
    assert_eq!(problem, "Error in scheduling operation");
    fs::remove_file(mac.home.path().join("broken")).unwrap();
    mac.status().await;
    eventually(|| mac.plans().last() == Some(&wake(at)) && mac.plans().len() >= 2).await;
    mac.calm().await;
    let status = mac.status().await;
    assert_eq!(
        (status.problem, status.next_ms),
        (None, Some(at - 2 * MINUTE))
    );
}

#[tokio::test]
async fn every_minute_needs_no_wake_times() {
    let mac = Mac::start(true);
    let line = json!({"type": "cron", "line": "* * * * *"});
    let id = mac.job(0, "a", line).await;
    eventually(|| mac.is_held()).await;
    let pid = mac.read("caffeinate.pid");
    for _ in 0..3 {
        mac.call(Method::POST, &format!("/jobs/{id}/run"), Value::Null)
            .await;
        mac.calm().await;
    }
    assert!(mac.plans().is_empty(), "{:?}", mac.plans());
    // One process all the time.
    assert!(mac.is_held() && mac.read("caffeinate.pid") == pid);
    mac.call(Method::DELETE, &format!("/jobs/{id}"), Value::Null)
        .await;
    eventually(|| !mac.is_held()).await;
}

#[tokio::test]
async fn stays_awake_while_a_scheduled_prompt_runs() {
    let mac = Mac::start(true);
    let far = once(minutes(600));
    let id = mac.job(0, "hold", far.clone()).await;
    mac.calm().await;
    assert!(!mac.is_held());
    let run = format!("/jobs/{id}/run");
    mac.call(Method::POST, &run, Value::Null).await;
    eventually(|| mac.is_held()).await;
    eventually(|| mac.home.path().join("started").exists()).await;
    mac.calm().await;
    assert!(mac.is_held());
    // The user's own choice is another matter.
    let awake = mac.call(Method::GET, "/mac/awake", Value::Null).await;
    assert_eq!(awake["choice"], "off");
    mac.write("go", "");
    eventually(|| !mac.is_held()).await;

    // Not on an empty battery, and not after the daemon.
    fs::remove_file(mac.home.path().join("go")).unwrap();
    mac.write("battery", EMPTY);
    let before = mac.read("caffeinate.pid");
    mac.call(Method::POST, &run, Value::Null).await;
    mac.calm().await;
    assert_eq!(mac.read("caffeinate.pid"), before);
    mac.write("battery", PLUGGED);
    mac.job(0, "a", once(minutes(3))).await;
    eventually(|| mac.is_held()).await;
    let pid = mac.daemon.0.id().to_string();
    let killed = Command::new("/bin/kill").arg(&pid).status().unwrap();
    assert!(killed.success());
    eventually(|| !mac.is_held()).await;
}

#[test]
fn the_commands_need_root_and_the_right_words() {
    // SAFETY: it only returns a number.
    assert_ne!(unsafe { libc::geteuid() }, 0, "not to be run as root");
    let run = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cockpit"));
        let output = command.env_clear().arg("wake").args(args).output().unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    for word in ["install", "uninstall"] {
        let error = run(&[word]);
        assert!(error.contains("needs sudo. Run: sudo '/"), "{error}");
        assert!(error.trim().ends_with(&format!("' wake {word}")));
    }
    assert!(run(&[]).contains("install or uninstall"));
    assert!(run(&["install", "now"]).contains("nothing else"));
}
