//! The Mac itself: keeping it awake, how it is doing, what runs on it, and its clipboard.
//! What is on the clipboard is private: never log or store it.

mod heat;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::Duration,
};

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
};
use protocol::{
    AwakeEnd, AwakeFor, Battery, ClipboardText, DashboardEvent, KeepAwake, LOW_BATTERY_PERCENT,
    MAX_CLIPBOARD_BYTES, MacProcess, MacStatus, MemoryPressure, SetAwake, StopProcess, Stopped,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    sync::Notify,
    time::{Instant, sleep, timeout},
};

use crate::{
    config::scrubbed_env,
    live::process_start_ms,
    process,
    routes::{ApiFailure, Reply, bad_request, blocking, internal},
    state::{Shared, lock, now_ms, read_private, write_private},
};

/// Room for the text with JSON escapes, which can take six bytes for one.
pub const MAX_CLIPBOARD_BODY: usize = 6 * MAX_CLIPBOARD_BYTES + 1024;
const HOUR_MS: u64 = 3_600_000;
/// While the Mac is kept awake: how often the battery and the clock are looked at. Timers
/// stand still while it sleeps, so none runs for the whole time.
const LOOK_EVERY: Duration = Duration::from_secs(60);
const TOOL_LIMIT: Duration = Duration::from_secs(5);
/// The sensors take a third of a second.
const HEAT_LIMIT: Duration = Duration::from_secs(2);
const MAX_TOOL_OUTPUT: usize = 4 << 20;
/// How long a stopped process gets before the user hears that it is still there.
const STOP_LIMIT: Duration = Duration::from_secs(3);
/// How many need the most CPU, and how many the most memory.
const BUSIEST: usize = 3;
/// Less CPU than this, in percent of a core, is not worth a line.
const BUSY_PERCENT: f32 = 5.0;

// ---------------------------------------------------------------- Tools of macOS

/// First on the daemon's `PATH`, then where macOS has them, as launchd's is short.
pub(crate) fn tool(name: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let usual = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from);
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .chain(usual)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| name.into())
}

pub(crate) fn command(name: &str, args: &[&str]) -> Command {
    let mut command = Command::new(tool(name));
    command.args(args).current_dir("/").kill_on_drop(true);
    for key in scrubbed_env() {
        command.env_remove(key);
    }
    // Dots in numbers, whatever the user's language.
    command.env("LC_ALL", "C");
    command
}

/// Runs a tool to its end. Output beyond `limit` is cut off, and its errors are left alone.
async fn run(command: Command, input: &[u8], limit: usize) -> io::Result<Vec<u8>> {
    run_with(command, input, limit, false).await
}

async fn run_with(
    mut command: Command,
    input: &[u8],
    limit: usize,
    lenient: bool,
) -> io::Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let stdout = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let work = async {
        stdin.write_all(input).await?;
        drop(stdin);
        let mut output = Vec::new();
        let mut stdout = stdout.take(limit as u64);
        stdout.read_to_end(&mut output).await?;
        let done = output.len() == limit || child.wait().await?.success();
        // `lsof` also fails when it could not look at everything.
        match done || (lenient && !output.is_empty()) {
            true => Ok(output),
            false => Err(io::Error::other("it failed")),
        }
    };
    timeout(TOOL_LIMIT, work).await?
}

async fn text_of(name: &str, args: &[&str]) -> Option<String> {
    let output = run(command(name, args), b"", MAX_TOOL_OUTPUT).await;
    let output = output.inspect_err(|e| tracing::warn!("{name} does not answer: {e}"));
    Some(String::from_utf8_lossy(&output.ok()?).into_owned())
}

// ---------------------------------------------------------------- Keep awake

pub struct Mac {
    path: PathBuf,
    /// Held while the file is written, so memory and file change together.
    awake: Mutex<KeepAwake>,
    changed: Notify,
    /// Processes that were asked to end, by pid and start. Only these can be killed.
    asked: Mutex<HashSet<(i32, u64)>>,
}

impl Mac {
    pub fn load(state_dir: &Path) -> Self {
        let path = state_dir.join("awake.json");
        Self {
            awake: Mutex::new(read_private(&path)),
            path,
            changed: Notify::new(),
            asked: Mutex::default(),
        }
    }

    /// Blocking, as a write may be under way.
    /// Whether the user wants it to stay awake now.
    pub(crate) fn is_kept_awake(&self) -> bool {
        self.awake().choice != AwakeFor::Off
    }

    fn awake(&self) -> KeepAwake {
        *lock(&self.awake)
    }

    /// Blocking.
    fn set(&self, wanted: KeepAwake) -> io::Result<()> {
        let mut awake = lock(&self.awake);
        write_private(&self.path, &serde_json::to_vec(&wanted)?)?;
        *awake = wanted;
        Ok(())
    }

    /// Turns it off, unless the user has made another choice meanwhile. Blocking.
    fn end(&self, was: KeepAwake, reason: Option<AwakeEnd>) -> bool {
        let mut awake = lock(&self.awake);
        if *awake != was {
            return false;
        }
        *awake = KeepAwake {
            ended: reason,
            ..KeepAwake::default()
        };
        let saved = serde_json::to_vec(&*awake).map_err(io::Error::from);
        if let Err(e) = saved.and_then(|json| write_private(&self.path, &json)) {
            tracing::warn!("cannot save {}: {e}", self.path.display());
        }
        true
    }
}

pub(crate) fn is_low(battery: Option<Battery>) -> bool {
    battery.is_some_and(|b| !b.on_power && b.percent < LOW_BATTERY_PERCENT)
}

/// `-i` also holds on battery, unlike `-s`, and lets the display sleep. With `-w` it ends
/// with the daemon, however that ends.
pub(crate) fn caffeinate() -> io::Result<Child> {
    let daemon = std::process::id().to_string();
    command("caffeinate", &["-i", "-w", &daemon])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

/// Does what [`Mac::awake`] says until the daemon stops, and picks it up after a restart.
pub async fn keep_awake(state: Shared) {
    let mut running: Option<Child> = None;
    loop {
        let shared = state.clone();
        let Ok(now) = blocking(move || shared.mac.awake()).await else {
            return;
        };
        let left = now.until_ms.map(|until| until.saturating_sub(now_ms()));
        let is_on = now.choice != AwakeFor::Off;
        let mut end = None;
        if is_on && left == Some(0) {
            end = Some(None);
        } else if is_on && is_low(battery().await) {
            end = Some(Some(AwakeEnd::LowBattery));
        } else if is_on && running.is_none() {
            match caffeinate() {
                Ok(child) => running = Some(child),
                Err(e) => {
                    tracing::error!("cannot run caffeinate: {e}");
                    end = Some(Some(AwakeEnd::Failed));
                }
            }
        }
        if (!is_on || end.is_some())
            && let Some(mut child) = running.take()
        {
            let _ = child.kill().await;
        }
        if let Some(reason) = end {
            finish(&state, now, reason).await;
            continue;
        }
        let pause = left.map_or(LOOK_EVERY, |ms| Duration::from_millis(ms).min(LOOK_EVERY));
        tokio::select! {
            () = state.shutdown.cancelled() => break,
            () = state.mac.changed.notified() => {}
            () = sleep(pause), if is_on => {}
            _ = ended(&mut running) => {
                running = None;
                tracing::warn!("caffeinate has ended by itself");
                finish(&state, now, Some(AwakeEnd::Failed)).await;
            }
        }
    }
    if let Some(mut child) = running {
        let _ = child.kill().await;
    }
}

async fn ended(child: &mut Option<Child>) {
    match child {
        Some(child) => drop(child.wait().await),
        None => std::future::pending().await,
    }
}

async fn finish(state: &Shared, was: KeepAwake, reason: Option<AwakeEnd>) {
    let shared = state.clone();
    if blocking(move || shared.mac.end(was, reason))
        .await
        .is_ok_and(|ended| ended)
    {
        state.notify(DashboardEvent::AwakeChanged);
    }
}

pub async fn awake(State(state): State<Shared>) -> Reply<KeepAwake> {
    blocking(move || state.mac.awake()).await.map(Json)
}

pub async fn set_awake(
    State(state): State<Shared>,
    body: Result<Json<SetAwake>, JsonRejection>,
) -> Reply<KeepAwake> {
    let Json(SetAwake { choice }) = body.map_err(|e| ApiFailure(e.status(), e.body_text()))?;
    if choice != AwakeFor::Off && is_low(battery().await) {
        return Err(bad_request(&format!(
            "The battery is below {LOW_BATTERY_PERCENT}%. Connect the Mac to power first."
        )));
    }
    let hours = match choice {
        AwakeFor::Off | AwakeFor::UntilOff => None,
        AwakeFor::OneHour => Some(1),
        AwakeFor::FourHours => Some(4),
    };
    let wanted = KeepAwake {
        choice,
        until_ms: hours.map(|hours| now_ms() + hours * HOUR_MS),
        ended: None,
    };
    let shared = state.clone();
    blocking(move || shared.mac.set(wanted))
        .await?
        .map_err(|e| {
            tracing::error!("cannot save awake.json: {e}");
            internal()
        })?;
    state.mac.changed.notify_one();
    state.notify(DashboardEvent::AwakeChanged);
    Ok(Json(wanted))
}

// ---------------------------------------------------------------- Status

pub(crate) async fn battery() -> Option<Battery> {
    parse_battery(&text_of("pmset", &["-g", "batt"]).await?)
}

/// The first line names the source, and that of the battery has
/// `80%; discharging; 4:11 remaining` in it.
fn parse_battery(text: &str) -> Option<Battery> {
    let line = text.lines().find(|line| line.contains("InternalBattery"))?;
    let (before, after) = line.split_once("%;")?;
    let digits = before.rsplit(|c: char| !c.is_ascii_digit()).next()?;
    Some(Battery {
        percent: digits.parse().ok()?,
        on_power: text.lines().next()?.contains("AC Power"),
        charging: after.trim_start().starts_with("charging"),
    })
}

/// Free and total bytes of the volume with the home folder.
#[allow(
    clippy::useless_conversion,
    reason = "blocks are counted in 32 bits on macOS and in 64 on Linux"
)]
pub(crate) fn disk(home: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(home.as_os_str().as_bytes()).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `path` ends with a zero, and an all-zero `statvfs` is valid.
    let info = unsafe {
        let done = libc::statvfs(path.as_ptr(), info.as_mut_ptr()) == 0;
        done.then(|| info.assume_init())?
    };
    let bytes = |blocks| u64::from(blocks) * info.f_frsize;
    Some((bytes(info.f_bavail), bytes(info.f_blocks)))
}

/// A value that the kernel keeps under a name.
#[cfg(target_os = "macos")]
fn kernel<const SIZE: usize>(name: &std::ffi::CStr) -> Option<[u8; SIZE]> {
    let mut value = [0_u8; SIZE];
    let mut size = SIZE;
    // SAFETY: the kernel writes at most `size` bytes into `value`.
    let done = unsafe {
        let value = value.as_mut_ptr().cast();
        libc::sysctlbyname(name.as_ptr(), value, &mut size, std::ptr::null_mut(), 0)
    };
    (done == 0 && size == SIZE).then_some(value)
}

#[derive(Default, Debug, PartialEq)]
struct Memory {
    total: Option<u64>,
    free_percent: Option<u8>,
    pressure: Option<MemoryPressure>,
}

#[cfg(target_os = "macos")]
fn memory() -> Memory {
    let free = kernel(c"kern.memorystatus_level").map(i32::from_ne_bytes);
    Memory {
        total: kernel(c"hw.memsize").map(u64::from_ne_bytes),
        free_percent: free.and_then(|percent| percent.try_into().ok()),
        pressure: memory_pressure(),
    }
}

#[cfg(target_os = "macos")]
fn memory_pressure() -> Option<MemoryPressure> {
    let level = kernel(c"kern.memorystatus_vm_pressure_level").map(i32::from_ne_bytes)?;
    Some(match level {
        ..=1 => MemoryPressure::Normal,
        2..=3 => MemoryPressure::High,
        _ => MemoryPressure::Critical,
    })
}

#[cfg(target_os = "linux")]
fn memory() -> Memory {
    std::fs::read_to_string("/proc/meminfo")
        .map(|text| parse_meminfo(&text))
        .unwrap_or_default()
}

#[cfg(any(target_os = "linux", test))]
fn parse_meminfo(text: &str) -> Memory {
    let kib = |key: &str| {
        let mut fields = text
            .lines()
            .find_map(|line| line.strip_prefix(key))?
            .split_ascii_whitespace();
        let value = fields.next()?.parse::<u64>().ok()?;
        (fields.next()? == "kB").then_some(value)
    };
    let total = kib("MemTotal:")
        .filter(|&n| n > 0)
        .and_then(|n| n.checked_mul(1024));
    // MemAvailable includes reclaimable cache. Linux has no macOS pressure level.
    let free_percent = total.and_then(|bytes| {
        let available = kib("MemAvailable:")?.checked_mul(1024)?;
        (available <= bytes).then(|| (u128::from(available) * 100 / u128::from(bytes)) as u8)
    });
    Memory {
        total,
        free_percent,
        pressure: None,
    }
}

fn load() -> Option<f64> {
    let mut load = [0_f64];
    // SAFETY: there is room for the one number that is asked for.
    (unsafe { libc::getloadavg(load.as_mut_ptr(), 1) } == 1).then_some(load[0])
}

#[cfg(target_os = "linux")]
use crate::live::booted_ms;

#[cfg(target_os = "macos")]
fn booted_ms() -> Option<u64> {
    // A `timeval`: seconds, microseconds and padding.
    let time: [u8; 16] = kernel(c"kern.boottime")?;
    let seconds = i64::from_ne_bytes(time[..8].try_into().ok()?);
    Some(u64::try_from(seconds).ok()? * 1000)
}

pub async fn status(State(state): State<Shared>) -> Reply<MacStatus> {
    let heat = timeout(HEAT_LIMIT, tokio::task::spawn_blocking(heat::read));
    let (battery, table, heat) = tokio::join!(battery(), Table::read(), heat);
    let temperature = heat.ok().and_then(Result::ok).flatten();
    blocking(move || {
        let home = &state.config.home;
        let (servers, busiest) = table.map_or_else(Default::default, |table| {
            table.lists(home, state.config.host)
        });
        let disk = (state.config.disk)(home);
        let memory = memory();
        Json(MacStatus {
            awake: state.mac.awake(),
            battery,
            disk_free: disk.map(|(free, _)| free),
            disk_total: disk.map(|(_, total)| total),
            memory_pressure: memory.pressure,
            memory_free_percent: memory.free_percent,
            memory_total: memory.total,
            load: load(),
            cores: std::thread::available_parallelism().map_or(1, usize::from),
            temperature,
            booted_ms: booted_ms(),
            servers,
            busiest,
        })
    })
    .await
}

// ---------------------------------------------------------------- Processes

#[derive(Debug, Clone, Copy, PartialEq)]
struct Row {
    parent: i32,
    group: i32,
    user: u32,
    cpu_percent: f32,
    memory: u64,
}

/// All processes at one moment.
struct Table {
    rows: HashMap<i32, Row>,
    ports: HashMap<i32, Vec<u16>>,
    me: i32,
    user: u32,
    /// The daemon, what started it, and all that it has started.
    own: HashSet<i32>,
}

impl Table {
    async fn read() -> Option<Self> {
        let user = user();
        let id = user.to_string();
        let lsof = [
            "-nP",
            "-w",
            "-a",
            "-u",
            &id,
            "-iTCP",
            "-sTCP:LISTEN",
            "-Fpn",
        ];
        let ports = run_with(command("lsof", &lsof), b"", MAX_TOOL_OUTPUT, true);
        let (rows, ports) = tokio::join!(rows(), ports);
        let ports = parse_ports(&String::from_utf8_lossy(&ports.unwrap_or_default()));
        Some(Self::new(rows?, ports, std::process::id() as i32, user))
    }

    fn new(rows: HashMap<i32, Row>, ports: HashMap<i32, Vec<u16>>, me: i32, user: u32) -> Self {
        let own = own(&rows, me);
        Self {
            rows,
            ports,
            me,
            user,
            own,
        }
    }

    /// Why this process is not to be stopped from here.
    fn kept(&self, pid: i32) -> Option<&'static str> {
        const SYSTEM: Option<&str> = Some("Part of macOS");
        let Some(row) = self.rows.get(&pid) else {
            return SYSTEM;
        };
        if self.own.contains(&pid) {
            return Some("Belongs to cockpit");
        }
        if pid <= 1 {
            return SYSTEM;
        }
        if row.user != self.user {
            return Some("Runs as another user");
        }
        match executable(pid) {
            Some(path) if is_system(&path, row.parent) => SYSTEM,
            Some(path) if is_connection(&path) => Some("Connects your devices"),
            Some(_) => None,
            None => SYSTEM,
        }
    }

    fn describe(&self, pid: i32, home: &Path, host: protocol::HostKind) -> Option<MacProcess> {
        let row = self.rows.get(&pid)?;
        Some(MacProcess {
            pid,
            started_ms: process_start_ms(pid),
            name: full_name(pid)?,
            ports: self.ports.get(&pid).cloned().unwrap_or_default(),
            folder: folder(pid).and_then(|folder| shorten(&folder, home)),
            cpu_percent: row.cpu_percent,
            memory: row.memory,
            kept: self
                .kept(pid)
                .map(|why| crate::config::host_text(host, why)),
        })
    }

    /// What listens on a port, and what else is busy.
    fn lists(&self, home: &Path, host: protocol::HostKind) -> (Vec<MacProcess>, Vec<MacProcess>) {
        let mut servers: Vec<_> = self
            .ports
            .keys()
            .filter(|&&pid| pid != self.me && self.is_dev(pid, home))
            .filter_map(|&pid| self.describe(pid, home, host))
            .collect();
        servers.sort_by_key(|server| server.ports.first().copied());

        let listed: HashSet<_> = servers.iter().map(|server| server.pid).collect();
        let mut others: Vec<_> = self
            .rows
            .iter()
            .filter(|(pid, _)| **pid > 0 && **pid != self.me && !listed.contains(pid))
            .collect();
        others.sort_by(|a, b| b.1.cpu_percent.total_cmp(&a.1.cpu_percent));
        let by_cpu = others.iter().take(BUSIEST);
        let mut busiest: Vec<i32> = by_cpu
            .filter(|(_, row)| row.cpu_percent >= BUSY_PERCENT)
            .map(|(pid, _)| **pid)
            .collect();
        others.sort_by_key(|(_, row)| std::cmp::Reverse(row.memory));
        for (pid, _) in others.into_iter().take(BUSIEST) {
            if !busiest.contains(pid) {
                busiest.push(*pid);
            }
        }
        let busiest = busiest.into_iter();
        let busiest = busiest
            .filter_map(|pid| self.describe(pid, home, host))
            .collect();
        (servers, busiest)
    }

    /// Apps listen as well, to talk among their own processes. Those started in a project are
    /// of interest all the same, such as a Python from its framework.
    fn is_dev(&self, pid: i32, home: &Path) -> bool {
        let (Some(row), Some(path)) = (self.rows.get(&pid), executable(pid)) else {
            return false;
        };
        let library = home.join("Library");
        let is_app = path.starts_with("/Applications")
            || path.starts_with(home.join("Applications"))
            || path.starts_with(&library);
        let in_project = || {
            folder(pid).is_some_and(|folder| {
                folder != home && folder.starts_with(home) && !folder.starts_with(&library)
            })
        };
        !is_system(&path, row.parent) && (!is_app || in_project())
    }
}

fn user() -> u32 {
    // SAFETY: getuid has no memory effects and cannot fail.
    unsafe { libc::getuid() }
}

/// `ps` may see the processes of all users, which this one may not. Numbers only: names can
/// be set by a process, to its arguments for one.
async fn rows() -> Option<HashMap<i32, Row>> {
    let columns = ["-axo", "pid=,ppid=,pgid=,uid=,pcpu=,rss="];
    Some(parse_rows(&text_of("ps", &columns).await?))
}

fn parse_rows(text: &str) -> HashMap<i32, Row> {
    let row = |line: &str| {
        let mut fields = line.split_whitespace();
        let pid = fields.next()?.parse().ok()?;
        let row = Row {
            parent: fields.next()?.parse().ok()?,
            group: fields.next()?.parse().ok()?,
            user: fields.next()?.parse().ok()?,
            cpu_percent: fields.next()?.parse().ok()?,
            memory: fields.next()?.parse::<u64>().ok()? << 10,
        };
        Some((pid, row))
    };
    text.lines().filter_map(row).collect()
}

/// `lsof -F pn`: a line `p<pid>`, then `n<address>:<port>` for each socket.
fn parse_ports(text: &str) -> HashMap<i32, Vec<u16>> {
    let mut ports: BTreeMap<i32, Vec<u16>> = BTreeMap::new();
    let mut pid = None;
    for line in text.lines() {
        if let Some(id) = line.strip_prefix('p') {
            pid = id.parse().ok();
        } else if let (Some(pid), Some(name)) = (pid, line.strip_prefix('n'))
            && let Some(port) = name.rsplit(':').next().and_then(|port| port.parse().ok())
        {
            ports.entry(pid).or_default().push(port);
        }
    }
    for ports in ports.values_mut() {
        ports.sort_unstable();
        ports.dedup();
    }
    ports.into_iter().collect()
}

/// The daemon, its ancestors and its descendants. Those of its Claude runs and terminals that
/// have lost their parent are still in the same group.
fn own(rows: &HashMap<i32, Row>, me: i32) -> HashSet<i32> {
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for (&pid, row) in rows {
        children.entry(row.parent).or_default().push(pid);
    }
    let mut found = HashSet::from([me]);
    let mut groups = HashSet::new();
    // Under launchd the daemon leads its group; started by hand, it shares that of others.
    let my_group = rows.get(&me).map(|row| row.group);
    let is_ours = |group| group == me || Some(group) != my_group;
    loop {
        let mut next: Vec<i32> = found.iter().copied().collect();
        while let Some(pid) = next.pop() {
            if let Some(row) = rows.get(&pid).filter(|row| is_ours(row.group)) {
                groups.insert(row.group);
            }
            let below = children.get(&pid).into_iter().flatten();
            next.extend(below.filter(|&&child| found.insert(child)));
        }
        let known = found.len();
        let members = rows.iter().filter(|(_, row)| groups.contains(&row.group));
        found.extend(members.map(|(&pid, _)| pid));
        if found.len() == known {
            break;
        }
    }
    let mut above = me;
    while let Some(row) = rows.get(&above).filter(|row| row.parent > 0) {
        above = row.parent;
        if !found.insert(above) {
            break;
        }
    }
    found
}

/// The kernel cuts names off, which the file still has in full.
fn full_name(pid: i32) -> Option<String> {
    let name = process::name(pid)?;
    let path = executable(pid);
    let file = path.as_deref().and_then(Path::file_name);
    let file = file.map(|file| file.to_string_lossy().into_owned());
    Some(file.filter(|file| file.starts_with(&name)).unwrap_or(name))
}

/// Whether macOS runs it, not the user.
fn is_system(path: &Path, parent: i32) -> bool {
    let within = |dirs: &[&str]| dirs.iter().any(|dir| path.starts_with(dir));
    within(&[
        "/System",
        "/usr/libexec",
        "/usr/sbin",
        "/sbin",
        "/Library/Apple",
    ]) || (parent == 1 && within(&["/usr/bin", "/bin"]))
}

/// Without Tailscale, whoever is away from the Mac could not reach it any more.
fn is_connection(path: &Path) -> bool {
    path.components().any(|part| {
        let name = part.as_os_str().to_string_lossy().to_lowercase();
        name.starts_with("tailscale") || name == "io.tailscale.ipn.macsys"
    })
}

fn shorten(folder: &Path, home: &Path) -> Option<String> {
    if folder == Path::new("/") {
        return None;
    }
    Some(match folder.strip_prefix(home) {
        Ok(inside) if inside.as_os_str().is_empty() => "~".into(),
        Ok(inside) => format!("~/{}", inside.display()),
        Err(_) => folder.display().to_string(),
    })
}

#[cfg(target_os = "macos")]
fn executable(pid: i32) -> Option<PathBuf> {
    let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the pointer and the size describe `buffer`, which outlives the call.
    let length = unsafe {
        let size = buffer.len() as u32;
        libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), size)
    };
    buffer.truncate(usize::try_from(length).ok().filter(|&n| n > 0)?);
    Some(path_from(buffer))
}

/// The folder a process runs in, if it is one of this user's.
#[cfg(target_os = "macos")]
fn folder(pid: i32) -> Option<PathBuf> {
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: the kernel writes at most `size` bytes into `info`, and an all-zero
    // `proc_vnodepathinfo` is valid.
    let info = unsafe {
        let to = info.as_mut_ptr().cast();
        let n = libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, to, size);
        (n == size).then(|| info.assume_init())?
    };
    let path = info.pvi_cdir.vip_path.as_flattened().iter();
    let path: Vec<u8> = path.map(|&c| c as u8).take_while(|&c| c != 0).collect();
    (!path.is_empty()).then(|| path_from(path))
}

#[cfg(target_os = "linux")]
fn executable(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(target_os = "linux")]
fn folder(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(target_os = "macos")]
fn path_from(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(bytes).into()
}

pub async fn stop(
    State(state): State<Shared>,
    body: Result<Json<StopProcess>, JsonRejection>,
) -> Reply<Stopped> {
    let Json(wanted) = body.map_err(|e| ApiFailure(e.status(), e.body_text()))?;
    let StopProcess {
        pid,
        started_ms,
        force,
    } = wanted;
    let refuse = |why: &str| {
        ApiFailure(
            StatusCode::FORBIDDEN,
            crate::config::host_text(state.config.host, why),
        )
    };
    let is_it = move || process_start_ms(pid) == Some(started_ms);
    if pid <= 1 {
        return Err(bad_request("That is not a process that can be stopped"));
    }
    let rows = rows().await.ok_or_else(internal)?;
    let table = Table::new(rows, HashMap::new(), std::process::id() as i32, user());
    if !is_it() {
        return Ok(Json(Stopped { gone: true }));
    }
    if let Some(why) = table.kept(pid) {
        return Err(refuse(&format!("It cannot be stopped from here: {why}")));
    }
    if force && !lock(&state.mac.asked).contains(&(pid, started_ms)) {
        return Err(refuse("It has to be asked to end first"));
    }
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    // Checked again right before, as the pid could belong to another process by now.
    if !is_it() {
        return Ok(Json(Stopped { gone: true }));
    }
    // SAFETY: kill has no memory effects, and the pid is one process, not a group.
    if unsafe { libc::kill(pid, signal) } != 0 {
        let e = io::Error::last_os_error();
        if is_it() {
            tracing::warn!("cannot stop process {pid}: {e}");
            return Err(refuse("macOS does not let cockpit stop it"));
        }
    }
    tracing::info!("sent signal {signal} to process {pid}");
    {
        let mut asked = lock(&state.mac.asked);
        asked.retain(|&(pid, started)| process_start_ms(pid) == Some(started));
        asked.insert((pid, started_ms));
    }
    let sent = Instant::now();
    while is_it() && sent.elapsed() < STOP_LIMIT {
        sleep(Duration::from_millis(50)).await;
    }
    Ok(Json(Stopped { gone: !is_it() }))
}

// ---------------------------------------------------------------- Clipboard

/// The kind of content and a number that changes with it, but nothing of the content.
const LOOK: &str = "
ObjC.import('AppKit');
const board = $.NSPasteboard.generalPasteboard;
const types = (board.types.js || []).map(type => type.js);
const hidden = ['org.nspasteboard.ConcealedType', 'com.agilebits.onepassword'];
const kind = types.some(type => hidden.includes(type)) ? 'concealed'
  : types.includes('public.utf8-plain-text') ? 'text' : 'none';
`${board.changeCount} ${kind}`";

fn unavailable() -> ApiFailure {
    ApiFailure(
        StatusCode::INTERNAL_SERVER_ERROR,
        "The clipboard of the Mac does not answer. It may be asking for permission on its screen."
            .into(),
    )
}

/// With UTF-8 whatever launchd has set.
fn clipboard_command(name: &str) -> Command {
    let mut command = command(name, &[]);
    command.env("LC_ALL", "en_US.UTF-8");
    command.env("LANG", "en_US.UTF-8");
    command
}

pub async fn clipboard() -> Reply<ClipboardText> {
    let look = || text_of("osascript", &["-l", "JavaScript", "-e", LOOK]);
    let before = look().await.ok_or_else(unavailable)?;
    match before.split_whitespace().nth(1) {
        Some("text") => {}
        Some("concealed") => {
            return Err(ApiFailure(
                StatusCode::FORBIDDEN,
                "What is on the Mac's clipboard is marked as secret, as password managers do, so \
                 it stays there."
                    .into(),
            ));
        }
        _ => return Err(bad_request("There is no text on the Mac's clipboard.")),
    }
    let text = run(clipboard_command("pbpaste"), b"", MAX_CLIPBOARD_BYTES + 1)
        .await
        .map_err(|_| unavailable())?;
    // Something else, perhaps a secret, may have come in between.
    if look().await.ok_or_else(unavailable)? != before {
        return Err(ApiFailure(
            StatusCode::CONFLICT,
            "The Mac's clipboard has just changed. Try again.".into(),
        ));
    }
    if text.len() > MAX_CLIPBOARD_BYTES {
        return Err(too_long());
    }
    let text = String::from_utf8_lossy(&text).into_owned();
    Ok(Json(ClipboardText { text }))
}

pub async fn set_clipboard(body: Result<Json<ClipboardText>, JsonRejection>) -> Reply<()> {
    // The reason in the rejection can quote the text.
    let Json(ClipboardText { text }) = body.map_err(|e| match e.status() {
        StatusCode::PAYLOAD_TOO_LARGE => too_long(),
        status => ApiFailure(status, "that is not a text for the clipboard".into()),
    })?;
    if text.is_empty() {
        return Err(bad_request("There is no text to send."));
    }
    if text.len() > MAX_CLIPBOARD_BYTES {
        return Err(too_long());
    }
    run(
        clipboard_command("pbcopy"),
        text.as_bytes(),
        MAX_TOOL_OUTPUT,
    )
    .await
    .map_err(|_| unavailable())?;
    Ok(Json(()))
}

fn too_long() -> ApiFailure {
    ApiFailure(
        StatusCode::PAYLOAD_TOO_LARGE,
        format!(
            "Only up to {} MB of text can be copied.",
            MAX_CLIPBOARD_BYTES >> 20
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batteries() {
        let text = |source: &str, state: &str| {
            format!(
                "Now drawing from '{source}'\n -InternalBattery-0 (id=1234567)\t{state} present: true\n"
            )
        };
        let parsed = |source, state| {
            let b = parse_battery(&text(source, state)).unwrap();
            (b.percent, b.on_power, b.charging)
        };
        let unplugged = parsed("Battery Power", "14%; discharging; 0:41 remaining");
        assert_eq!(unplugged, (14, false, false));
        let full = parsed("AC Power", "80%; AC attached; not charging");
        assert_eq!(full, (80, true, false));
        let filling = parsed("AC Power", "9%; charging; 1:10 remaining");
        assert_eq!(filling, (9, true, true));
        assert_eq!(parse_battery("Now drawing from 'AC Power'\n"), None);
        assert!(is_low(parse_battery(&text(
            "Battery Power",
            "14%; discharging;"
        ))));
        assert!(!is_low(parse_battery(&text(
            "Battery Power",
            "15%; discharging;"
        ))));
        assert!(!is_low(parse_battery(&text("AC Power", "3%; charging;"))));
    }

    #[test]
    fn tables() {
        let rows = parse_rows("  7     1     7   501   2.5   1024\nnonsense\n");
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[&7].cpu_percent, rows[&7].memory), (2.5, 1 << 20));
        let ports =
            parse_ports("p7\nf12\nn*:5173\nf13\nn[::1]:80\nf14\nn127.0.0.1:80\np8\nf1\nn*:*\n");
        assert_eq!(ports, HashMap::from([(7, vec![80, 5173])]));
    }

    #[test]
    fn relatives_of_the_daemon_are_its_own() {
        // launchd 1, a terminal app 10 with a shell 11 that started the daemon 20.
        let text = "1 0 1 0 0 0\n10 1 10 501 0 0\n11 10 11 501 0 0\n20 11 20 501 0 0\n\
            21 20 20 501 0 0\n22 20 22 501 0 0\n23 22 22 501 0 0\n24 23 24 501 0 0\n\
            25 1 24 501 0 0\n26 25 26 501 0 0\n30 1 30 501 0 0\n31 11 31 501 0 0\n32 1 20 501 0 0\n";
        let mut own: Vec<_> = own(&parse_rows(text), 20).into_iter().collect();
        own.sort_unstable();
        // 25 and 32 have lost their parent. 30 and 31 are none of the daemon's.
        assert_eq!(own, [1, 10, 11, 20, 21, 22, 23, 24, 25, 26, 32]);
    }

    #[test]
    fn what_belongs_to_macos() {
        let system = |path: &str, parent| is_system(Path::new(path), parent);
        assert!(system(
            "/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock",
            1
        ));
        assert!(system("/usr/libexec/rapportd", 1) && system("/usr/bin/ssh-agent", 1));
        assert!(!system("/usr/bin/ssh", 500) && !system("/opt/homebrew/bin/node", 1));
        assert!(is_connection(Path::new(
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale"
        )));
        assert!(!is_connection(Path::new("/opt/homebrew/bin/node")));
    }

    #[test]
    fn folders_are_short() {
        let short = |folder: &str| shorten(Path::new(folder), Path::new("/Users/me"));
        assert_eq!(short("/Users/me/w/app").unwrap(), "~/w/app");
        assert_eq!(short("/Users/me").unwrap(), "~");
        assert_eq!(short("/Users/men").unwrap(), "/Users/men");
        assert_eq!(short("/"), None);
    }

    #[test]
    fn linux_memory_counts_available_cache_and_converts_kib_to_bytes() {
        let text = "MemTotal:  8192 kB\nMemFree:  256 kB\nMemAvailable:  3072 kB\n";
        let mem = parse_meminfo(text);
        assert_eq!(mem.total, Some(8 << 20));
        assert_eq!(mem.free_percent, Some(37));
        assert_eq!(parse_meminfo("MemTotal: 0 kB"), Memory::default());
        assert_eq!(parse_meminfo("MemTotal: 1 MB"), Memory::default());
        assert_eq!(parse_meminfo("MemTotal: 4 kB").free_percent, None);
        assert_eq!(
            parse_meminfo("MemTotal: 4 kB\nMemAvailable: 9 kB").free_percent,
            None
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn this_mac_answers() {
        assert!(memory_pressure().is_some() && load().is_some());
        assert!(kernel(c"hw.memsize").map(u64::from_ne_bytes).unwrap() > 1 << 30);
        let (free, total) = disk(Path::new("/")).unwrap();
        assert!(free < total);
    }

    #[test]
    fn boot_time_memory_and_process_paths() {
        assert!(booted_ms().unwrap() < now_ms());
        assert!(memory().total.unwrap() > 0);
        let me = std::process::id() as i32;
        assert_eq!(executable(me), std::env::current_exe().ok());
        assert_eq!(
            folder(me).unwrap().canonicalize().unwrap(),
            std::env::current_dir().unwrap().canonicalize().unwrap()
        );
        assert_eq!(executable(i32::MAX - 1), None);
    }
}
