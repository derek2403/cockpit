//! A login shell in a pseudo-terminal, tied to one WebSocket.

use std::{
    fs::File,
    io::{Read, Write},
    os::fd::BorrowedFd,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::ws::{Message, WebSocket, close_code},
};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use protocol::{TerminalControl, TerminalEvent};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::{config::scrubbed_env, runner::signal, state::Shared, ws::Socket};

const SHELL: &str = "/bin/zsh";
const READ_SIZE: usize = 16 << 10;
/// With `READ_SIZE`, how much output may wait for a slow client before the shell blocks.
const OUTPUT_QUEUE: usize = 16;
/// How much typed or pasted input may wait for a program that is not reading.
const MAX_INPUT: usize = 8 << 20;
const HANGUP_GRACE: Duration = Duration::from_secs(2);

pub fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        cols: cols.clamp(2, 1000),
        rows: rows.clamp(1, 500),
        pixel_width: 0,
        pixel_height: 0,
    }
}

struct Shell {
    master: Box<dyn MasterPty + Send>,
    /// The shell leads its own session, so this is also its pid.
    group: Option<i32>,
    output: mpsc::Receiver<Bytes>,
    input: mpsc::UnboundedSender<Bytes>,
    queued: Arc<AtomicUsize>,
    exit: oneshot::Receiver<Option<u32>>,
}

impl Shell {
    /// Blocking.
    fn spawn(cwd: PathBuf, size: PtySize) -> Result<Self, String> {
        let fail = |e: &dyn std::fmt::Display| format!("Cannot open a terminal: {e}");
        let pair = native_pty_system().openpty(size).map_err(|e| fail(&e))?;

        let mut command = CommandBuilder::new(SHELL);
        command.arg("-l");
        command.cwd(cwd);
        for key in scrubbed_env() {
            command.env_remove(key);
        }
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env_remove("TERM_PROGRAM");
        if ["LANG", "LC_ALL", "LC_CTYPE"]
            .iter()
            .all(|key| std::env::var_os(key).is_none())
        {
            // launchd sets no locale, and zsh would then mangle non-ASCII input.
            command.env("LANG", "en_US.UTF-8");
        }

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
        let mut writer = File::from(fd);

        let mut child = pair.slave.spawn_command(command).map_err(|e| fail(&e))?;
        drop(pair.slave);
        let group = child.process_id().map(|pid| pid as i32);

        // When the shell, being the session leader, exits, macOS revokes the terminal. That
        // fails any pending read or write, so all three threads end with it.
        let (exited, exit) = oneshot::channel();
        std::thread::spawn(move || {
            let status = child.wait().ok();
            let _ = exited.send(
                status
                    .filter(|s| s.signal().is_none())
                    .map(|s| s.exit_code()),
            );
        });
        let (sender, output) = mpsc::channel(OUTPUT_QUEUE);
        std::thread::spawn(move || {
            let mut chunk = vec![0; READ_SIZE];
            while let Ok(n @ 1..) = reader.read(&mut chunk) {
                if sender
                    .blocking_send(Bytes::copy_from_slice(&chunk[..n]))
                    .is_err()
                {
                    break;
                }
            }
        });
        let (input, mut typed) = mpsc::unbounded_channel::<Bytes>();
        let queued = Arc::new(AtomicUsize::new(0));
        let waiting = Arc::clone(&queued);
        std::thread::spawn(move || {
            while let Some(bytes) = typed.blocking_recv() {
                if writer.write_all(&bytes).is_err() {
                    break;
                }
                waiting.fetch_sub(bytes.len(), Ordering::Relaxed);
            }
        });
        Ok(Self {
            master: pair.master,
            group,
            output,
            input,
            queued,
            exit,
        })
    }

    /// Queues input; false when far too much is waiting already.
    fn write(&self, bytes: Bytes) -> bool {
        let len = bytes.len();
        if self.queued.fetch_add(len, Ordering::Relaxed) + len > MAX_INPUT {
            return false;
        }
        // Fails only while the shell is exiting, which the output side reports.
        let _ = self.input.send(bytes);
        true
    }

    /// Hangs up as if the window had been closed, and makes sure the shell is gone.
    async fn hang_up(mut self) {
        let foreground = self
            .master
            .process_group_leader()
            .filter(|&g| Some(g) != self.group);
        let signal_all = |number| {
            signal(self.group, number);
            signal(foreground, number);
        };
        // Unblocks the reader thread if it is waiting for the queue to drain.
        self.output.close();
        while self.output.try_recv().is_ok() {}
        signal_all(libc::SIGHUP);
        signal_all(libc::SIGCONT);
        if timeout(HANGUP_GRACE, &mut self.exit).await.is_err() {
            signal_all(libc::SIGKILL);
            let _ = timeout(HANGUP_GRACE, &mut self.exit).await;
        }
    }
}

pub async fn serve(state: Shared, socket: WebSocket, cwd: PathBuf, size: PtySize) {
    let mut socket = Socket::new(socket);
    let shell = tokio::task::spawn_blocking(move || Shell::spawn(cwd, size))
        .await
        .unwrap_or_else(|_| Err("Cannot open a terminal".to_owned()));
    let mut shell = match shell {
        Ok(shell) => shell,
        Err(message) => {
            tracing::warn!("{message}");
            let _ = socket.send_json(&TerminalEvent::Error { message }).await;
            socket.close(close_code::ERROR, "no terminal").await;
            return;
        }
    };
    tracing::info!("terminal opened");
    let mut closing = None;
    loop {
        tokio::select! {
            () = state.shutdown.cancelled() => {
                closing = Some((close_code::AWAY, "daemon is stopping"));
                break;
            }
            message = socket.recv() => match message {
                Some(Message::Binary(bytes)) => {
                    if !shell.write(bytes) {
                        closing = Some((close_code::SIZE, "too much input"));
                        break;
                    }
                }
                Some(Message::Text(text)) => {
                    if let Ok(TerminalControl::Resize { cols, rows }) = serde_json::from_str(&text) {
                        let _ = shell.master.resize(self::size(cols, rows));
                    }
                }
                _ => break,
            },
            output = shell.output.recv() => match output {
                Some(bytes) => {
                    if socket.send(Message::Binary(bytes)).await.is_err() {
                        break;
                    }
                }
                None => {
                    let exit = timeout(HANGUP_GRACE, &mut shell.exit).await;
                    let code = exit.ok().and_then(Result::ok).flatten();
                    let _ = socket.send_json(&TerminalEvent::Exit { code }).await;
                    socket.close(close_code::NORMAL, "shell exited").await;
                    tracing::info!("terminal closed by the shell");
                    return;
                }
            },
        }
    }
    shell.hang_up().await;
    if let Some((code, reason)) = closing {
        socket.close(code, reason).await;
    }
    tracing::info!("terminal closed");
}
