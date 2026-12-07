//! `styr service …` on Linux: styrd as a systemd **user** service
//! (`~/.config/systemd/user/styrd.service`), started at boot when lingering is on
//! (`loginctl enable-linger`), restarted if it exits. Logs go to the journal
//! (`journalctl --user -u styrd`).
//!
//! The unit text is built on every OS (and tested on the Mac); only Linux runs it.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const UNIT: &str = "styrd.service";

fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os("HOME").context("HOME is not set")?,
    ))
}

pub fn unit_path() -> Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map_or_else(|| home().map(|h| h.join(".config")), Ok)?;
    Ok(config.join("systemd/user").join(UNIT))
}

/// A value for a unit file: `%` doubled (systemd specifiers), quoted when it has
/// spaces, quotes or backslashes.
fn unit_quote(s: &str) -> String {
    let s = s.replace('%', "%%");
    if s.chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\\')
    {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        s
    }
}

/// The PATH styrd runs with: the installing shell's (so it finds the agents, git
/// and tmux the way you do), without Styrman's own wrappers, plus the usual places.
pub fn service_path(current: Option<&std::ffi::OsStr>, home: &Path) -> String {
    let ours = home.join(".styrman");
    let mut dirs: Vec<PathBuf> = current
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    dirs.extend([
        home.join(".local/bin"),
        home.join(".cargo/bin"),
        "/usr/local/bin".into(),
        "/usr/bin".into(),
        "/bin".into(),
    ]);
    let mut seen = std::collections::HashSet::new();
    dirs.into_iter()
        .filter(|d| d.is_absolute() && !d.starts_with(&ours))
        .map(|d| d.to_string_lossy().into_owned())
        .filter(|d| !d.is_empty() && !d.contains(':') && seen.insert(d.clone()))
        .collect::<Vec<_>>()
        .join(":")
}

/// The unit file for `styrd` at `program`.
pub fn unit(program: &Path, path: &str) -> String {
    format!(
        "# Written by `styr service install`; `styr service uninstall` removes it.
[Unit]
Description=Styrman daemon (styrd): your coding agents, on your phone

[Service]
Type=simple
ExecStart={}
Restart=always
RestartSec=5
# Stopping or restarting styrd leaves the agents it started in tmux running.
KillMode=process
Environment={}

[Install]
WantedBy=default.target
",
        unit_quote(&program.display().to_string()),
        unit_quote(&format!("PATH={path}")),
    )
}

fn systemctl(args: &[&str]) -> Result<std::process::Output> {
    Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .context("running systemctl (is this a systemd system?)")
}

/// `systemctl --user …`, failing with its own words.
fn run(args: &[&str]) -> Result<()> {
    let out = systemctl(args)?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("Failed to connect to bus") || err.contains("No medium found") {
            bail!(
                "systemd user services aren't available in this session (no user bus). \
                 Log in over ssh as yourself (not su/sudo), or run `styrd` directly. \
                 ({})",
                err.trim()
            );
        }
        bail!("systemctl --user {} failed: {}", args.join(" "), err.trim());
    }
    Ok(())
}

fn word(args: &[&str]) -> String {
    systemctl(args)
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

pub fn is_active() -> bool {
    word(&["is-active", UNIT]) == "active"
}

pub fn is_enabled() -> bool {
    word(&["is-enabled", UNIT]) == "enabled"
}

/// Whether the user's services keep running after they log out (and start at boot).
pub fn lingering() -> Option<bool> {
    let user = std::env::var("USER").ok()?;
    let out = Command::new("loginctl")
        .args(["show-user", &user, "--property=Linger", "--value"])
        .output()
        .ok()?;
    match String::from_utf8_lossy(&out.stdout).trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

pub const LINGER_HINT: &str = "styrd stops when you log out: run `sudo loginctl enable-linger $USER` so it keeps running (and starts at boot)";

pub fn install(styrd: &Path, verbose: bool) -> Result<()> {
    let home = home()?;
    let path = unit_path()?;
    std::fs::create_dir_all(path.parent().expect("has parent"))?;
    let text = unit(
        styrd,
        &service_path(std::env::var_os("PATH").as_deref(), &home),
    );
    std::fs::write(&path, text)?;
    run(&["daemon-reload"])?;
    run(&["enable", UNIT])?;
    // Restart so a new binary or unit takes effect.
    run(&["restart", UNIT])?;
    if verbose {
        println!(
            "installed {UNIT}: {} (restarted if it exits)",
            styrd.display()
        );
        println!("unit {}\nlogs journalctl --user -u styrd", path.display());
        if lingering() == Some(false) {
            println!("note: {LINGER_HINT}");
        }
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let path = unit_path()?;
    if path.exists() {
        let _ = run(&["disable", "--now", UNIT]);
        std::fs::remove_file(&path)?;
        let _ = run(&["daemon-reload"]);
    }
    println!("removed {UNIT}; styrd no longer starts on its own");
    Ok(())
}

fn need_unit() -> Result<()> {
    if !unit_path()?.exists() {
        bail!("the systemd user service is not installed (styr service install)");
    }
    Ok(())
}

pub fn start() -> Result<()> {
    need_unit()?;
    run(&["start", UNIT])?;
    println!("started {UNIT}");
    Ok(())
}

pub fn stop() -> Result<()> {
    need_unit()?;
    run(&["stop", UNIT])?;
    println!("stopped {UNIT} (it starts again at boot, or with `styr service start`)");
    Ok(())
}

pub fn restart() -> Result<()> {
    need_unit()?;
    run(&["restart", UNIT])?;
    println!("restarted {UNIT}");
    Ok(())
}

pub fn status() -> Result<()> {
    let path = unit_path()?;
    println!(
        "unit:    {}",
        if path.exists() {
            path.display().to_string()
        } else {
            "not installed".into()
        }
    );
    println!(
        "enabled: {}  active: {}",
        if is_enabled() { "yes" } else { "no" },
        if is_active() { "yes" } else { "no" }
    );
    match lingering() {
        Some(true) => println!("linger:  yes (runs without you logged in)"),
        Some(false) => println!("linger:  no; {LINGER_HINT}"),
        None => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unit_runs_styrd_and_keeps_agents_on_restart() {
        let u = unit(
            Path::new("/home/me/.local/bin/styrd"),
            "/home/me/.local/bin:/usr/bin",
        );
        assert!(u.contains("ExecStart=/home/me/.local/bin/styrd\n"));
        assert!(u.contains("Restart=always"));
        assert!(u.contains("KillMode=process"));
        assert!(u.contains("Environment=PATH=/home/me/.local/bin:/usr/bin\n"));
        assert!(u.contains("WantedBy=default.target"));
    }

    #[test]
    fn odd_paths_are_quoted() {
        let u = unit(Path::new("/home/a b/bin/styrd"), "/opt/100%/bin");
        assert!(u.contains("ExecStart=\"/home/a b/bin/styrd\"\n"), "{u}");
        assert!(u.contains("Environment=PATH=/opt/100%%/bin\n"), "{u}");
    }

    #[test]
    fn the_path_keeps_yours_without_styrman_wrappers() {
        let home = Path::new("/home/me");
        let p = service_path(
            Some(std::ffi::OsStr::new(
                "/home/me/.styrman/bin:/home/me/.nvm/versions/node/v22/bin:relative:/usr/bin",
            )),
            home,
        );
        assert_eq!(
            p,
            "/home/me/.nvm/versions/node/v22/bin:/usr/bin:/home/me/.local/bin:/home/me/.cargo/bin:/usr/local/bin:/bin"
        );
        assert_eq!(
            service_path(None, home),
            "/home/me/.local/bin:/home/me/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
        );
    }
}
