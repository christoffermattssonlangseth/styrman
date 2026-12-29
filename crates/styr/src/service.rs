//! `styr service install|uninstall|status|start|stop|restart`: run styrd as a
//! per-user service, restarted if it exits: a launchd agent on macOS (starts at
//! login), a systemd user unit on Linux (`service_systemd.rs`).

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const LABEL: &str = "com.styrman.styrd";

#[path = "service_systemd.rs"]
pub mod systemd;

/// This platform has no service manager Styrman knows.
fn unsupported() -> Result<()> {
    bail!("no service manager here: run `styrd` yourself (launchd on macOS, systemd on Linux)")
}

fn plist_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home)
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist")))
}

fn domain() -> String {
    // SAFETY: getuid has no preconditions.
    format!("gui/{}", unsafe { libc::getuid() })
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The launchd plist for `styrd` at `program`, logging to `log`.
pub fn plist(program: &Path, log: &Path) -> String {
    let (p, l) = (
        xml_escape(&program.display().to_string()),
        xml_escape(&log.display().to_string()),
    );
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{p}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<true/>
	<key>ThrottleInterval</key>
	<integer>5</integer>
	<key>ProcessType</key>
	<string>Standard</string>
	<key>EnvironmentVariables</key>
	<dict>
		<key>PATH</key>
		<string>/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin</string>
	</dict>
	<key>SoftResourceLimits</key>
	<dict>
		<key>NumberOfFiles</key>
		<integer>10240</integer>
	</dict>
	<key>HardResourceLimits</key>
	<dict>
		<key>NumberOfFiles</key>
		<integer>10240</integer>
	</dict>
	<key>StandardOutPath</key>
	<string>{l}</string>
	<key>StandardErrorPath</key>
	<string>{l}</string>
</dict>
</plist>
"#
    )
}

fn launchctl(args: &[&str]) -> Result<std::process::Output> {
    Command::new("launchctl")
        .args(args)
        .output()
        .context("running launchctl")
}

/// Why this shell can't manage the login-session launchd domain, if it can't.
/// Over SSH (or another non-GUI session) `launchctl print gui/<uid>` fails with
/// 125 "Domain does not support specified action": a job stopped from here
/// could not be started again, so nothing may be stopped.
fn domain_unreachable(status_ok: bool, stderr: &str) -> Option<String> {
    if status_ok {
        return None;
    }
    let s = stderr.trim();
    (s.contains("125") || s.contains("Domain does not support")).then(|| {
        format!(
            "this shell can't manage your login services ({s}), as over SSH. \
             Nothing was stopped: styrd keeps running. Run this in a terminal on the Mac itself."
        )
    })
}

/// Refuse before touching the service when this shell can't start it again.
fn ensure_domain() -> Result<()> {
    let out = launchctl(&["print", &domain()])?;
    if let Some(why) = domain_unreachable(out.status.success(), &String::from_utf8_lossy(&out.stderr)) {
        bail!(why);
    }
    Ok(())
}

fn loaded() -> bool {
    launchctl(&["print", &format!("{}/{LABEL}", domain())]).is_ok_and(|o| o.status.success())
}

/// A path that survives upgrades: Homebrew installs into a versioned Cellar folder
/// that `brew upgrade` removes, so point launchd at the prefix's `bin` link instead.
pub fn stable_path(resolved: &std::path::Path) -> PathBuf {
    let s = resolved.to_string_lossy();
    if let Some(i) = s.find("/Cellar/")
        && let Some(name) = resolved.file_name()
    {
        let link = PathBuf::from(&s[..i]).join("bin").join(name);
        if link.canonicalize().is_ok_and(|l| l == resolved) {
            return link;
        }
    }
    resolved.to_owned()
}

/// `styrd` next to this `styr`, else on PATH.
fn find_styrd() -> Result<PathBuf> {
    if let Some(p) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("styrd")))
        && p.is_file()
    {
        return Ok(p);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|d| d.join("styrd"))
        .find(|p| p.is_file())
        .context("styrd not found (cargo install --path crates/styrd)")
}

/// The installed plist predates `Standard` (a Background job, whose children,
/// read-aloud among them, run throttled).
pub fn is_background_job() -> bool {
    plist_path()
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|s| s.contains("<string>Background</string>"))
}

pub fn is_loaded() -> bool {
    if cfg!(target_os = "linux") {
        return systemd::is_enabled();
    }
    loaded()
}

/// Install without printing (for `styr setup`).
pub fn install_quiet() -> Result<()> {
    install_inner(false)
}

pub fn install() -> Result<()> {
    install_inner(true)
}

fn install_inner(verbose: bool) -> Result<()> {
    if cfg!(target_os = "linux") {
        return systemd::install(&find_styrd()?.canonicalize()?, verbose);
    }
    if !cfg!(target_os = "macos") {
        return unsupported();
    }
    ensure_domain()?;
    let styrd = stable_path(&find_styrd()?.canonicalize()?);
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let log = home.join("Library/Logs/styrd.log");
    let path = plist_path()?;
    std::fs::create_dir_all(path.parent().expect("has parent"))?;
    if loaded() {
        let _ = launchctl(&["bootout", &format!("{}/{LABEL}", domain())]);
        // bootout returns before the job is gone; bootstrapping meanwhile fails
        // with "5: Input/output error".
        for _ in 0..50 {
            if !loaded() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    std::fs::write(&path, plist(&styrd, &log))?;
    let bootstrap = || launchctl(&["bootstrap", &domain(), &path.display().to_string()]);
    let mut out = bootstrap()?;
    if !out.status.success() {
        std::thread::sleep(std::time::Duration::from_secs(1));
        out = bootstrap()?;
    }
    if !out.status.success() {
        bail!(
            "launchctl bootstrap failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    if verbose {
        println!(
            "installed {LABEL}: {} (starts at login, restarted if it exits)",
            styrd.display()
        );
        println!("plist {}\nlog   {}", path.display(), log.display());
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    if cfg!(target_os = "linux") {
        return systemd::uninstall();
    }
    if !cfg!(target_os = "macos") {
        return unsupported();
    }
    ensure_domain()?;
    let path = plist_path()?;
    if loaded() {
        let out = launchctl(&["bootout", &format!("{}/{LABEL}", domain())])?;
        if !out.status.success() {
            bail!(
                "launchctl bootout failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    println!("removed {LABEL}; styrd no longer starts at login");
    Ok(())
}

/// Start the installed service now.
pub fn start() -> Result<()> {
    if cfg!(target_os = "linux") {
        return systemd::start();
    }
    if !cfg!(target_os = "macos") {
        return unsupported();
    }
    ensure_domain()?;
    let path = plist_path()?;
    if !path.exists() {
        bail!("the launchd agent is not installed (styr service install)");
    }
    let out = if loaded() {
        launchctl(&["kickstart", &format!("{}/{LABEL}", domain())])?
    } else {
        launchctl(&["bootstrap", &domain(), &path.display().to_string()])?
    };
    if !out.status.success() {
        bail!(
            "launchctl failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    println!("started {LABEL}");
    Ok(())
}

/// Stop the service until the next login (macOS) or boot (Linux), or `styr service start`.
pub fn stop() -> Result<()> {
    if cfg!(target_os = "linux") {
        return systemd::stop();
    }
    if !cfg!(target_os = "macos") {
        return unsupported();
    }
    ensure_domain()?;
    if loaded() {
        let out = launchctl(&["bootout", &format!("{}/{LABEL}", domain())])?;
        if !out.status.success() {
            bail!(
                "launchctl bootout failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }
    println!("stopped {LABEL} (it starts again at login, or with `styr service start`)");
    Ok(())
}

pub fn restart() -> Result<()> {
    if cfg!(target_os = "linux") {
        return systemd::restart();
    }
    if !cfg!(target_os = "macos") {
        return unsupported();
    }
    ensure_domain()?;
    if !loaded() {
        bail!("the launchd agent is not installed (styr service install)");
    }
    let out = launchctl(&["kickstart", "-k", &format!("{}/{LABEL}", domain())])?;
    if !out.status.success() {
        bail!(
            "launchctl kickstart failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    println!("restarted {LABEL}");
    Ok(())
}

pub fn status() -> Result<()> {
    if cfg!(target_os = "linux") {
        return systemd::status();
    }
    let path = plist_path()?;
    println!(
        "plist:  {}",
        if path.exists() {
            path.display().to_string()
        } else {
            "not installed".into()
        }
    );
    println!("loaded: {}", if loaded() { "yes" } else { "no" });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_without_the_login_domain_is_refused() {
        let ssh = "Could not print domain: 125: Domain does not support specified action";
        let why = domain_unreachable(false, ssh).unwrap();
        assert!(why.contains("Nothing was stopped"), "{why}");
        assert!(domain_unreachable(true, "").is_none());
        // Other failures (e.g. a missing job) are left to the command itself.
        assert!(domain_unreachable(false, "Could not find service").is_none());
    }

    #[test]
    fn plist_is_well_formed() {
        let p = plist(
            Path::new("/Users/a b/.cargo/bin/styrd"),
            Path::new("/Users/a b/Library/Logs/styrd.log"),
        );
        assert!(p.contains("<string>/Users/a b/.cargo/bin/styrd</string>"));
        assert!(p.contains("<key>KeepAlive</key>\n\t<true/>"));
        // Many helpers each hold sockets; launchd's default soft limit is 256.
        for key in ["SoftResourceLimits", "HardResourceLimits"] {
            assert!(
                p.contains(&format!(
                    "<key>{key}</key>\n\t<dict>\n\t\t<key>NumberOfFiles</key>\n\t\t<integer>10240</integer>"
                )),
                "{key} missing NumberOfFiles 10240"
            );
        }
        let out = Command::new("plutil")
            .args(["-lint", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                use std::io::Write;
                c.stdin.take().unwrap().write_all(p.as_bytes())?;
                c.wait_with_output()
            });
        if let Ok(o) = out {
            assert!(
                o.status.success(),
                "plutil: {}",
                String::from_utf8_lossy(&o.stdout)
            );
        }
    }
}

#[cfg(test)]
mod stable_path_tests {
    use super::*;

    #[test]
    fn cargo_paths_are_kept_and_unknown_cellars_too() {
        let p = PathBuf::from("/Users/me/.cargo/bin/styrd");
        assert_eq!(stable_path(&p), p);
        // A Cellar path whose bin link doesn't point back to it stays as is.
        let c = PathBuf::from("/nonexistent/Cellar/styrman/0.1.0/bin/styrd");
        assert_eq!(stable_path(&c), c);
    }
}
