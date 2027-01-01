//! Login shells in pseudo-terminals. They outlive the WebSockets that show them, so that a
//! device that drops off finds its shell again.

mod busy;

use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Write},
    os::fd::BorrowedFd,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::ws::{Message, WebSocket, close_code},
};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use protocol::{DashboardEvent, MAX_TERMINALS, TerminalControl, TerminalEvent, TerminalInfo};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    time::{Instant, sleep, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    config::scrubbed_env,
    process,
    runner::signal,
    scrollback::{CAPACITY, Scrollback},
    secrets,
    state::{Shared, lock, now_ms},
    ws::{Gone, Socket},
};

const SHELL: &str = "/bin/zsh";
const READ_SIZE: usize = 16 << 10;
/// Between two tries on a terminal that has been hung up.
#[cfg(any(target_os = "linux", test))]
const HUNG_UP_PAUSE: Duration = Duration::from_millis(20);
/// Most output sent in one message, apart from a replay.
const SEND_SIZE: usize = 64 << 10;
/// How much typed or pasted input may wait for a program that is not reading.
const MAX_INPUT: usize = 8 << 20;
const HANGUP_GRACE: Duration = Duration::from_secs(2);
/// How long a command may clean up after an interrupt, such as to stop its containers.
const INTERRUPT_GRACE: Duration = Duration::from_secs(3);
/// How long a program gets to notice the first of two size changes.
const REDRAW_PAUSE: Duration = Duration::from_millis(100);
/// How many commands that have ended keep their output.
const MAX_ENDED: usize = 24;
/// How long after output to look which program runs. Shorter ones are not worth telling.
const LOOK_AFTER: Duration = Duration::from_millis(400);

pub fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        cols: cols.clamp(2, 1000),
        rows: rows.clamp(1, 500),
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// What a terminal has printed, and how its shell ended.
#[derive(Default)]
struct Output {
    scrollback: Scrollback,
    /// Of a command, whose first error may be long gone from the scrollback.
    beginning: Vec<u8>,
    exit: Option<Option<u32>>,
}

struct Terminal {
    id: Uuid,
    folder: Option<String>,
    /// The name of the command that runs in the place of a plain shell.
    command: Option<String>,
    opened_at_ms: u64,
    /// See [`TerminalInfo::number`]. Set when the terminal is added to the others.
    number: AtomicU32,
    /// The program that the shell waits for, as last seen.
    program: Mutex<Option<String>>,
    /// What it has waited for since it last had the terminal to itself.
    busy: Mutex<busy::Busy>,
    /// The number of the client whose page shows the terminal to the user, or 0.
    watched: AtomicU64,
    /// Whether anything was typed since the end of a command was last told.
    typed: AtomicBool,
    master: Mutex<Box<dyn MasterPty + Send>>,
    /// The shell leads its own session, so this is also its pid.
    group: Option<i32>,
    input: mpsc::UnboundedSender<Bytes>,
    queued: Arc<AtomicUsize>,
    output: Mutex<Output>,
    /// Marked as changed whenever `output` is.
    news: watch::Sender<()>,
    /// The number of the client that has the terminal, or 0. Changed to a client's number
    /// only under the lock of [`Terminals::open`].
    holder: watch::Sender<u64>,
    /// What the latest client calls itself.
    held_by: Mutex<Option<String>>,
    clients: AtomicU64,
    /// Cancelled when the terminal has been removed, for whatever reason.
    removed: CancellationToken,
}

struct Processes {
    /// Completes when the last output has been read.
    drained: oneshot::Receiver<()>,
    exit: oneshot::Receiver<Option<u32>>,
}

impl Terminal {
    /// Blocking.
    fn spawn(
        state: &Shared,
        cwd: PathBuf,
        folder: Option<String>,
        run: Option<Run>,
        size: PtySize,
    ) -> Result<(Arc<Self>, Processes), String> {
        let fail = |e: &dyn std::fmt::Display| format!("Cannot open a terminal: {e}");
        let pair = native_pty_system().openpty(size).map_err(|e| fail(&e))?;

        let mut command = CommandBuilder::new(SHELL);
        command.arg("-l");
        if let Some(run) = &run {
            // Finds the programs that typing it into a terminal would find. Without job
            // control all of it is in the group of the shell.
            command.args(["-i", "+m", "-c", &run.script]);
        }
        command.cwd(cwd);
        for key in scrubbed_env() {
            command.env_remove(key);
        }
        for (key, value) in secrets::hooks::environment(&state.config) {
            command.env(key, value);
        }
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env_remove("TERM_PROGRAM");
        // A daemon with another home than the user's own, as in tests, is not to read or
        // write what the user's shell keeps in the real one.
        let home = &state.config.home;
        if crate::files::trash::own_home().is_none_or(|own| own != *home) {
            command.env("HOME", home);
            command.env_remove("ZDOTDIR");
        }
        if ["LANG", "LC_ALL", "LC_CTYPE"]
            .iter()
            .all(|key| std::env::var_os(key).is_none())
        {
            // launchd sets no locale, and zsh would then mangle non-ASCII input.
            command.env("LANG", "en_US.UTF-8");
        }

        #[cfg(target_os = "macos")]
        let mut reader = pair.master.try_clone_reader().map_err(|e| fail(&e))?;
        // Not `take_writer`: dropping that one types a newline, which would run whatever
        // command was half-typed when the connection broke.
        let fd = pair
            .master
            .as_raw_fd()
            .ok_or_else(|| fail(&"no descriptor"))?;
        // SAFETY: `pair.master` keeps the descriptor open during this call.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) }
            .try_clone_to_owned()
            .map_err(|e| fail(&e))?;
        #[cfg(target_os = "macos")]
        let mut writer = File::from(fd);
        #[cfg(target_os = "linux")]
        let io = {
            use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
            let flags = fcntl_getfl(&fd).map_err(|e| fail(&e))?;
            fcntl_setfl(&fd, flags | OFlags::NONBLOCK).map_err(|e| fail(&e))?;
            register_io(File::from(fd)).map_err(|e| fail(&e))?
        };

        let _role = state.work_blocking().map_err(|e| e.1)?;
        let mut child = pair.slave.spawn_command(command).map_err(|e| fail(&e))?;
        drop(pair.slave);
        let group = child.process_id().map(|pid| pid as i32);

        // macOS revokes the terminal on shell exit. Linux can leave both
        // reads and writes blocked if a background job still holds the slave.
        #[cfg(target_os = "linux")]
        let shell_done = CancellationToken::new();
        #[cfg(target_os = "linux")]
        let notify = shell_done.clone();
        let (exited, exit) = oneshot::channel();
        std::thread::spawn(move || {
            let status = child.wait().ok();
            #[cfg(target_os = "linux")]
            notify.cancel();
            let _ = exited.send(
                status
                    .filter(|s| s.signal().is_none())
                    .map(|s| s.exit_code()),
            );
        });
        let (input, typed) = mpsc::unbounded_channel::<Bytes>();
        let queued = Arc::new(AtomicUsize::new(0));
        let waiting = Arc::clone(&queued);
        #[cfg(target_os = "macos")]
        std::thread::spawn(move || {
            let mut typed = typed;
            while let Some(bytes) = typed.blocking_recv() {
                if writer.write_all(&bytes).is_err() {
                    break;
                }
                waiting.fetch_sub(bytes.len(), Ordering::Relaxed);
            }
        });
        let terminal = Arc::new(Self {
            id: Uuid::new_v4(),
            folder,
            command: run.map(|run| run.name),
            opened_at_ms: now_ms(),
            number: AtomicU32::new(0),
            program: Mutex::default(),
            busy: Mutex::default(),
            watched: AtomicU64::new(0),
            typed: AtomicBool::new(false),
            master: Mutex::new(pair.master),
            group,
            input,
            queued: Arc::clone(&queued),
            output: Mutex::default(),
            news: watch::Sender::new(()),
            holder: watch::Sender::new(0),
            held_by: Mutex::default(),
            clients: AtomicU64::new(0),
            removed: CancellationToken::new(),
        });
        let (done, drained) = oneshot::channel();
        let printed = Arc::clone(&terminal);
        // Never waits for a client, so the programs in the terminal do not either.
        #[cfg(target_os = "macos")]
        std::thread::spawn(move || {
            let mut chunk = vec![0; READ_SIZE];
            while let Ok(n @ 1..) = reader.read(&mut chunk) {
                printed.print(&chunk[..n]);
                printed.news.send_replace(());
            }
            let _ = done.send(());
        });
        #[cfg(target_os = "linux")]
        tokio::spawn(async move {
            linux_io(io, typed, &waiting, shell_done, |bytes| {
                printed.print(bytes);
                printed.news.send_replace(());
            })
            .await;
            let _ = done.send(());
        });
        Ok((terminal, Processes { drained, exit }))
    }

    fn output(&self) -> MutexGuard<'_, Output> {
        lock(&self.output)
    }

    fn print(&self, bytes: &[u8]) {
        let mut output = self.output();
        if self.command.is_some() {
            let room = CAPACITY.saturating_sub(output.beginning.len());
            let kept = &bytes[..bytes.len().min(room)];
            output.beginning.extend_from_slice(kept);
        }
        output.scrollback.push(bytes);
    }

    /// Queues input; false when far too much is waiting already.
    fn write(&self, bytes: Bytes) -> bool {
        let len = bytes.len();
        if self.queued.fetch_add(len, Ordering::Relaxed) + len > MAX_INPUT {
            self.queued.fetch_sub(len, Ordering::Relaxed);
            return false;
        }
        // Fails only while the shell is exiting, which the output side reports.
        let _ = self.input.send(bytes);
        true
    }

    /// The process group of a program that the shell is waiting for.
    fn foreground(&self) -> Option<i32> {
        lock(&self.master)
            .process_group_leader()
            .filter(|&g| Some(g) != self.group)
    }

    /// Looks up which program runs, `at` being when that became so. Tells whether it has
    /// changed, and what has come to an end.
    fn look(&self, at: Instant) -> (bool, Option<busy::Ended>) {
        let group = self.foreground();
        let program = group.and_then(process::name);
        let foreground = group.map(|group| (group, program.clone()));
        let is_there = |group| has_processes(Some(group));
        let ended = lock(&self.busy).look(foreground, at, is_there);
        let mut known = lock(&self.program);
        let changed = *known != program;
        *known = program;
        (changed, ended)
    }

    /// Whether the page that has the terminal shows it to the user.
    fn is_watched(&self) -> bool {
        let watcher = self.watched.load(Ordering::Relaxed);
        watcher != 0 && *self.holder.borrow() == watcher
    }

    /// Hangs up as if the window had been closed, and makes sure the shell is gone.
    async fn hang_up(&self, exit: &mut oneshot::Receiver<Option<u32>>) {
        let foreground = self.foreground();
        let signal_all = |number| {
            signal(self.group, number);
            signal(foreground, number);
        };
        signal_all(libc::SIGHUP);
        signal_all(libc::SIGCONT);
        if timeout(HANGUP_GRACE, &mut *exit).await.is_err() {
            signal_all(libc::SIGKILL);
            let _ = timeout(HANGUP_GRACE, exit).await;
        }
        if self.command.is_some() {
            self.end_group().await;
        }
    }

    /// Lets what a command has started end by itself, but not for long. The number of a group
    /// is not used again while there is a process in it.
    async fn end_group(&self) {
        if !self.is_group_gone(HANGUP_GRACE).await {
            signal(self.group, libc::SIGKILL);
        }
    }

    /// Waits for the last process of the group.
    async fn is_group_gone(&self, grace: Duration) -> bool {
        let deadline = Instant::now() + grace;
        while has_processes(self.group) {
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(50)).await;
        }
        true
    }

    /// Gives the terminal to a new client, taking it from any other. `None` if that one has
    /// another name and `caller` did not ask to take it.
    fn attach(self: &Arc<Self>, caller: Caller) -> Option<Client> {
        let mut held_by = lock(&self.held_by);
        let in_use = *self.holder.borrow() != 0 && *held_by != caller.name;
        if in_use && caller.name.is_some() && !caller.take {
            return None;
        }
        *held_by = caller.name;
        let number = self.clients.fetch_add(1, Ordering::Relaxed) + 1;
        self.holder.send_replace(number);
        Some(Client {
            news: self.news.subscribe(),
            terminal: Arc::clone(self),
            number,
            position: None,
        })
    }
}

#[cfg(any(target_os = "linux", test))]
fn register_io(file: File) -> std::io::Result<tokio::io::unix::AsyncFd<File>> {
    // SAFETY: the File owns its descriptor, which stays open and unchanged
    // until the AsyncFd drops it.
    unsafe { tokio::io::unix::AsyncFd::register(file) }.map_err(Into::into)
}

/// Like `AsyncFd::async_io`, which never gives its thread back once the last program has closed
/// the terminal: the hang-up counts as ready for good, but Linux may go on answering a write
/// with `WouldBlock`.
#[cfg(any(target_os = "linux", test))]
async fn when_ready<R>(
    io: &tokio::io::unix::AsyncFd<File>,
    interest: tokio::io::Interest,
    mut act: impl FnMut(&File) -> std::io::Result<R>,
) -> std::io::Result<R> {
    loop {
        let mut guard = io.ready(interest).await?;
        let ready = guard.ready();
        if let Ok(result) = guard.try_io(|io| act(io.get_ref())) {
            return result;
        }
        if ready.is_read_closed() || ready.is_write_closed() {
            sleep(HUNG_UP_PAUSE).await;
        }
    }
}

#[cfg(any(target_os = "linux", test))]
async fn linux_io(
    io: tokio::io::unix::AsyncFd<File>,
    mut typed: mpsc::UnboundedReceiver<Bytes>,
    waiting: &AtomicUsize,
    shell_done: CancellationToken,
    mut print: impl FnMut(&[u8]),
) {
    use tokio::io::Interest;

    let write = async {
        while let Some(bytes) = typed.recv().await {
            let mut rest = &bytes[..];
            while !rest.is_empty() {
                let written = when_ready(&io, Interest::WRITABLE, |mut fd| fd.write(rest)).await;
                let Ok(n @ 1..) = written else { return };
                rest = &rest[n..];
            }
            waiting.fetch_sub(bytes.len(), Ordering::Relaxed);
        }
    };
    tokio::pin!(write);
    let mut chunk = vec![0; READ_SIZE];
    loop {
        tokio::select! {
            () = shell_done.cancelled() => break,
            () = &mut write => break,
            read = when_ready(&io, Interest::READABLE, |mut fd| fd.read(&mut chunk)) => {
                let Ok(n @ 1..) = read else { return };
                print(&chunk[..n]);
            }
        }
    }
    // Preserve the shell's final bytes without waiting for EOF or letting a
    // descendant that writes continuously keep the terminal open.
    let mut fd = io.get_ref();
    for _ in 0..CAPACITY / READ_SIZE {
        let Ok(n @ 1..) = fd.read(&mut chunk) else {
            break;
        };
        print(&chunk[..n]);
    }
}

fn has_processes(group: Option<i32>) -> bool {
    // SAFETY: killpg has no memory effects, and signal 0 only asks.
    group.is_some_and(|group| group > 1 && unsafe { libc::killpg(group, 0) } == 0)
}

#[cfg(test)]
#[tokio::test]
async fn shell_exit_interrupts_pending_io_and_drains_the_last_output() {
    use std::os::{fd::OwnedFd, unix::net::UnixStream};
    let (master, mut peer) = UnixStream::pair().unwrap();
    master.set_nonblocking(true).unwrap();
    let io = register_io(File::from(OwnedFd::from(master))).unwrap();
    let (input, typed) = mpsc::unbounded_channel();
    input.send(Bytes::from(vec![0; MAX_INPUT])).unwrap();
    let done = CancellationToken::new();
    let waiting = AtomicUsize::new(MAX_INPUT);
    let mut output = Vec::new();
    let session = linux_io(io, typed, &waiting, done.clone(), |chunk| {
        output.extend_from_slice(chunk)
    });
    let exit = async {
        tokio::task::yield_now().await;
        peer.write_all(b"last line").unwrap();
        done.cancel();
    };
    timeout(Duration::from_secs(2), async {
        tokio::join!(session, exit)
    })
    .await
    .unwrap();
    assert_eq!(output, b"last line");
}

/// Input that nobody reads any more must not keep a thread busy, and with it the daemon.
#[cfg(all(test, target_os = "linux"))]
#[test]
fn a_hung_up_terminal_with_pending_input_ends_with_its_shell() {
    let (ended, end) = std::sync::mpsc::channel();
    // On a thread of its own, as a loop that never waits cannot be timed out from within.
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
            use std::os::fd::AsRawFd;
            let pair = native_pty_system().openpty(size(80, 24)).unwrap();
            let fd = pair.master.as_raw_fd().unwrap();
            // SAFETY: `pair.master` keeps the descriptor open during this call.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) }
                .try_clone_to_owned()
                .unwrap();
            let flags = fcntl_getfl(&fd).unwrap();
            fcntl_setfl(&fd, flags | OFlags::NONBLOCK).unwrap();
            // Like the line editor of a shell. Else Linux takes any input and drops it.
            let mut modes = std::mem::MaybeUninit::uninit();
            // SAFETY: the descriptor is open, and `modes` is read only once it is filled.
            unsafe {
                assert_eq!(libc::tcgetattr(fd.as_raw_fd(), modes.as_mut_ptr()), 0);
                let mut modes: libc::termios = modes.assume_init();
                libc::cfmakeraw(&mut modes);
                assert_eq!(libc::tcsetattr(fd.as_raw_fd(), libc::TCSANOW, &modes), 0);
            }
            let io = register_io(File::from(fd)).unwrap();
            let (input, typed) = mpsc::unbounded_channel();
            input.send(Bytes::from(vec![b'z'; MAX_INPUT])).unwrap();
            let waiting = AtomicUsize::new(MAX_INPUT);
            let done = CancellationToken::new();
            let session = linux_io(io, typed, &waiting, done.clone(), |_| ());
            let exit = async {
                sleep(Duration::from_millis(50)).await;
                drop(pair.slave);
                sleep(Duration::from_millis(100)).await;
                done.cancel();
            };
            tokio::join!(session, exit);
        });
        ended.send(()).unwrap();
    });
    end.recv_timeout(Duration::from_secs(5)).unwrap();
}

/// A command to run in the place of a plain shell.
pub struct Run {
    pub name: String,
    pub script: String,
}

/// The terminal of a command, for whoever has started it.
pub struct Started(Arc<Terminal>);

impl Started {
    pub fn id(&self) -> Uuid {
        self.0.id
    }

    /// Waits for the end. `None` if the terminal was closed before, else the exit code.
    pub async fn ended(&self) -> Option<Option<u32>> {
        let mut news = self.0.news.subscribe();
        loop {
            if let Some(code) = self.0.output().exit {
                return Some(code);
            }
            tokio::select! {
                () = self.0.removed.cancelled() => return None,
                _ = news.changed() => {}
            }
        }
    }

    /// What it has printed. Of a lot of output, the middle is missing.
    pub fn printed(&self) -> Vec<u8> {
        let output = self.0.output();
        let mut all = output.beginning.clone();
        let known = all.len() as u64;
        let from = output.scrollback.end().saturating_sub(CAPACITY as u64);
        let rest = output.scrollback.after(from.max(known), CAPACITY);
        if from > known {
            // Ends the line and any sequence that was cut.
            all.extend_from_slice(b"\x18\n[...]\n");
        }
        all.extend_from_slice(&rest.unwrap_or_default());
        all
    }

    pub fn length(&self) -> u64 {
        self.0.output().scrollback.end()
    }

    /// Ends the command and all it has started, first as Ctrl-C does, which many programs wait
    /// for to clean up. What it has printed stays.
    pub async fn stop(&self) {
        let signal_all = |number| {
            signal(self.0.group, number);
            signal(self.0.foreground(), number);
        };
        if self.0.output().exit.is_some() {
            return;
        }
        signal_all(libc::SIGINT);
        signal_all(libc::SIGCONT);
        if !self.0.is_group_gone(INTERRUPT_GRACE).await {
            signal_all(libc::SIGHUP);
            signal_all(libc::SIGCONT);
            self.0.end_group().await;
        }
    }
}

type Held = (Arc<Terminal>, Option<OwnedSemaphorePermit>);

/// All terminals of this daemon.
pub struct Terminals {
    /// Each holds one of the slots, other than commands that have ended.
    open: Mutex<HashMap<Uuid, Held>>,
    slots: Arc<Semaphore>,
}

impl Default for Terminals {
    fn default() -> Self {
        Self {
            open: Mutex::default(),
            slots: Arc::new(Semaphore::new(MAX_TERMINALS)),
        }
    }
}

impl Terminals {
    fn attach(&self, id: Uuid, caller: Caller) -> Result<Client, TerminalEvent> {
        let open = lock(&self.open);
        let (terminal, _) = open.get(&id).ok_or(TerminalEvent::Unknown)?;
        terminal.attach(caller).ok_or(TerminalEvent::InUse)
    }

    /// Adds a terminal, under the lowest number that is free in its folder.
    fn insert(&self, terminal: &Arc<Terminal>, slot: OwnedSemaphorePermit) {
        let mut open = lock(&self.open);
        let taken: Vec<_> = open
            .values()
            .filter(|(other, _)| other.folder == terminal.folder)
            .map(|(other, _)| other.number.load(Ordering::Relaxed))
            .collect();
        let number = (1..).find(|number| !taken.contains(number));
        terminal
            .number
            .store(number.unwrap_or_default(), Ordering::Relaxed);
        open.insert(terminal.id, (Arc::clone(terminal), Some(slot)));
    }

    /// Keeps only the output of a command that has ended, and not that of too many.
    fn retire(&self, terminal: &Terminal) {
        let mut open = lock(&self.open);
        if let Some((_, slot)) = open.get_mut(&terminal.id) {
            *slot = None;
        }
        let ended = open
            .values()
            .filter(|(other, slot)| slot.is_none() && other.id != terminal.id);
        let mut ended: Vec<_> = ended.map(|(t, _)| (t.opened_at_ms, t.id)).collect();
        ended.sort_unstable();
        for (_, id) in &ended[..ended.len().saturating_sub(MAX_ENDED)] {
            if let Some((terminal, _)) = open.remove(id) {
                terminal.removed.cancel();
            }
        }
    }

    pub fn is_kept(&self, id: Uuid) -> bool {
        lock(&self.open).contains_key(&id)
    }

    fn slot(&self) -> Option<OwnedSemaphorePermit> {
        let free = || Arc::clone(&self.slots).try_acquire_owned().ok();
        free().or_else(|| {
            // Exits that nobody has asked about yet matter less than a new shell.
            lock(&self.open).retain(|_, (terminal, slot)| {
                let keep = slot.is_none()
                    || terminal.output().exit.is_none()
                    || *terminal.holder.borrow() != 0;
                if !keep {
                    terminal.removed.cancel();
                }
                keep
            });
            free()
        })
    }

    /// The terminals whose shell still runs, oldest first.
    pub fn list(&self) -> Vec<TerminalInfo> {
        let mut list: Vec<_> = lock(&self.open)
            .values()
            .filter(|(terminal, _)| terminal.output().exit.is_none())
            .map(|(terminal, _)| TerminalInfo {
                id: terminal.id.to_string(),
                folder: terminal.folder.clone(),
                opened_at_ms: terminal.opened_at_ms,
                attached: *terminal.holder.borrow() != 0,
                number: terminal.number.load(Ordering::Relaxed),
                program: lock(&terminal.program).clone(),
                command: terminal.command.clone(),
            })
            .collect();
        list.sort_by(|a, b| (a.opened_at_ms, &a.id).cmp(&(b.opened_at_ms, &b.id)));
        list
    }

    /// Ends a terminal; false if there is none with this id.
    pub fn end(&self, id: Uuid) -> bool {
        let removed = lock(&self.open).remove(&id);
        if let Some((terminal, _)) = &removed {
            terminal.removed.cancel();
        }
        removed.is_some()
    }

    fn remove(&self, terminal: &Terminal) {
        self.end(terminal.id);
    }

    /// Removes a terminal unless a client has come back to it.
    fn expire(&self, terminal: &Terminal) -> bool {
        let mut open = lock(&self.open);
        let expired = *terminal.holder.borrow() == 0;
        if expired {
            open.remove(&terminal.id);
            terminal.removed.cancel();
        }
        expired
    }
}

/// Starts a shell, attached to its first client.
async fn open(
    state: &Shared,
    cwd: PathBuf,
    folder: Option<String>,
    caller: Caller,
    size: PtySize,
) -> Result<Client, String> {
    let slot = state.terminals.slot().ok_or_else(|| {
        format!("{MAX_TERMINALS} terminals are already running. Close one of them first.")
    })?;
    let shared = state.clone();
    let (terminal, processes) =
        tokio::task::spawn_blocking(move || Terminal::spawn(&shared, cwd, folder, None, size))
            .await
            .unwrap_or_else(|_| Err("Cannot open a terminal".to_owned()))
            .inspect_err(|message| tracing::warn!("{message}"))?;
    let client = terminal.attach(caller).ok_or("Cannot open a terminal")?;
    state.terminals.insert(&terminal, slot);
    state
        .tasks
        .spawn(keep(Arc::clone(state), terminal, processes));
    tracing::info!("terminal opened");
    Ok(client)
}

/// Runs a command in a terminal that nobody has to look at.
pub async fn run(
    state: &Shared,
    cwd: PathBuf,
    folder: String,
    run: Run,
) -> Result<Started, String> {
    let slot = state.terminals.slot().ok_or_else(|| {
        format!("{MAX_TERMINALS} terminals are already running. Close one of them first.")
    })?;
    let shared = state.clone();
    let spawn = move || Terminal::spawn(&shared, cwd, Some(folder), Some(run), size(120, 40));
    let (terminal, processes) = tokio::task::spawn_blocking(spawn)
        .await
        .unwrap_or_else(|_| Err("Cannot run the command".to_owned()))?;
    state.terminals.insert(&terminal, slot);
    let kept = keep(Arc::clone(state), Arc::clone(&terminal), processes);
    state.tasks.spawn(kept);
    Ok(Started(terminal))
}

/// Looks after one terminal until it is removed, and then ends whatever still runs in it.
async fn keep(state: Shared, terminal: Arc<Terminal>, mut processes: Processes) {
    let mut holder = terminal.holder.subscribe();
    let mut news = terminal.news.subscribe();
    let mut look = None;
    let mut expiry = None;
    let mut exited = false;
    let mut attached = None;
    loop {
        let client = *holder.borrow_and_update();
        if attached.replace(client != 0) != Some(client != 0) {
            state.notify(DashboardEvent::TerminalsChanged);
        }
        expiry = match client {
            // A command goes on until it ends, and its output is kept with it.
            0 if terminal.command.is_some() => None,
            0 => expiry.or_else(|| Some(Instant::now() + state.config.terminal_keep)),
            _ => None,
        };
        tokio::select! {
            () = state.shutdown.cancelled() => {
                state.terminals.remove(&terminal);
                break;
            }
            () = terminal.removed.cancelled() => break,
            _ = holder.changed() => {}
            // Programs start and end with some output, if only the typed line and a prompt.
            _ = news.changed(), if look.is_none() && !exited => {
                look = Some(Instant::now() + LOOK_AFTER);
            }
            () = sleep_until(look.unwrap_or_else(Instant::now)), if look.is_some() => {
                // What it finds is so since the output that it waited for.
                let since = look.take().map_or_else(Instant::now, |at| at - LOOK_AFTER);
                if !exited {
                    let (changed, ended) = terminal.look(since);
                    if changed {
                        state.notify(DashboardEvent::TerminalsChanged);
                    }
                    if let Some(ended) = ended {
                        finished(&state, &terminal, ended);
                    }
                }
            }
            () = sleep_until(expiry.unwrap_or_else(Instant::now)), if expiry.is_some() => {
                if state.terminals.expire(&terminal) {
                    break;
                }
            }
            _ = &mut processes.drained, if !exited => {
                exited = true;
                let code = timeout(HANGUP_GRACE, &mut processes.exit).await;
                if code.is_err() {
                    terminal.hang_up(&mut processes.exit).await;
                }
                terminal.output().exit = Some(code.ok().and_then(Result::ok).flatten());
                if terminal.command.is_some() {
                    state.terminals.retire(&terminal);
                }
                terminal.news.send_replace(());
                state.notify(DashboardEvent::TerminalsChanged);
                tracing::info!("terminal ended by the shell");
            }
        }
    }
    if !exited {
        state.notify(DashboardEvent::TerminalsChanged);
        terminal.hang_up(&mut processes.exit).await;
        tracing::info!("terminal closed");
    }
}

/// A command has ended. That is news if it took long and nobody saw it end, but only once
/// for what was typed: a loop that goes on by itself would tell it again and again.
fn finished(state: &Shared, terminal: &Terminal, ended: busy::Ended) {
    let is_news = ended.lasted >= state.config.terminal_notice_after
        && !busy::is_no_command(&ended.program)
        && !terminal.is_watched()
        && terminal.typed.swap(false, Ordering::Relaxed);
    if is_news {
        let number = terminal.number.load(Ordering::Relaxed);
        let lasted = ended.lasted.as_millis() as u64;
        crate::journal::command_ended(state, &terminal.folder, number, ended.program, lasted);
    }
}

/// Why a client is no longer served.
enum End {
    Gone,
    TooMuchInput,
    Exited(Option<u32>),
    Removed,
    Replaced,
    Stopping,
}

impl From<Gone> for End {
    fn from(_: Gone) -> Self {
        Self::Gone
    }
}

enum Step {
    Print(Bytes),
    /// The client's place in the output has been dropped, or it has none yet.
    Replay(Bytes),
    Exited(Option<u32>),
}

/// One client's hold on a terminal. Dropping it only detaches.
struct Client {
    terminal: Arc<Terminal>,
    news: watch::Receiver<()>,
    number: u64,
    /// How much of the terminal's output has been sent.
    position: Option<u64>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.terminal.holder.send_if_modified(|holder| {
            let mine = *holder == self.number;
            if mine {
                *holder = 0;
            }
            mine
        });
    }
}

impl Client {
    fn resize(&self, size: PtySize) {
        let master = lock(&self.terminal.master);
        // Checked under the lock: a client that lost the terminal must not have the last word.
        if *self.terminal.holder.borrow() == self.number {
            let _ = master.resize(size);
        }
    }

    /// Notes whether the page of this client shows the terminal. A client that has gone
    /// or lost the terminal does not count, whatever it said last.
    fn watch(&self, on: bool) {
        let watched = &self.terminal.watched;
        if on {
            watched.store(self.number, Ordering::Relaxed);
        } else {
            let _ = watched.compare_exchange(self.number, 0, Ordering::Relaxed, Ordering::Relaxed);
        }
    }

    /// Applies the size of a client that came back, and makes full-screen programs redraw.
    /// They do that only when the size really changes.
    async fn refit(&self, size: PtySize) {
        let current = lock(&self.terminal.master).get_size();
        let same = current.is_ok_and(|c| (c.cols, c.rows) == (size.cols, size.rows));
        if same && self.terminal.foreground().is_some() {
            let rows = if size.rows > 1 { size.rows - 1 } else { 2 };
            self.resize(PtySize { rows, ..size });
            sleep(REDRAW_PAUSE).await;
        }
        self.resize(size);
    }

    /// What to send next. Cancel-safe: `position` moves only as the last step.
    async fn next(&mut self) -> Step {
        loop {
            self.news.borrow_and_update();
            if let Some(step) = self.step() {
                return step;
            }
            // Cannot fail, as `self.terminal` holds the sender.
            let _ = self.news.changed().await;
        }
    }

    fn step(&mut self) -> Option<Step> {
        let output = self.terminal.output();
        let scrollback = &output.scrollback;
        let unsent = self
            .position
            .and_then(|position| scrollback.after(position, SEND_SIZE));
        let step = match unsent {
            Some(bytes) if !bytes.is_empty() => {
                self.position = self.position.map(|p| p + bytes.len() as u64);
                return Some(Step::Print(bytes));
            }
            Some(_) => None,
            None => scrollback.replay().map(Step::Replay),
        };
        if step.is_some() {
            self.position = Some(scrollback.end());
        }
        step.or_else(|| output.exit.map(Step::Exited))
    }

    /// Serves the client for as long as the terminal is there and belongs to it.
    async fn serve(&mut self, state: &Shared, socket: &mut Socket) -> End {
        let terminal = Arc::clone(&self.terminal);
        let mut holder = terminal.holder.subscribe();
        let number = self.number;
        tokio::select! {
            biased;
            () = state.shutdown.cancelled() => End::Stopping,
            () = terminal.removed.cancelled() => End::Removed,
            _ = holder.wait_for(|&holder| holder != number) => End::Replaced,
            Err(end) = self.converse(state, socket) => end,
        }
    }

    async fn converse(&mut self, state: &Shared, socket: &mut Socket) -> Result<(), End> {
        let attached = TerminalEvent::Attached {
            id: self.terminal.id.to_string(),
        };
        loop {
            tokio::select! {
                // Input first, so that Ctrl-C gets through a flood of output.
                biased;
                message = socket.recv() => match message.ok_or(End::Gone)? {
                    Message::Binary(bytes) => {
                        let _role = state.work().await.map_err(|_| End::Stopping)?;
                        self.terminal.typed.store(true, Ordering::Relaxed);
                        if !self.terminal.write(bytes) {
                            return Err(End::TooMuchInput);
                        }
                    }
                    Message::Text(text) => match serde_json::from_str(&text) {
                        Ok(TerminalControl::Resize { cols, rows }) => self.resize(size(cols, rows)),
                        Ok(TerminalControl::Close) => {
                            state.terminals.remove(&self.terminal);
                            return Err(End::Removed);
                        }
                        Ok(TerminalControl::Watching { on }) => self.watch(on),
                        Err(_) => {}
                    },
                    _ => {}
                },
                step = self.next() => match step {
                    Step::Print(bytes) => socket.send(Message::Binary(bytes)).await?,
                    Step::Replay(bytes) => {
                        socket.send_json(&attached).await?;
                        socket.send(Message::Binary(bytes)).await?;
                    }
                    Step::Exited(code) => return Err(End::Exited(code)),
                },
            }
        }
    }
}

/// What a client asked for.
pub enum Target {
    Start {
        cwd: PathBuf,
        folder: Option<String>,
    },
    /// `None` if it cannot be the id of any terminal.
    Reattach(Option<Uuid>),
}

/// Who asks. A client without a name takes over whatever it asks for.
pub struct Caller {
    pub name: Option<String>,
    /// Also take a terminal that a client with another name has.
    pub take: bool,
}

pub async fn serve(
    state: Shared,
    socket: WebSocket,
    target: Target,
    caller: Caller,
    size: PtySize,
) {
    let mut socket = Socket::new(socket);
    let client = match target {
        Target::Start { cwd, folder } => open(&state, cwd, folder, caller, size)
            .await
            .map_err(|message| TerminalEvent::Error { message }),
        Target::Reattach(id) => {
            let client = id
                .ok_or(TerminalEvent::Unknown)
                .and_then(|id| state.terminals.attach(id, caller));
            if let Ok(client) = &client {
                client.refit(size).await;
            }
            client
        }
    };
    let mut client = match client {
        Ok(client) => client,
        Err(event) => {
            socket.farewell(&event, "no terminal").await;
            return;
        }
    };
    let end = client.serve(&state, &mut socket).await;
    if let End::Exited(code) = end {
        // Without an answer the client may never have seen this, and can ask again.
        let event = TerminalEvent::Exit { code };
        let is_read = socket.farewell(&event, "shell exited").await;
        if is_read && client.terminal.command.is_none() {
            state.terminals.remove(&client.terminal);
        }
        return;
    }
    // Whatever becomes of this socket now, the terminal is free.
    drop(client);
    match end {
        End::Gone | End::Exited(_) => {}
        End::TooMuchInput => socket.close(close_code::SIZE, "too much input").await,
        End::Stopping => socket.close(close_code::AWAY, "daemon is stopping").await,
        End::Replaced => {
            let event = TerminalEvent::Replaced;
            socket.farewell(&event, "opened elsewhere").await;
        }
        End::Removed => {
            let event = TerminalEvent::Exit { code: None };
            socket.farewell(&event, "terminal closed").await;
        }
    }
}
