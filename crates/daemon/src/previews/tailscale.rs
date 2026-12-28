//! The `tailscale` program: what it says, and the entries of previews in its configuration.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::timeout,
};

use crate::{
    config::{Config, scrubbed_env},
    runner::signal,
};

const LIMIT: Duration = Duration::from_secs(8);
const MAX_OUTPUT: u64 = 1 << 20;
/// Beyond PATH, which launchd keeps short.
const PLACES: [&str; 3] = [
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
];

const MISSING: &str = "Tailscale was not found on the Mac. Install it there and sign in.";
const STOPPED: &str = "Tailscale is not connected on the Mac. Open it there and connect.";
const NO_HTTPS: &str = "HTTPS is off for your tailnet. In the Tailscale admin console, on the DNS \
     page, turn on MagicDNS and HTTPS Certificates.";
const SILENT: &str = "Tailscale did not answer on the Mac.";

pub struct Tailscale {
    kind: protocol::HostKind,
    /// Set by the user, and then the only one.
    configured: Option<PathBuf>,
}

struct Output {
    success: bool,
    stdout: String,
    stderr: String,
}

impl Tailscale {
    pub fn new(config: &Config) -> Self {
        Self {
            kind: config.host,
            configured: config.tailscale_bin.clone(),
        }
    }

    fn program(&self) -> Option<PathBuf> {
        if let Some(bin) = &self.configured {
            return Some(bin.clone()).filter(|bin| bin.is_file());
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        std::env::split_paths(&path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("tailscale"))
            .chain(PLACES.map(PathBuf::from))
            .find(|bin| bin.is_file())
    }

    async fn run(&self, args: &[&str]) -> Result<Output, String> {
        let program = self
            .program()
            .ok_or_else(|| crate::config::host_text(self.kind, MISSING))?;
        run(&program, args)
            .await
            .map_err(|e| crate::config::host_text(self.kind, e))
    }

    async fn json(&self, args: &[&str]) -> Result<Value, String> {
        let output = self.run(args).await?;
        if !output.success {
            tracing::warn!("tailscale {}: {}", args[0], output.stderr.trim());
            return Err(crate::config::host_text(self.kind, STOPPED));
        }
        serde_json::from_str(&output.stdout)
            .map_err(|_| crate::config::host_text(self.kind, SILENT))
    }

    /// The name of this Mac in the tailnet, if HTTPS works for it. Otherwise what to do.
    pub async fn host(&self) -> Result<String, String> {
        host(&self.json(&["status", "--json", "--peers=false"]).await?)
            .map_err(|e| crate::config::host_text(self.kind, e))
    }

    pub async fn serving(&self) -> Result<Serving, String> {
        self.json(&["serve", "status", "--json"]).await.map(Serving)
    }

    /// Makes an entry, which must not exist, and checks that it is as private as it should be.
    pub async fn add(&self, https_port: u16, proxy_port: u16) -> Result<(), String> {
        let https = format!("--https={https_port}");
        let output = self
            .run(&["serve", "--bg", &https, &target(proxy_port)])
            .await?;
        let serving = self.serving().await?;
        if serving.has(https_port, proxy_port) && !serving.is_public(https_port) {
            return Ok(());
        }
        let said = output.stdout + &output.stderr;
        // Where Serve is off, the program prints where to turn it on, and waits.
        if let Some(link) = said
            .split_whitespace()
            .find(|word| word.starts_with("https://login.tailscale.com/"))
        {
            return Err(format!(
                "Tailscale Serve is off for your tailnet. Turn it on at {link}"
            ));
        }
        tracing::warn!("tailscale serve: {}", said.trim());
        Err("Tailscale did not take the site. The log of the daemon says more.".into())
    }

    /// Only the one address, and not others that somebody may have added at the same port.
    pub async fn remove(&self, https_port: u16) -> Result<(), String> {
        let https = format!("--https={https_port}");
        let output = self.run(&["serve", &https, "--set-path=/", "off"]).await?;
        if output.success {
            Ok(())
        } else {
            Err(output.stderr.trim().to_owned())
        }
    }
}

fn target(proxy_port: u16) -> String {
    format!("http://127.0.0.1:{proxy_port}")
}

fn host(status: &Value) -> Result<String, String> {
    if status["BackendState"] != "Running" {
        return Err(STOPPED.into());
    }
    let name = status["Self"]["DNSName"].as_str().unwrap_or_default();
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    let certified = status["CertDomains"].as_array().is_some_and(|domains| {
        let mut domains = domains.iter().filter_map(Value::as_str);
        domains.any(|domain| domain.eq_ignore_ascii_case(&name))
    });
    if name.is_empty() || !certified {
        return Err(NO_HTTPS.into());
    }
    Ok(name)
}

/// Tailscale's configuration for serving.
pub struct Serving(Value);

impl Serving {
    /// Those of `serve` commands in the foreground as well.
    fn parts(&self) -> impl Iterator<Item = &Value> {
        let foreground = self.0["Foreground"].as_object();
        std::iter::once(&self.0).chain(foreground.into_iter().flat_map(|all| all.values()))
    }

    /// Every port that is mentioned in any way.
    pub fn ports(&self) -> impl Iterator<Item = u16> {
        self.parts()
            .flat_map(|part| ["TCP", "Web", "AllowFunnel"].map(|key| part[key].as_object()))
            .flatten()
            .flat_map(|entries| entries.keys())
            .filter_map(|key| port_of(key))
    }

    /// Whether the entry that was made here is still there.
    pub fn has(&self, https_port: u16, proxy_port: u16) -> bool {
        let web = self.0["Web"].as_object();
        web.into_iter().flatten().any(|(key, site)| {
            port_of(key) == Some(https_port)
                && site["Handlers"]["/"]["Proxy"]
                    .as_str()
                    .is_some_and(|proxy| proxy.trim_end_matches('/') == target(proxy_port))
        })
    }

    /// Open to the internet.
    fn is_public(&self, https_port: u16) -> bool {
        self.parts().any(|part| {
            let funnel = part["AllowFunnel"].as_object();
            funnel
                .into_iter()
                .flatten()
                .any(|(key, on)| port_of(key) == Some(https_port) && *on != Value::Bool(false))
        })
    }
}

/// Of `443` or `mac.tailnet.ts.net:443`.
fn port_of(key: &str) -> Option<u16> {
    key.rsplit(':').next()?.parse().ok()
}

async fn run(program: &Path, args: &[&str]) -> Result<Output, String> {
    let mut command = Command::new(program);
    for key in scrubbed_env() {
        command.env_remove(key);
    }
    let mut child = command
        .args(args)
        // The program of the Mac app otherwise guesses whether it was started as a command.
        .env("TAILSCALE_BE_CLI", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Tailscale cannot be started on the Mac: {e}"))?;
    let group = child.id().map(|id| id as i32);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let ended = timeout(LIMIT, async {
        let out = read(child.stdout.take(), &mut stdout);
        let err = read(child.stderr.take(), &mut stderr);
        tokio::join!(out, err);
        child.wait().await
    })
    .await;
    if ended.is_err() {
        signal(group, libc::SIGKILL);
        let _ = child.wait().await;
    }
    Ok(Output {
        success: matches!(ended, Ok(Ok(status)) if status.success()),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

async fn read(pipe: Option<impl AsyncRead + Unpin>, into: &mut Vec<u8>) {
    if let Some(pipe) = pipe {
        let _ = pipe.take(MAX_OUTPUT).read_to_end(into).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hosts() {
        let mut status = json!({"BackendState": "Running", "CertDomains": ["mac.tail1.ts.net"],
            "Self": {"DNSName": "Mac.tail1.ts.net."}});
        assert_eq!(host(&status).unwrap(), "mac.tail1.ts.net");
        status["CertDomains"] = Value::Null;
        assert_eq!(host(&status).unwrap_err(), NO_HTTPS);
        status["BackendState"] = "Stopped".into();
        assert_eq!(host(&status).unwrap_err(), STOPPED);
        assert_eq!(host(&json!({})).unwrap_err(), STOPPED);
    }

    #[test]
    fn configurations() {
        let site = |proxy: &str| json!({"Handlers": {"/": {"Proxy": proxy}}});
        let serving = Serving(json!({
            "TCP": {"443": {"HTTPS": true}, "8443": {"HTTPS": true}, "8444": {"HTTPS": true}},
            "Web": {"mac.ts.net:443": site("http://127.0.0.1:4123"),
                    "mac.ts.net:8443": site("http://127.0.0.1:5001"),
                    "mac.ts.net:8444": {"Handlers": {"/x": {"Proxy": "http://127.0.0.1:5002"}}}},
            "AllowFunnel": {"mac.ts.net:8445": true},
            "Foreground": {"x": {"TCP": {"8446": {"HTTPS": true}}}}
        }));
        let mut ports: Vec<_> = serving.ports().collect();
        ports.sort_unstable();
        ports.dedup();
        assert_eq!(ports, [443, 8443, 8444, 8445, 8446]);
        assert!(serving.has(8443, 5001));
        assert!(!serving.has(8443, 5002) && !serving.has(8444, 5002) && !serving.has(8447, 5001));
        assert!(serving.is_public(8445) && !serving.is_public(8443));
        assert_eq!(Serving(json!({})).ports().count(), 0);
    }
}
