//! The screen of this Mac, as macOS's own Screen Sharing offers it on loopback. The daemon only
//! passes bytes on: the page speaks the protocol (RFB) and signs in with a password that it
//! encrypts itself, so nothing here ever sees one.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Json,
    body::Bytes,
    extract::{
        State,
        ws::{Message, WebSocket, close_code},
    },
};
use protocol::{SCREEN_BUSY, SCREEN_OFF, ScreenStatus};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::Semaphore,
    time::timeout,
};

use crate::{
    state::Shared,
    ws::{Gone, Socket},
};

/// Where Screen Sharing of macOS listens.
pub const ADDRESS: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 5900);
/// How many devices can look at once.
const MAX_SCREENS: usize = 2;
/// From a client. Keys and taps take a few bytes each.
pub const MAX_MESSAGE: usize = 64 << 10;
/// Small enough for input to get in between while a slow connection takes a large picture.
const READ_SIZE: usize = 32 << 10;
const CONNECT_LIMIT: Duration = Duration::from_secs(5);
const WRITE_LIMIT: Duration = Duration::from_secs(10);

/// One for each device that looks.
pub struct Screens(Arc<Semaphore>);

impl Default for Screens {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(MAX_SCREENS)))
    }
}

async fn connect(address: SocketAddr) -> Option<TcpStream> {
    let stream = timeout(CONNECT_LIMIT, TcpStream::connect(address)).await;
    let stream = stream.ok()?.ok()?;
    let _ = stream.set_nodelay(true);
    Some(stream)
}

/// Whether something that speaks the protocol answers.
async fn answers(address: SocketAddr) -> bool {
    let Some(mut stream) = connect(address).await else {
        return false;
    };
    let mut greeting = [0; 4];
    let read = timeout(CONNECT_LIMIT, stream.read_exact(&mut greeting)).await;
    matches!(read, Ok(Ok(_))) && &greeting == b"RFB "
}

/// `GET /api/screen`.
pub async fn status(State(state): State<Shared>) -> Json<ScreenStatus> {
    Json(ScreenStatus {
        is_on: answers(state.config.screen_addr).await,
    })
}

/// Why both sides are closed.
enum End {
    /// The page left, or takes nothing any more.
    Gone,
    /// Screen Sharing hung up, or takes nothing any more.
    HungUp,
    NotBytes,
}

impl From<Gone> for End {
    fn from(_: Gone) -> Self {
        Self::Gone
    }
}

/// One side is read only once the other has taken what came before, so nothing piles up here.
async fn pass_on(socket: &mut Socket, screen: &mut TcpStream) -> Result<(), End> {
    let mut chunk = vec![0; READ_SIZE];
    loop {
        tokio::select! {
            // Input first, so that a tap gets through a flood of pictures.
            biased;
            message = socket.recv() => match message.ok_or(End::Gone)? {
                Message::Binary(bytes) => {
                    match timeout(WRITE_LIMIT, screen.write_all(&bytes)).await {
                        Ok(Ok(())) => {}
                        _ => return Err(End::HungUp),
                    }
                }
                _ => return Err(End::NotBytes),
            },
            read = screen.read(&mut chunk) => match read {
                Ok(n @ 1..) => {
                    let bytes = Bytes::copy_from_slice(&chunk[..n]);
                    socket.send(Message::Binary(bytes)).await?;
                }
                _ => return Err(End::HungUp),
            },
        }
    }
}

/// `/ws/screen`, once the token has been checked.
pub async fn serve(state: Shared, socket: WebSocket) {
    let mut socket = Socket::new(socket);
    let Ok(_slot) = Arc::clone(&state.screens.0).try_acquire_owned() else {
        return socket.close(SCREEN_BUSY, "too many screens").await;
    };
    let Some(mut screen) = connect(state.config.screen_addr).await else {
        return socket.close(SCREEN_OFF, "Screen Sharing is off").await;
    };
    tracing::info!("screen opened");
    let end = tokio::select! {
        biased;
        () = state.shutdown.cancelled() => None,
        end = pass_on(&mut socket, &mut screen) => end.err(),
    };
    drop(screen);
    tracing::info!("screen closed");
    match end {
        Some(End::Gone) => {}
        Some(End::HungUp) => socket.close(close_code::NORMAL, "the Mac hung up").await,
        Some(End::NotBytes) => socket.close(close_code::UNSUPPORTED, "only bytes").await,
        None => socket.close(close_code::AWAY, "daemon is stopping").await,
    }
}
