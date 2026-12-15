//! The Tailscale CLI: its state and a restart (`tailscale down`, then `up`).
//!
//! Tailscale can break silently: the app reports Running while the Mac has lost
//! its tunnel address, so the phone can't reach styrd. A restart brings it back.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

/// Where the Tailscale CLI may be: the Mac app's binary and Homebrew's on macOS;
/// the distribution package's on Linux (and `tailscale` on PATH everywhere).
#[cfg(target_os = "macos")]
pub const CANDIDATES: &[&str] = &[
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "/opt/homebrew/bin/tailscale",
    "/usr/local/bin/tailscale",
    "tailscale",
];
#[cfg(not(target_os = "macos"))]
pub const CANDIDATES: &[&str] = &[
    "/usr/bin/tailscale",
    "/usr/local/bin/tailscale",
    "tailscale",
];

/// A command running the Tailscale CLI. The Mac app's binary acts as the CLI
/// only when it sees a terminal-ish environment (`TERM`): under launchd it
/// would otherwise try to start the app and fail ("The Tailscale GUI failed to start").
pub fn command(cli: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = Command::new(cli);
    if std::env::var_os("TERM").is_none() {
        c.env("TERM", "dumb");
    }
    c
}

/// The Tailscale CLI, if one is installed.
pub fn cli() -> Option<PathBuf> {
    CANDIDATES.iter().find_map(|c| {
        let ok = command(c)
            .arg("version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        ok.then(|| PathBuf::from(c))
    })
}

/// What `tailscale status --json` says about this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    /// `Running`, `Stopped`, `NeedsLogin`, `Starting`, …
    pub backend: String,
    pub ips: Vec<String>,
    /// MagicDNS name without the trailing dot.
    pub dns_name: Option<String>,
    /// Tailscale's own health warnings.
    pub health: Vec<String>,
}

pub fn state(cli: &PathBuf) -> Option<State> {
    let out = command(cli)
        .args(["status", "--json"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    parse_state(&out.stdout)
}

fn parse_state(json: &[u8]) -> Option<State> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    let strings = |v: &serde_json::Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    Some(State {
        backend: v["BackendState"].as_str()?.to_owned(),
        ips: strings(&v["TailscaleIPs"]),
        dns_name: v["Self"]["DNSName"]
            .as_str()
            .map(|s| s.trim_end_matches('.').to_owned())
            .filter(|s| !s.is_empty()),
        health: strings(&v["Health"]),
    })
}

/// `tailscale down`, then `tailscale up`. Err carries what the CLI said.
pub fn restart(cli: &PathBuf) -> Result<(), String> {
    run(cli, "down")?;
    std::thread::sleep(Duration::from_secs(2));
    run(cli, "up")
}

fn run(cli: &PathBuf, verb: &str) -> Result<(), String> {
    let out = command(cli)
        .arg(verb)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("tailscale {verb}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    Err(format!("tailscale {verb} failed: {msg}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_state() {
        let s = parse_state(
            br#"{"BackendState":"Running","TailscaleIPs":["100.1.2.3","fd7a::1"],
                "Self":{"DNSName":"mac.tail1.ts.net."},"Health":["relay down"]}"#,
        )
        .unwrap();
        assert_eq!(s.backend, "Running");
        assert_eq!(s.ips, ["100.1.2.3", "fd7a::1"]);
        assert_eq!(s.dns_name.as_deref(), Some("mac.tail1.ts.net"));
        assert_eq!(s.health, ["relay down"]);
        assert!(parse_state(b"{}").is_none());
    }
}

/// Run `cmd`, give up (and kill it) after `limit`. Returns success and the
/// combined output.
fn run_for(mut cmd: Command, limit: Duration) -> Option<(bool, String)> {
    use std::io::Read;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let pipe = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = r.read_to_string(&mut s);
            s
        })
    };
    let out = pipe(Box::new(child.stdout.take()?));
    let err = pipe(Box::new(child.stderr.take()?));
    let deadline = std::time::Instant::now() + limit;
    let ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let text = out.join().unwrap_or_default() + &err.join().unwrap_or_default();
    Some((ok, text))
}

/// A Tailscale device run by its own `tailscaled` (userspace networking), reached
/// through its socket. Deck links use one ("styrman-share") so that Funnel never
/// goes on for the Mac's own device: Funnel makes a device's name resolve to
/// Tailscale's public servers, which cut phones off from the Mac.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// The open-source `tailscale` CLI (the Mac app's CLI ignores `--socket`).
    pub cli: PathBuf,
    pub socket: PathBuf,
}

/// Name of the sharing device in the tailnet.
pub const SHARE_HOSTNAME: &str = "styrman-share";

/// `tailscaled` and its CLI from a Homebrew or manual install.
pub fn daemon_binaries() -> Option<(PathBuf, PathBuf)> {
    ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/usr/sbin"]
        .iter()
        .map(PathBuf::from)
        .find_map(|dir| {
            let (daemon, cli) = (dir.join("tailscaled"), dir.join("tailscale"));
            (daemon.is_file() && cli.is_file()).then_some((daemon, cli))
        })
}

impl Node {
    pub fn command(&self) -> Command {
        let mut c = command(&self.cli);
        c.arg(format!("--socket={}", self.socket.display()));
        c
    }

    pub fn state(&self) -> Option<State> {
        let mut c = self.command();
        c.args(["status", "--json"]);
        let (_, text) = run_for(c, Duration::from_secs(5))?;
        parse_state(text.find('{').map(|i| &text[i..])?.as_bytes())
    }
}

/// Whether `tailscale funnel status --json` shows Funnel on for `https_port`.
pub fn parse_funnel_on(json: &[u8], https_port: u16) -> Option<bool> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    let suffix = format!(":{https_port}");
    Some(v["AllowFunnel"].as_object().is_some_and(|allow| {
        allow
            .iter()
            .any(|(host, on)| host.ends_with(&suffix) && on.as_bool() == Some(true))
    }))
}

/// Funnel on `https_port`: `Some(true/false)`, or `None` when it can't be told.
pub fn funnel_on(node: &Node, https_port: u16) -> Option<bool> {
    let mut c = node.command();
    c.args(["funnel", "status", "--json"]);
    let (ok, text) = run_for(c, Duration::from_secs(5))?;
    // A version warning can precede the JSON.
    let json = text.find('{').map(|i| &text[i..])?;
    ok.then(|| parse_funnel_on(json.as_bytes(), https_port)).flatten()
}

/// Turn Funnel on: `https_port` on the internet → `target` (a local URL).
/// On failure: Tailscale's message and, when the tailnet admin must allow
/// Funnel first, the page that does it.
pub fn enable_funnel(node: &Node, https_port: u16, target: &str) -> Result<(), (String, Option<String>)> {
    let mut c = node.command();
    c.args(["funnel", "--bg", &format!("--https={https_port}"), target]);
    let Some((ok, text)) = run_for(c, Duration::from_secs(20)) else {
        return Err(("couldn't run tailscale".into(), None));
    };
    if ok {
        return Ok(());
    }
    let url = text
        .split_whitespace()
        .find(|w| w.starts_with("https://login.tailscale.com/"))
        .map(|w| w.trim_end_matches(['.', ',', ')']).to_owned());
    let message = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("Warning: client version"))
        .collect::<Vec<_>>()
        .join(" ");
    Err((
        if message.is_empty() { "Tailscale didn't turn Funnel on".into() } else { message },
        url,
    ))
}

#[cfg(test)]
mod funnel_tests {
    use super::*;

    #[test]
    fn funnel_status_is_read_per_port() {
        assert_eq!(parse_funnel_on(b"{}", 8443), Some(false));
        let on = br#"{"AllowFunnel":{"mac.tail1.ts.net:8443":true}}"#;
        assert_eq!(parse_funnel_on(on, 8443), Some(true));
        assert_eq!(parse_funnel_on(on, 443), Some(false));
        assert_eq!(parse_funnel_on(b"nope", 8443), None);
    }
}
