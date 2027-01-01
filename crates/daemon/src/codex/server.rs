//! One stdio connection. A turn holds a sender even while it is only reading.
//! Dropping the router disconnects all pending calls and all live streams together.
use crate::{
    runner,
    state::{Shared, lock},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    process::Stdio,
    sync::{Arc, Mutex as Lock},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin},
    sync::{Mutex, mpsc, oneshot},
    time::{Instant, sleep_until, timeout},
};

pub(super) const LOST: &str = "The Codex server stopped. Send another prompt to restart it.";
const WAIT: Duration = Duration::from_secs(30);
type Reply = oneshot::Sender<Value>;
enum Message {
    Call(&'static str, Value, Reply),
    Reply(Value),
    Listen(String, mpsc::UnboundedSender<Value>),
}
#[derive(Default)]
pub struct Server {
    slot: Mutex<Option<Client>>,
    /// The chats that each running server has open. One may still be closing as the next starts.
    open: Lock<Vec<Threads>>,
    pub(super) logs: Lock<HashMap<String, super::writers::Log>>,
}
type Threads = Arc<Lock<HashSet<String>>>;
#[derive(Clone)]
pub struct Client {
    sender: mpsc::Sender<Message>,
    pub(super) host: protocol::HostKind,
}

impl Server {
    /// Whether a Codex that is not ours has the chat open. Blocking.
    pub fn is_elsewhere(&self, state: &crate::state::AppState, thread: &str) -> bool {
        super::writers::is_held(&state.config, thread)
            && !lock(&self.open)
                .iter()
                .any(|threads| lock(threads).contains(thread))
    }

    pub async fn connect(&self, state: &Shared) -> Result<Client, String> {
        let mut slot = self.slot.lock().await;
        if let Some(client) = slot.as_ref().filter(|c| !c.sender.is_closed()) {
            return Ok(client.clone());
        }
        let bin = state
            .config
            .codex_bin
            .as_ref()
            .ok_or("Codex is unavailable")?;
        let mut command = runner::agent_command(&state.config, bin, &state.config.home);
        for key in std::env::vars_os().map(|(key, _)| key) {
            if key.as_encoded_bytes().starts_with(b"CODEX_") && key != "CODEX_HOME" {
                command.env_remove(key);
            }
        }
        let role = state.work().await.map_err(|e| e.1)?;
        let child = command
            .arg("app-server")
            .args(crate::secrets::hooks::codex_options(&state.config))
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "Cannot start Codex")?;
        drop(role);
        let (tx, rx) = mpsc::channel(64);
        let client = Client {
            sender: tx,
            host: state.config.host,
        };
        let shared = state.clone();
        state
            .tasks
            .spawn(async move { serve(shared, child, rx).await });
        let info = json!({"name":"cockpit","title":"cockpit","version":env!("CARGO_PKG_VERSION")});
        client
            .call("initialize", json!({"clientInfo":info}))
            .await?;
        *slot = Some(client.clone());
        Ok(client)
    }
}
impl Client {
    pub async fn call(&self, method: &'static str, params: Value) -> Result<Value, String> {
        let (tx, rx) = oneshot::channel();
        self.sender
            .send(Message::Call(method, params, tx))
            .await
            .map_err(|_| LOST)?;
        let mut reply = timeout(WAIT, rx)
            .await
            .map_err(|_| "Codex did not answer in time")?
            .map_err(|_| LOST)?;
        if let Some(error) = reply.get("error") {
            return Err(super::failure(self.host, error));
        }
        Ok(reply["result"].take())
    }
    pub(super) async fn reply(&self, message: Value) -> Result<(), String> {
        self.sender
            .send(Message::Reply(message))
            .await
            .map_err(|_| LOST.into())
    }

    pub async fn listen(&self, id: String) -> Result<mpsc::UnboundedReceiver<Value>, String> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.sender
            .send(Message::Listen(id, tx))
            .await
            .map_err(|_| LOST)?;
        Ok(rx)
    }
}

async fn write(input: &mut ChildStdin, message: Value) -> Result<(), ()> {
    let mut line = message.to_string();
    line.push('\n');
    timeout(WAIT, input.write_all(line.as_bytes()))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

async fn serve(state: Shared, mut child: Child, mut rx: mpsc::Receiver<Message>) {
    let group = child.id().map(|pid| pid as i32);
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut calls = HashMap::<u64, Reply>::new();
    let mut streams = HashMap::<String, mpsc::UnboundedSender<Value>>::new();
    let mut children = super::agents::Children::default();
    let threads = Threads::default();
    lock(&state.codex.open).push(threads.clone());
    let mut next = 0u64;
    let mut idle = false;
    let mut last = Instant::now();
    loop {
        let outgoing = tokio::select! {
            _ = state.shutdown.cancelled() => break,
            _ = child.wait() => break,
            _ = sleep_until(last + Duration::from_secs(60)) => {
                // Take the same lock as connect so a new turn cannot lose its server.
                let mut slot = state.codex.slot.lock().await;
                if rx.sender_strong_count() == 1 && slot.is_some() {
                    slot.take();
                    idle = true;
                    break;
                }
                last = Instant::now();
                continue;
            }
            message = rx.recv() => match message {
                Some(Message::Reply(reply)) => reply,
                Some(Message::Listen(id, tx)) => {
                    children.prune();
                    streams.retain(|_, stream| !stream.is_closed());
                    streams.insert(id, tx);
                    continue;
                }
                Some(Message::Call(method, params, reply)) => {
                    next += 1;
                    calls.insert(next, reply);
                    json!({"id":next, "method":method, "params":params})
                }
                None => break,
            },
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { break };
                let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                match msg.get("id") {
                    Some(id) if msg.get("method").is_some() => {
                        let id = id.clone();
                        if super::requests::supported(&msg["method"])
                            && let Some(tx) = children.route(&streams, &msg)
                            && tx.send(msg).is_ok()
                        {
                            last = Instant::now();
                            continue;
                        }
                        json!({"id":id,"error":{"code":-32601,"message":"Unsupported request"}})
                    }
                    Some(id) => {
                        let Some(id) = id.as_u64() else { continue };
                        let Some(reply) = calls.remove(&id) else { continue };
                        if let Some(thread) = msg["result"]["thread"]["id"].as_str() {
                            lock(&threads).insert(thread.to_owned());
                        }
                        let _ = reply.send(msg);
                        if id != 1 { continue }
                        json!({"method":"initialized"})
                    }
                    None if msg["method"] == "account/rateLimits/updated" => {
                        if let Some(usage) = super::controls::limits(&msg["params"]["rateLimits"]) {
                            state.brain.usage.report_limits(protocol::UsageProvider::Codex,&usage);
                            crate::brain::board::wake(&state);
                            state.notify(protocol::DashboardEvent::CodexUsageUpdate { usage });
                        }
                        continue;
                    }
                    None => {
                        if let Some(tx) = children.route(&streams,&msg)
                            && tx.send(msg).is_ok()
                        {
                            last = Instant::now();
                        }
                        continue;
                    }
                }
            }
        };
        // Check at the pipe, after any wait in the queue. This covers normal
        // turns, reviews, forks, side questions and steering alike.
        let Ok(_role) = state.work().await else { break };
        last = Instant::now();
        tokio::select! {
            _ = state.shutdown.cancelled() => break,
            result = write(&mut input, outgoing) => if result.is_err() { break },
        }
    }
    rx.close();
    drop(rx);
    drop(input);
    drop(streams);
    drop(calls);
    if !idle {
        runner::signal(group, libc::SIGTERM)
    }
    if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
        runner::signal(group, libc::SIGKILL);
        let _ = child.wait().await;
    }
    lock(&state.codex.open).retain(|other| !Arc::ptr_eq(other, &threads));
}
