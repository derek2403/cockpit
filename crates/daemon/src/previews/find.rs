//! The web servers that run on this Mac: the user's processes that listen on loopback, were
//! started in a project folder, and answer with HTTP.

use std::{
    collections::{BTreeMap, HashMap},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use protocol::PreviewSite;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
    task::JoinSet,
    time::timeout,
};

use crate::{
    config::{Config, scrubbed_env},
    process,
};

const LSOF_LIMIT: Duration = Duration::from_secs(5);
const ANSWER_LIMIT: Duration = Duration::from_millis(1500);

pub async fn servers(config: &Config) -> Vec<PreviewSite> {
    let mut listening = listening().await;
    listening.retain(|_, pid| *pid != std::process::id() as i32);
    let folders = folders(listening.values()).await;
    let mut asking = JoinSet::new();
    for (port, pid) in listening {
        let folder = folders.get(&pid).and_then(|path| label(path, config));
        // Apps and services have no project folder. Their ports can still be typed.
        if let Some(folder) = folder {
            asking.spawn(async move {
                answers(port).await.then(|| PreviewSite {
                    port,
                    program: process::name(pid),
                    folder: Some(folder),
                    share: None,
                })
            });
        }
    }
    asking.join_all().await.into_iter().flatten().collect()
}

/// Relative to where projects are, else to the home folder.
fn label(folder: &Path, config: &Config) -> Option<String> {
    let inside = folder.strip_prefix(&config.home).ok()?;
    let first = inside.iter().next()?.to_str()?;
    if first.starts_with('.') || first == "Library" {
        return None;
    }
    let shown = match folder.strip_prefix(&config.watch_root) {
        Ok(project) if project.iter().next().is_some() => project.display().to_string(),
        _ => format!("~/{}", inside.display()),
    };
    Some(shown)
}

/// Ports of this user's processes that can be reached over loopback.
pub async fn listening() -> BTreeMap<u16, i32> {
    // SAFETY: getuid only returns a number.
    let user = unsafe { libc::getuid() }.to_string();
    let args = ["-nPwa", "-u", &user, "-iTCP", "-sTCP:LISTEN", "-Fpn"];
    parse_listening(&lsof(&args).await)
}

fn parse_listening(output: &str) -> BTreeMap<u16, i32> {
    let mut found = BTreeMap::new();
    for (pid, name) in names(output) {
        let Some((host, port)) = name.rsplit_once(':') else {
            continue;
        };
        if let Ok(port) = port.parse()
            && ["*", "127.0.0.1", "[::1]"].contains(&host)
        {
            found.entry(port).or_insert(pid);
        }
    }
    found
}

async fn folders(pids: impl Iterator<Item = &i32>) -> HashMap<i32, PathBuf> {
    let pids: Vec<_> = pids.map(ToString::to_string).collect();
    if pids.is_empty() {
        return HashMap::new();
    }
    let output = lsof(&["-nPwa", "-p", &pids.join(","), "-d", "cwd", "-Fpn"]).await;
    names(&output)
        .map(|(pid, path)| (pid, PathBuf::from(path)))
        .collect()
}

/// The names in the output of `lsof -Fpn`, each with the process it belongs to.
fn names(output: &str) -> impl Iterator<Item = (i32, &str)> {
    let mut pid = None;
    output.lines().filter_map(move |line| {
        if let Some(id) = line.strip_prefix('p') {
            pid = id.parse().ok();
        }
        Some((pid?, line.strip_prefix('n')?))
    })
}

fn lsof_command(os: &str) -> Command {
    let mut command = Command::new(match os {
        "macos" => "/usr/sbin/lsof",
        _ => "lsof",
    });
    for key in scrubbed_env() {
        command.env_remove(key);
    }
    command
}

/// Empty if it fails.
async fn lsof(args: &[&str]) -> String {
    let mut command = lsof_command(std::env::consts::OS);
    command
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match timeout(LSOF_LIMIT, command.output()).await {
        Ok(Ok(output)) => String::from_utf8_lossy(&output.stdout).into_owned(),
        _ => {
            tracing::warn!("lsof did not work, so no web servers are found");
            String::new()
        }
    }
}

/// Whether a web server is there. Most refuse a request without the header `Host` before any
/// code of the site runs, so a proper one comes only second.
pub async fn answers(port: u16) -> bool {
    ask(port, "").await || ask(port, &format!("Host: localhost:{port}\r\n")).await
}

async fn ask(port: u16, header: &str) -> bool {
    let asking = async {
        let mut stream = TcpStream::connect(&loopback(port)[..]).await?;
        let question = format!("HEAD / HTTP/1.1\r\n{header}Connection: close\r\n\r\n");
        stream.write_all(question.as_bytes()).await?;
        let mut start = [0; 5];
        stream.read_exact(&mut start).await?;
        std::io::Result::Ok(start)
    };
    let start = timeout(ANSWER_LIMIT, asking).await;
    matches!(start, Ok(Ok(start)) if start == *b"HTTP/")
}

/// Some dev servers listen on only one of these.
pub fn loopback(port: u16) -> [SocketAddr; 2] {
    [
        (Ipv4Addr::LOCALHOST, port).into(),
        (Ipv6Addr::LOCALHOST, port).into(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lsof_location() {
        assert_eq!(
            lsof_command("macos").as_std().get_program(),
            "/usr/sbin/lsof"
        );
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/bin/echo", dir.path().join("lsof")).unwrap();
        let output = lsof_command("linux")
            .env("PATH", dir.path())
            .arg("p12")
            .output()
            .await
            .unwrap();
        assert_eq!(output.stdout, b"p12\n");
    }

    #[test]
    fn lsof_output() {
        let output = "p12\nf3\nn127.0.0.1:3000\nf4\nn[::1]:3000\nn*:5173\n\
                      p13\nf9\nn*:5173\nn100.64.1.2:8080\nn[::1]:4321\nnodd\n";
        let found: Vec<_> = parse_listening(output).into_iter().collect();
        assert_eq!(found, [(3000, 12), (4321, 13), (5173, 12)]);
        let folders: Vec<_> = names("p7\nfcwd\nn/w/a b\np8\nfcwd\nn/\n").collect();
        assert_eq!(folders, [(7, "/w/a b"), (8, "/")]);
    }
}
