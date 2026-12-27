//! `/ws/chat/{session_id}` and `/ws/events`.

use axum::extract::ws::{Message, WebSocket, close_code};
use protocol::{ChatCommand, ChatEvent, DashboardCommand, DashboardEvent, RunState};
use tokio::sync::broadcast::{Receiver, error::RecvError};
use uuid::Uuid;

use crate::{
    activity, flags, folders, outside,
    runner::{self, Change, Frame, Session, encode},
    state::Shared,
    working,
    ws::{Gone, Socket},
};

pub async fn serve_chat(state: Shared, socket: WebSocket, id: Uuid) {
    let mut socket = Socket::new(socket);
    let session = state.runner.session(id);
    let (missed, mut live) = session.subscribe();
    // Read after subscribing: one that is closed meanwhile is then reported as closed.
    let outside = state.outside.of(id).into_iter();
    let outside = outside.map(|question| encode(0, 0, ChatEvent::Question { question }));
    for frame in missed.into_iter().chain(outside) {
        if socket.send(Message::Text(frame)).await.is_err() {
            return;
        }
    }
    let mut working = working::follow(&state, &session);
    let mut elsewhere = activity::elsewhere(&state, id);
    loop {
        let sent = tokio::select! {
            () = state.shutdown.cancelled() => {
                return finish_chat(&state, &session, live, socket).await;
            }
            frame = live.recv() => match frame {
                Ok(frame) => socket.send(Message::Text(frame)).await,
                Err(RecvError::Lagged(_)) => {
                    // The client reconnects and catches up from the replay.
                    return socket.close(close_code::AGAIN, "too slow; reconnect").await;
                }
                Err(RecvError::Closed) => return,
            },
            Ok(()) = working.changed() => {
                let tasks = working.borrow_and_update().clone().unwrap_or_default();
                reply(&mut socket, ChatEvent::Working { tasks }).await
            }
            Some(activity) = elsewhere.recv() => {
                reply(&mut socket, ChatEvent::Activity { activity }).await
            }
            message = socket.recv() => {
                let Some(message) = message else { return };
                let Message::Text(text) = message else { continue };
                match serde_json::from_str(&text) {
                    Ok(ChatCommand::Prompt { folder, text, options, images }) => {
                        match runner::start(&state, &session, folder, runner::Prompt::Text(text), options, images).await {
                            Ok(()) => Ok(()),
                            Err(message) => reply(&mut socket, ChatEvent::Error { message }).await,
                        }
                    }
                    Ok(ChatCommand::Message { text, images, to }) => {
                        match runner::say(&state, &session, text, images, to).await {
                            Ok(()) => Ok(()),
                            Err(message) => reply(&mut socket, ChatEvent::Error { message }).await,
                        }
                    }
                    Ok(ChatCommand::Withdraw { id }) => {
                        let result = runner::change(&session, &id, Change::Withdraw).await;
                        changed(&mut socket, id, result).await
                    }
                    Ok(ChatCommand::SendNow { id }) => {
                        let result = runner::change(&session, &id, Change::SendNow).await;
                        changed(&mut socket, id, result).await
                    }
                    Ok(ChatCommand::Answer { id, answer }) => {
                        let result = match outside::answer(&state, session.id, &id, &answer) {
                            Some(result) => result,
                            None => runner::answer(&session, id.clone(), answer).await,
                        };
                        match result {
                            Ok(()) => Ok(()),
                            Err(message) => {
                                reply(&mut socket, ChatEvent::AnswerRefused { id, message }).await
                            }
                        }
                    }
                    Ok(ChatCommand::Abort) if session.abort() => Ok(()),
                    Ok(ChatCommand::Abort) => {
                        reply(&mut socket, ChatEvent::Status { state: RunState::Idle }).await
                    }
                    Err(_) => {
                        let message = "The daemon did not understand that message".to_owned();
                        reply(&mut socket, ChatEvent::Error { message }).await
                    }
                }
            }
        };
        if sent.is_err() {
            return;
        }
    }
}

/// A frame for this client only, outside any run.
async fn reply(socket: &mut Socket, event: ChatEvent) -> Result<(), Gone> {
    socket.send(Message::Text(encode(0, 0, event))).await
}

/// If it was accepted, everybody hears what became of it.
async fn changed(socket: &mut Socket, id: String, result: Result<(), String>) -> Result<(), Gone> {
    match result {
        Ok(()) => Ok(()),
        Err(message) => reply(socket, ChatEvent::ChangeRefused { id, message }).await,
    }
}

/// On shutdown the run is being aborted and questions are withdrawn; lets the client see that.
async fn finish_chat(
    state: &Shared,
    session: &Session,
    mut live: Receiver<Frame>,
    mut socket: Socket,
) {
    while session.is_active() || !state.outside.of(session.id).is_empty() || !live.is_empty() {
        let Ok(frame) = live.recv().await else { break };
        if socket.send(Message::Text(frame)).await.is_err() {
            return;
        }
    }
    socket.close(close_code::AWAY, "daemon is stopping").await;
}

pub async fn serve_events(state: Shared, socket: WebSocket) {
    let mut socket = Socket::new(socket);
    let mut events = state.events.subscribe();
    let mut visible = state.push.view();
    let hello = DashboardEvent::Hello {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        usage: state.usage.snapshot(),
    };
    if socket.send_json(&hello).await.is_err() {
        return;
    }
    loop {
        let event = tokio::select! {
            () = state.shutdown.cancelled() => {
                return socket.close(close_code::AWAY, "daemon is stopping").await;
            }
            message = socket.recv() => match message {
                Some(Message::Text(text)) => {
                    match serde_json::from_str(&text) {
                        Ok(DashboardCommand::Viewing { session_id }) => {
                            if let Some(id) = session_id.and_then(|id| folders::parse_session_id(&id)) {
                                flags::seen(&state, id);
                            }
                        }
                        Ok(DashboardCommand::Watching { session_id }) =>
                            visible.set(session_id.and_then(|id| folders::parse_session_id(&id))),
                        Err(_) => {}
                    }
                    continue;
                }
                Some(_) => continue,
                None => return,
            },
            event = events.recv() => match event {
                Ok(event) => event,
                Err(RecvError::Lagged(_)) => DashboardEvent::Lagged,
                Err(RecvError::Closed) => return,
            },
        };
        if socket.send_json(&event).await.is_err() {
            return;
        }
    }
}

/// A burst of tool calls costs the dashboard at most one empty notification
/// per second. The watch channel keeps the last change during the quiet period.
pub(crate) async fn agent_updates(state: Shared, mut changes: tokio::sync::watch::Receiver<()>) {
    let updates = async {
        while changes.changed().await.is_ok() {
            state.notify(DashboardEvent::AgentsChanged);
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    };
    tokio::select! {
        () = state.shutdown.cancelled() => {}
        () = updates => {}
    }
}
