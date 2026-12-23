//! The other end of `outside.rs`: what Claude Code runs, in an editor or a terminal, when it
//! asks for permission. It passes the question on to the daemon and prints the decision.
//!
//! Without a complete decision of the daemon it prints nothing, which leaves everything to
//! Claude Code. All of this is blocking and small, as it runs in the way of the user.

use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    time::Duration,
};

use serde_json::Value;

use crate::{
    config::HookAccess,
    outside::{LONGEST_WAIT, MAX_EVENT, WAIT_HEADER},
};

const CONNECT_LIMIT: Duration = Duration::from_millis(500);
/// For the head of the response, which a daemon that works sends at once.
const HEAD_LIMIT: Duration = Duration::from_secs(2);
/// The daemon ends the wait by itself; this is only for one that got stuck.
const EXTRA_WAIT: Duration = Duration::from_secs(5);
const MAX_HEAD: u64 = 16 << 10;

pub fn ask(env_file: &Path) -> Result<Option<String>, String> {
    let mut event = Vec::new();
    let read = io::stdin()
        .take(MAX_EVENT as u64 + 1)
        .read_to_end(&mut event);
    read.map_err(|e| format!("cannot read the question: {e}"))?;
    if event.len() > MAX_EVENT {
        return Err("the question is too large".into());
    }
    let entrypoint = std::env::var("CLAUDE_CODE_ENTRYPOINT").unwrap_or_default();
    let is_plain = |b: u8| b.is_ascii_alphanumeric() || b"-_".contains(&b);
    if entrypoint.is_empty() || !entrypoint.bytes().all(is_plain) {
        return Err("this was not started by Claude Code".into());
    }
    let access = HookAccess::load(env_file)?;
    let head = format!(
        // With 1.0 the body simply ends with the connection.
        "POST /api/hooks/permission?entrypoint={entrypoint} HTTP/1.0\r\n\
         Host: {}\r\nAuthorization: {}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n",
        access.address,
        access.token.bearer(),
        event.len()
    );
    exchange(access.address, head.as_bytes(), &event).map_err(|e| e.to_string())
}

fn exchange(address: SocketAddr, head: &[u8], event: &[u8]) -> io::Result<Option<String>> {
    let mut stream = TcpStream::connect_timeout(&address, CONNECT_LIMIT)?;
    stream.set_write_timeout(Some(HEAD_LIMIT))?;
    stream.set_read_timeout(Some(HEAD_LIMIT))?;
    stream.write_all(head)?;
    stream.write_all(event)?;
    let mut response = BufReader::new(stream);
    let Some(wait) = read_head(&mut response)? else {
        return Ok(None);
    };
    let wait = wait.min(LONGEST_WAIT) + EXTRA_WAIT;
    response.get_ref().set_read_timeout(Some(wait))?;
    let mut decision = String::new();
    response
        .take(2 * MAX_EVENT as u64)
        .read_to_string(&mut decision)?;
    Ok(Some(decision).filter(|decision| is_whole(decision)))
}

/// How long to wait for the body; `None` if there is nothing to wait for.
fn read_head(response: &mut impl BufRead) -> io::Result<Option<Duration>> {
    let mut lines = response.take(MAX_HEAD).lines();
    let status = lines.next().ok_or(io::ErrorKind::UnexpectedEof)??;
    let mut wait = None;
    for line in lines {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case(WAIT_HEADER.as_str())
        {
            wait = value.trim().parse().ok().map(Duration::from_secs);
        }
    }
    match status.split(' ').nth(1) {
        Some("200") => Ok(wait),
        Some("204") => Ok(None),
        code => Err(io::Error::other(format!(
            "the daemon said {}",
            code.unwrap_or("nothing useful")
        ))),
    }
}

/// A daemon that stops in the middle of its answer has not decided anything.
fn is_whole(decision: &str) -> bool {
    let decision: Value = serde_json::from_str(decision).unwrap_or_default();
    let behavior = &decision["hookSpecificOutput"]["decision"]["behavior"];
    behavior == "allow" || behavior == "deny"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// What the hook makes of these bytes, after which the connection ends.
    fn said(response: &'static str) -> Result<Option<String>, io::ErrorKind> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut request = [0; 6];
            client.read_exact(&mut request).unwrap();
            client.write_all(response.as_bytes()).unwrap();
        });
        let result = exchange(address, b"head", b"{}");
        server.join().unwrap();
        result.map_err(|e| e.kind())
    }

    #[test]
    fn only_a_whole_decision_counts() {
        const YES: &str = r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}"#;
        let ok = "HTTP/1.0 200 OK\r\nCockpit-Wait-Secs: 20\r\n\r\n";
        let respond = |head: &str, body: &str| said(String::leak(format!("{head}{body}")));
        assert_eq!(respond(ok, YES), Ok(Some(YES.to_owned())));
        for half in 0..YES.len() {
            assert_eq!(respond(ok, &YES[..half]), Ok(None), "{half}");
        }
        for other in ["{}", "allow", r#"{"decision":{"behavior":"allow"}}"#] {
            assert_eq!(respond(ok, other), Ok(None));
        }
        // Not from this daemon.
        assert_eq!(respond("HTTP/1.0 200 OK\r\n\r\n", YES), Ok(None));
        assert_eq!(respond("HTTP/1.0 204 No Content\r\n\r\n", YES), Ok(None));
        for bad in [
            "HTTP/1.0 401 Unauthorized\r\n\r\n",
            "HTTP/1.0 500 x\r\n\r\n",
        ] {
            assert!(respond(bad, YES).is_err());
        }
        assert!(said("").is_err());
        assert!(said("garbage\r\n\r\n").is_err());
    }

    #[test]
    fn a_silent_daemon_holds_nothing_up() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let started = std::time::Instant::now();
        assert!(exchange(address, b"head", b"{}").is_err());
        assert!(started.elapsed() < HEAD_LIMIT * 2);
        drop(listener);
        let started = std::time::Instant::now();
        assert!(exchange(address, b"head", b"{}").is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
