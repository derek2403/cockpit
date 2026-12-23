//! What all WebSockets share: noticing dead peers, and giving up on stuck ones.

use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, close_code};
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at, timeout};

const PING_EVERY: Duration = Duration::from_secs(20);
const SILENT_FOR: Duration = Duration::from_secs(50);
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a peer gets to close after the last message.
const FAREWELL_LIMIT: Duration = Duration::from_secs(5);

/// The peer is gone or takes nothing any more.
pub struct Gone;

pub struct Socket {
    inner: WebSocket,
    ping: Interval,
    last_seen: Instant,
}

impl Socket {
    pub fn new(inner: WebSocket) -> Self {
        let mut ping = interval_at(Instant::now() + PING_EVERY, PING_EVERY);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self {
            inner,
            ping,
            last_seen: Instant::now(),
        }
    }

    /// The next text or binary message; `None` when the peer closed or went silent.
    /// Cancel-safe.
    pub async fn recv(&mut self) -> Option<Message> {
        loop {
            tokio::select! {
                // Answers that already arrived count before silence is judged.
                biased;
                message = self.inner.recv() => {
                    self.last_seen = Instant::now();
                    match message?.ok()? {
                        message @ (Message::Text(_) | Message::Binary(_)) => return Some(message),
                        Message::Close(_) => return None,
                        Message::Ping(_) | Message::Pong(_) => {}
                    }
                }
                _ = self.ping.tick() => {
                    if self.last_seen.elapsed() > SILENT_FOR {
                        return None;
                    }
                    self.send(Message::Ping(Default::default())).await.ok()?;
                }
            }
        }
    }

    pub async fn send(&mut self, message: Message) -> Result<(), Gone> {
        match timeout(SEND_TIMEOUT, self.inner.send(message)).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(Gone),
        }
    }

    pub async fn send_json(&mut self, value: &impl serde::Serialize) -> Result<(), Gone> {
        let text = serde_json::to_string(value).map_err(|_| Gone)?;
        self.send(Message::Text(text.into())).await
    }

    pub async fn close(mut self, code: u16, reason: &'static str) {
        let frame = CloseFrame {
            code,
            reason: reason.into(),
        };
        let _ = self.send(Message::Close(Some(frame))).await;
    }

    /// Sends a last message and lets the peer close, which confirms that it was handled:
    /// WebKit drops messages that a close frame overtakes before the page has seen them.
    pub async fn farewell(mut self, last: &impl serde::Serialize, reason: &'static str) -> bool {
        if self.send_json(last).await.is_err() {
            return false;
        }
        let answer = async {
            while let Some(Ok(message)) = self.inner.recv().await {
                if let Message::Close(frame) = message {
                    // Sends the reply.
                    let _ = self.inner.recv().await;
                    // A page that was just being left has not handled anything.
                    return frame.is_none_or(|frame| frame.code != close_code::AWAY);
                }
            }
            false
        };
        match timeout(FAREWELL_LIMIT, answer).await {
            Ok(confirmed) => confirmed,
            Err(_) => {
                self.close(close_code::NORMAL, reason).await;
                false
            }
        }
    }
}
