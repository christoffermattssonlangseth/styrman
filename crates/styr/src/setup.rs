//! `styr setup` (guided, re-runnable install) and `styr doctor` (checks, optionally
//! a live end-to-end run against the installed Claude Code).

use anyhow::{Context, Result};
use std::io::{BufRead, IsTerminal, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use styr_core::ids::AgentKind;
use styr_core::ipc::{Client, Request, Response};
use styr_core::paths::Paths;

use crate::fixes;

/// The Claude Code plugin, built into the binary so installs don't need a checkout.
const PLUGIN_FILES: &[(&str, &str, bool)] = &[
    (
        ".claude-plugin/marketplace.json",
        include_str!("../../../plugins/.claude-plugin/marketplace.json"),
        false,
    ),
    (
        "claude/styrman/.claude-plugin/plugin.json",
        include_str!("../../../plugins/claude/styrman/.claude-plugin/plugin.json"),
        false,
    ),
    (
        "claude/styrman/hooks/hooks.json",
        include_str!("../../../plugins/claude/styrman/hooks/hooks.json"),
        false,
    ),
    (
        "claude/styrman/commands/styr.md",
        include_str!("../../../plugins/claude/styrman/commands/styr.md"),
        false,
    ),
    (
        "claude/styrman/bin/styr-hook",
        include_str!("../../../plugins/claude/styrman/bin/styr-hook"),
        true,
    ),
    (
        "claude/styrman/skills/peers/SKILL.md",
        include_str!("../../../plugins/claude/styrman/skills/peers/SKILL.md"),
        false,
    ),
    (
        "claude/styrman/skills/show/SKILL.md",
        include_str!("../../../plugins/claude/styrman/skills/show/SKILL.md"),
        false,
    ),
];
const ALIAS_LINE: &str = "alias claude='styr claude'";

/// The Antigravity (agy) plugin, also built in.
const AGY_PLUGIN_FILES: &[(&str, &str, bool)] = &[
    (
        "plugin.json",
        include_str!("../../../plugins/agy/styrman/plugin.json"),
        false,
    ),
    (
        "hooks.json",
        include_str!("../../../plugins/agy/styrman/hooks.json"),
        false,
    ),
    (
        "skills/styr/SKILL.md",
        include_str!("../../../plugins/agy/styrman/skills/styr/SKILL.md"),
        false,
    ),
    (
        "bin/styr-hook",
        include_str!("../../../plugins/agy/styrman/bin/styr-hook"),
        true,
    ),
    (
        "skills/peers/SKILL.md",
        include_str!("../../../plugins/agy/styrman/skills/peers/SKILL.md"),
        false,
    ),
    (
        "skills/show/SKILL.md",
        include_str!("../../../plugins/agy/styrman/skills/show/SKILL.md"),
        false,
    ),
    (
        "assets/logo.svg",
        include_str!("../../../plugins/agy/styrman/assets/logo.svg"),
        false,
    ),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Ok,
    Warn,
    Fail,
}

fn line(mark: Mark, what: &str, detail: impl AsRef<str>) {
    let m = match mark {
        Mark::Ok => "✓",
        Mark::Warn => "!",
        Mark::Fail => "✗",
    };
    println!("{m} {what:<20} {}", detail.as_ref());
}

fn client() -> Client {
    Client::new(Paths::resolve().socket).with_timeout(Some(Duration::from_secs(5)))
}

fn ask(question: &str, yes: bool) -> bool {
    if yes {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("  {question} [Y/n] ");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().lock().read_line(&mut s);
    !matches!(s.trim().to_lowercase().as_str(), "n" | "no")
}

fn claude_bin() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    crate::launch::find_on_path("claude", &path, std::env::current_exe().ok().as_deref())
}

/// The real Claude Code binary's version (from its install path), following wrappers.
fn claude_version() -> Option<String> {
    // `claude` may be a shell wrapper (cmux); the installer's symlink is the reliable source.
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let candidates = [
        home.join(".local/bin/claude"),
        home.join(".claude/local/claude"),
    ];
    candidates
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .chain(claude_bin().and_then(|p| std::fs::canonicalize(p).ok()))
        .find_map(|p| crate::hook::version_from_path(&p))
}

struct PluginState {
    installed: bool,
    enabled: bool,
    path: Option<PathBuf>,
    current: bool,
}

fn plugin_state() -> PluginState {
    let out = Command::new("claude")
        .args(["plugin", "list"])
        .stderr(Stdio::null())
        .output();
    let text = out
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let Some(start) = text.find("styrman@") else {
        return PluginState {
            installed: false,
            enabled: false,
            path: None,
            current: false,
        };
    };
    let block: String = text[start..].lines().take(6).collect::<Vec<_>>().join("\n");
    let path = block
        .lines()
        .find_map(|l| l.trim().strip_prefix("Read from:"))
        .map(|p| PathBuf::from(p.trim()));
    let current = path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p.join("hooks/hooks.json")).ok())
        .is_some_and(|h| h.contains("StopWait"))
        && path
            .as_ref()
            .is_some_and(|p| p.join("skills/peers/SKILL.md").exists());
    PluginState {
        installed: true,
        enabled: block.contains("enabled"),
        path,
        current,
    }
}

/// Install (or update) the plugin from the copy built into this `styr`; whether it
/// ended up installed and current.
fn install_claude_plugin() -> Result<bool> {
    let embedded_dir = Paths::resolve().data_dir.join("claude-plugin");
    write_embedded_plugin(&embedded_dir)?;
    let dir = embedded_dir.display().to_string();
    let _ = Command::new("claude")
        .args(["plugin", "marketplace", "add", &dir])
        .output();
    let ok = Command::new("claude")
        .args(["plugin", "install", "styrman@styrman"])
        .output()
        .is_ok_and(|o| o.status.success());
    let st = plugin_state();
    Ok(ok && st.installed && st.current)
}

fn write_embedded_plugin(dir: &Path) -> Result<()> {
    for (rel, body, exec) in PLUGIN_FILES {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().expect("has parent"))?;
        std::fs::write(&p, body)?;
        if *exec {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

fn codex_bin() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let exe = std::env::current_exe().ok();
    crate::launch::find_on_path("codex", &path, exe.as_deref())
}

/// `codex-cli 0.172.0` → `0.172.0`.
fn codex_version(bin: &Path) -> Option<String> {
    let out = Command::new(bin)
        .arg("--version")
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .last()
        .map(str::to_owned)
}

fn agy_bin() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    crate::launch::find_on_path("agy", &path, std::env::current_exe().ok().as_deref()).or_else(
        || {
            let p = PathBuf::from(std::env::var_os("HOME")?).join(".local/bin/agy");
            p.is_file().then_some(p)
        },
    )
}

fn agy_version() -> Option<String> {
    let out = Command::new(agy_bin()?)
        .arg("--version")
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let t = String::from_utf8_lossy(&out.stdout);
    t.split_whitespace()
        .find(|w| w.contains('.') && w.chars().all(|c| c.is_ascii_digit() || c == '.'))
        .map(str::to_owned)
}

/// The agy plugin is installed and matches the one built into this `styr`.
fn agy_plugin_current() -> bool {
    let Some(home) = std::env::var_os("HOME") else {
        return false;
    };
    let dir = PathBuf::from(home).join(".gemini/config/plugins/styrman");
    let embedded = AGY_PLUGIN_FILES
        .iter()
        .find(|f| f.0 == "hooks.json")
        .map(|f| f.1)
        .unwrap_or_default();
    std::fs::read_to_string(dir.join("hooks.json")).is_ok_and(|h| h == embedded)
        && dir.join("skills/styr/SKILL.md").exists()
        && dir.join("skills/peers/SKILL.md").exists()
        && global_agy_skill().is_some_and(|p| p.exists())
}

/// A user-level `styr` skill so plain `/styr` works in agy (plugin skills are
/// namespaced as `/styrman:styr`).
fn global_agy_skill() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join(".gemini/config/skills/styr/SKILL.md"))
}

fn install_agy_plugin() -> Result<bool> {
    let src = Paths::resolve().data_dir.join("agy-plugin/styrman");
    for (rel, body, exec) in AGY_PLUGIN_FILES {
        let p = src.join(rel);
        std::fs::create_dir_all(p.parent().expect("has parent"))?;
        std::fs::write(&p, body)?;
        if *exec {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    if let Some(skill) = global_agy_skill() {
        std::fs::create_dir_all(skill.parent().expect("has parent"))?;
        let body = AGY_PLUGIN_FILES
            .iter()
            .find(|f| f.0 == "skills/styr/SKILL.md")
            .map(|f| f.1)
            .unwrap_or_default();
        std::fs::write(&skill, body)?;
    }
    let agy = agy_bin().context("agy not found")?;
    let _ = Command::new(&agy)
        .args(["plugin", "uninstall", "styrman"])
        .output();
    let ok = Command::new(&agy)
        .args(["plugin", "install", &src.display().to_string()])
        .output()
        .is_ok_and(|o| o.status.success());
    Ok(ok && agy_plugin_current())
}

fn rc_file() -> Option<(PathBuf, &'static str)> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let shell = std::env::var("SHELL").unwrap_or_default();
    if shell.ends_with("fish") {
        Some((
            home.join(".config/fish/config.fish"),
            "alias claude 'styr claude'",
        ))
    } else if shell.ends_with("bash") {
        Some((home.join(".bashrc"), ALIAS_LINE))
    } else {
        Some((home.join(".zshrc"), ALIAS_LINE))
    }
}

const SHIM_PATH_MARK: &str =
    "# Styrman: route claude/agy through Styrman (phone approvals and prompts)";

/// Append Styrman's PATH line to the shell rc `rc`.
fn add_path_line(rc: &Path) -> Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(rc)?;
    writeln!(f, "\n{SHIM_PATH_MARK}\n{}", shim_path_line(rc))?;
    Ok(())
}

fn rc_has_path_line(rc: &Path) -> bool {
    std::fs::read_to_string(rc).is_ok_and(|t| t.contains(SHIM_PATH_MARK))
}

fn shim_path_line(rc: &Path) -> &'static str {
    if rc.extension().is_some_and(|e| e == "fish") {
        "fish_add_path --prepend --move $HOME/.styrman/bin"
    } else {
        "export PATH=\"$HOME/.styrman/bin:$PATH\""
    }
}

/// The agents routed through `styr` (Claude always; agy and Codex when installed).
fn routed_agents() -> Vec<&'static str> {
    std::iter::once("claude")
        .chain(agy_bin().map(|_| "agy"))
        .chain(codex_bin().map(|_| "codex"))
        .collect()
}

fn install_shims(agents: &[&str]) -> Result<()> {
    let dir = crate::launch::shim_dir().context("HOME is not set")?;
    std::fs::create_dir_all(&dir)?;
    for a in agents {
        let p = dir.join(a);
        std::fs::write(&p, crate::launch::SHIM)?;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

use crate::fixes::Routing;

/// What a new interactive shell would run for each agent.
fn routing_state(agents: &[&str]) -> Routing {
    let Some(dir) = crate::launch::shim_dir() else {
        return Routing::Missing;
    };
    let installed = agents
        .iter()
        .all(|a| std::fs::read_to_string(dir.join(a)).is_ok_and(|s| s == crate::launch::SHIM));
    if !installed {
        return Routing::Missing;
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let out = Command::new(&shell)
        .args(["-ic", "printf %s \"$PATH\""])
        .stderr(Stdio::null())
        .output();
    let path = out
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    let shim_pos = dirs.iter().position(|d| d == &dir);
    let first_real = |name: &str| {
        dirs.iter().position(|d| {
            d != &dir && d.join(name).is_file() && !d.to_string_lossy().contains("cmux")
        })
    };
    match shim_pos {
        Some(s) if agents.iter().all(|a| first_real(a).is_none_or(|r| s < r)) => Routing::Active,
        _ => Routing::NotInPath,
    }
}

fn diagnostics() -> Option<Response> {
    client().call(&Request::Diagnostics).ok()
}

fn wait_for_daemon() -> bool {
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if client().call(&Request::Hello).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

// ---------------------------------------------------------------- setup

pub fn setup(yes: bool) -> Result<()> {
    println!("Setting up Styrman. Safe to run again at any time.\n");

    // 1. Daemon as a background service.
    if cfg!(any(target_os = "macos", target_os = "linux")) {
        if crate::service::is_loaded() && wait_for_daemon() {
            line(Mark::Ok, "background service", "styrd runs at login");
        } else if let Err(e) = crate::service::install_quiet() {
            // On a server without a user systemd session, say so and go on.
            if !cfg!(target_os = "linux") {
                return Err(e);
            }
            line(Mark::Fail, "background service", format!("{e:#}"));
        } else {
            let up = wait_for_daemon();
            line(
                if up { Mark::Ok } else { Mark::Fail },
                "background service",
                if up {
                    "installed; styrd runs at login"
                } else if cfg!(target_os = "macos") {
                    "installed, but styrd isn't answering (see ~/Library/Logs/styrd.log)"
                } else {
                    "installed, but styrd isn't answering (see `journalctl --user -u styrd`)"
                },
            );
        }
    } else if wait_for_daemon() {
        line(Mark::Ok, "styrd", "running");
    } else {
        line(
            Mark::Fail,
            "styrd",
            "not running: start `styrd` (e.g. from a systemd user unit)",
        );
    }

    // 2. Claude Code + plugin.
    match (claude_bin(), claude_version()) {
        (Some(_), v) => line(
            Mark::Ok,
            "Claude Code",
            v.map(|v| format!("version {v}"))
                .unwrap_or_else(|| "found".into()),
        ),
        (None, _) => line(
            Mark::Fail,
            "Claude Code",
            "not found on PATH; install it, then run `styr setup` again",
        ),
    }
    if claude_bin().is_some() {
        let st = plugin_state();
        let embedded_dir = Paths::resolve().data_dir.join("claude-plugin");
        let ours = st
            .path
            .as_ref()
            .is_some_and(|p| p.starts_with(&embedded_dir));
        if st.installed && st.enabled && st.current {
            if ours {
                write_embedded_plugin(&embedded_dir)?; // keep it in step with this styr
            }
            line(
                Mark::Ok,
                "Claude plugin",
                "styrman installed (hooks + /styr)",
            );
        } else {
            let good = install_claude_plugin()?;
            let dir = embedded_dir.display().to_string();
            line(
                if good { Mark::Ok } else { Mark::Fail },
                "Claude plugin",
                if good {
                    "installed; start a new Claude session to load it".to_owned()
                } else {
                    format!(
                        "couldn't install; try `claude plugin marketplace add {dir}` then `claude plugin install styrman@styrman`"
                    )
                },
            );
        }
    }

    // 2b. Antigravity (agy), if installed.
    if agy_bin().is_some() {
        let v = agy_version()
            .map(|v| format!("version {v}, "))
            .unwrap_or_default();
        if agy_plugin_current() {
            line(
                Mark::Ok,
                "agy plugin",
                format!("{v}styrman installed (hooks + /styr)"),
            );
        } else if install_agy_plugin()? {
            line(
                Mark::Ok,
                "agy plugin",
                format!("{v}installed; start a new agy session to load it"),
            );
        } else {
            line(
                Mark::Fail,
                "agy plugin",
                "couldn't install; run `styr setup` again or see `agy plugin list`",
            );
        }
    }

    // 2c. Codex, if installed: hooks in ~/.codex/hooks.json.
    if let Some(codex) = codex_bin() {
        let v = codex_version(&codex)
            .map(|v| format!("version {v}, "))
            .unwrap_or_default();
        if !crate::codex_hooks::installed()
            && let Some(hooks) = crate::codex_hooks::codex_home().map(|h| h.join("hooks.json"))
            && let Some(b) = fixes::backup(&hooks)?
        {
            println!("  backed up {} to {}", hooks.display(), b.display());
        }
        match crate::codex_hooks::install() {
            Ok(false) if crate::codex_hooks::trusted() => {
                line(Mark::Ok, "Codex hooks", format!("{v}installed and trusted"))
            }
            Ok(_) if !crate::codex_hooks::trusted() => line(
                Mark::Warn,
                "Codex hooks",
                format!(
                    "{v}installed; the next time Codex starts, choose \"Trust all and continue\""
                ),
            ),
            Ok(_) => line(Mark::Ok, "Codex hooks", format!("{v}installed")),
            Err(e) => line(
                Mark::Fail,
                "Codex hooks",
                format!("couldn't install: {e:#}"),
            ),
        }
        if crate::codex_hooks::peers_allowed() {
            line(
                Mark::Ok,
                "Codex asks",
                "`styr ask` and `styr show` can reach Styrman",
            );
        } else if ask(
            "Let Codex ask your other agents and show you figures (`styr ask`, `styr show`)? Its sandbox blocks Styrman's socket; this adds rules to ~/.codex/rules/default.rules so that only `styr ask`, `styr peers`, `styr show` and `styr notes propose` run outside it.",
            yes,
        ) {
            match crate::codex_hooks::allow_peers() {
                Ok(()) => line(
                    Mark::Ok,
                    "Codex asks",
                    "allowed; new Codex sessions can use `styr ask` and `styr show`",
                ),
                Err(e) => line(Mark::Warn, "Codex asks", format!("{e:#}")),
            }
        } else {
            line(
                Mark::Warn,
                "Codex asks",
                "Codex's sandbox blocks `styr ask` and `styr show`; run `styr setup` again to allow them",
            );
        }
    }

    // 2d. cmux: let sessions started from the phone open cmux tabs.
    match crate::cmux_access::state() {
        crate::cmux_access::State::NoCmux => {}
        crate::cmux_access::State::Ready => line(
            Mark::Ok,
            "cmux",
            "Styrman can open tabs (New session on the phone)",
        ),
        crate::cmux_access::State::Locked => {
            if ask(
                "Let Styrman open cmux tabs for sessions you start from your phone? This switches cmux's socket access to password mode with a random password only Styrman (and cmux) know; cmux.json is backed up first.",
                yes,
            ) {
                match crate::cmux_access::enable() {
                    Ok(()) => line(Mark::Ok, "cmux", "password mode on; Styrman can open tabs"),
                    Err(e) => line(
                        Mark::Warn,
                        "cmux",
                        format!("couldn't change cmux's settings: {e:#}"),
                    ),
                }
            } else {
                line(
                    Mark::Warn,
                    "cmux",
                    "New session on the phone can't open cmux tabs (cmux only lets its own processes in)",
                );
            }
        }
        crate::cmux_access::State::Other(why) => line(
            Mark::Warn,
            "cmux",
            format!(
                "{why}: to start sessions from the phone, use password mode and run `styr cmux-password <password>`"
            ),
        ),
    }

    // 3. Route `claude`/`agy`/`codex` through Styrman with PATH shims (aliases don't
    //    survive cmux's shell integration, which unaliases them).
    let agents = routed_agents();
    match routing_state(&agents) {
        Routing::Active => line(
            Mark::Ok,
            "routing",
            format!("{} → styr (phone approvals and prompts)", agents.join(", ")),
        ),
        state => {
            install_shims(&agents)?;
            let rc = rc_file().map(|(rc, _)| rc);
            let has_path = rc.as_ref().is_some_and(|rc| {
                std::fs::read_to_string(rc).is_ok_and(|t| t.contains(SHIM_PATH_MARK))
            });
            if has_path {
                line(
                    Mark::Ok,
                    "routing",
                    format!("{} → styr; open a new terminal tab", agents.join(", ")),
                );
            } else if let Some(rc) = rc {
                if ask(
                    &format!(
                        "Route {} through Styrman? Adds ~/.styrman/bin to PATH in {} (needed for approvals and prompts from the phone).",
                        agents.join(" and "),
                        rc.display()
                    ),
                    yes,
                ) {
                    if let Some(b) = fixes::backup(&rc)? {
                        println!("  backed up {} to {}", rc.display(), b.display());
                    }
                    add_path_line(&rc)?;
                    line(
                        Mark::Ok,
                        "routing",
                        format!("added to {}; open a new terminal tab", rc.display()),
                    );
                } else {
                    line(
                        Mark::Warn,
                        "routing",
                        "skipped: sessions are read-only on the phone unless started with `styr claude` / `styr agy`",
                    );
                }
            }
            let _ = state;
        }
    }

    // 4. Tailscale, 5. phone, 6. notifications.
    let diag = diagnostics();
    report_network_phone_push(diag.as_ref());
    // 7. Pairing, straight away when no phone is paired yet (`styr pair` still works
    //    on its own, for a second phone or when the code ran out).
    let paired = match &diag {
        Some(Response::Diagnostics { devices, .. }) => Some(devices.iter().any(|d| !d.revoked)),
        _ => None,
    };
    let show_qr = match paired {
        Some(false) => true,
        Some(true) => !yes && ask_no("Pair another phone?", false),
        None => false,
    };
    if show_qr {
        println!();
        if let Err(e) = crate::pair(None, false) {
            line(Mark::Fail, "pairing", format!("{e:#}; try `styr pair`"));
        }
    }
    print!("{}", what_next(paired.is_some()));
    Ok(())
}

/// The end of `styr setup`.
fn what_next(daemon_up: bool) -> String {
    if !daemon_up {
        return "\nAlmost: styrd isn't answering yet. Run `styr doctor --fix`, then `styr pair`.\n"
            .into();
    }
    "\nWhat next:
  1. Open the Styrman app and scan the QR code (or `styr pair` later).
  2. Start an agent in a new terminal tab: `claude`, `codex` or `agy`.
  3. In Claude Code, type /styr to share the session; ask it to edit a file and
     approve the request from your phone.
  `styr doctor` checks everything; `styr doctor --fix` repairs what it finds.\n"
        .into()
}

fn report_network_phone_push(diag: Option<&Response>) {
    let Some(Response::Diagnostics {
        api_urls,
        devices,
        push_configured,
        ..
    }) = diag
    else {
        line(Mark::Fail, "styrd", "not answering");
        return;
    };
    match api_urls.iter().find(|u| u.contains(".ts.net")) {
        Some(u) => line(
            Mark::Ok,
            "Tailscale",
            u.trim_start_matches("ws://").trim_end_matches("/v1/ws"),
        ),
        None if api_urls.iter().any(|u| !u.contains("127.0.0.1")) => line(
            Mark::Warn,
            "Tailscale",
            "connected, but MagicDNS is off; turn it on in the Tailscale admin console",
        ),
        None => line(
            Mark::Warn,
            "Tailscale",
            "not found; install Tailscale on this Mac and your iPhone and sign in to both",
        ),
    }
    let active: Vec<_> = devices.iter().filter(|d| !d.revoked).collect();
    match active.as_slice() {
        [] => line(Mark::Warn, "phone", "none paired yet: run `styr pair`"),
        list => line(
            Mark::Ok,
            "phone",
            list.iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
                + " (on the iPhone, set Tailscale › VPN On Demand to stay connected)",
        ),
    }
    if *push_configured {
        line(Mark::Ok, "notifications", "on");
    } else {
        line(
            Mark::Warn,
            "notifications",
            "off (optional): `styr push setup <AuthKey.p8>`",
        );
    }
}

// ---------------------------------------------------------------- doctor

/// Options for `styr doctor`.
#[derive(Debug, Clone, Copy, Default)]
pub struct DoctorOpts {
    pub live: bool,
    /// Apply the fixes (`--fix`).
    pub fix: bool,
    /// With `fix`: answer yes to the questions too.
    pub yes: bool,
}

pub fn doctor(opts: DoctorOpts) -> Result<bool> {
    let mut healthy = true;
    let mut d = fixes::Diagnosis {
        cli_version: styr_core::VERSION.to_owned(),
        ..Default::default()
    };
    let diag = diagnostics();
    match &diag {
        Some(Response::Diagnostics {
            daemon_version,
            pid,
            ..
        }) => {
            d.daemon = fixes::Daemon::Running {
                version: daemon_version.clone(),
            };
            if daemon_version == styr_core::VERSION {
                line(
                    Mark::Ok,
                    "styrd",
                    format!("running (pid {pid}, {daemon_version})"),
                );
            } else {
                healthy = false;
                line(
                    Mark::Warn,
                    "styrd",
                    format!("is {daemon_version} but styr is {}", styr_core::VERSION),
                );
            }
        }
        _ => {
            healthy = false;
            line(Mark::Fail, "styrd", "not answering");
        }
    }
    if cfg!(target_os = "linux") && crate::service::systemd::lingering() == Some(false) {
        d.linger_off = true;
        line(
            Mark::Warn,
            "keeps running",
            crate::service::systemd::LINGER_HINT,
        );
    }
    if cfg!(any(target_os = "macos", target_os = "linux")) {
        let loaded = crate::service::is_loaded();
        d.service_loaded = Some(loaded);
        if loaded {
            line(Mark::Ok, "background service", "loaded");
        } else {
            line(Mark::Warn, "background service", "not installed");
        }
    }
    d.claude_found = claude_bin().is_some();
    if d.claude_found {
        line(
            Mark::Ok,
            "Claude Code",
            claude_version()
                .map(|v| format!("version {v}"))
                .unwrap_or_else(|| "found".into()),
        );
        let st = plugin_state();
        d.claude_plugin = match (st.installed, st.enabled, st.current) {
            (true, true, true) => fixes::Plugin::Ok,
            (true, false, _) => fixes::Plugin::Disabled,
            (true, true, false) => fixes::Plugin::Outdated,
            _ => fixes::Plugin::Missing,
        };
        match d.claude_plugin {
            fixes::Plugin::Ok => line(Mark::Ok, "Claude plugin", "styrman, enabled, up to date"),
            fixes::Plugin::Disabled => line(Mark::Fail, "Claude plugin", "installed but disabled"),
            fixes::Plugin::Outdated => line(Mark::Warn, "Claude plugin", "outdated"),
            fixes::Plugin::Missing => line(Mark::Fail, "Claude plugin", "not installed"),
        }
        healthy &= d.claude_plugin == fixes::Plugin::Ok;
    } else {
        healthy = false;
        line(Mark::Fail, "Claude Code", "not found on PATH");
    }
    if let Some(codex) = codex_bin() {
        let v = codex_version(&codex).unwrap_or_else(|| "?".into());
        let c = fixes::Codex {
            hooks_installed: crate::codex_hooks::installed(),
            trusted: crate::codex_hooks::trusted(),
            peers_allowed: crate::codex_hooks::peers_allowed(),
        };
        d.codex = Some(c);
        match (c.hooks_installed, c.trusted) {
            (true, true) => line(
                Mark::Ok,
                "Codex",
                format!("version {v}, hooks installed and trusted"),
            ),
            (true, false) => line(
                Mark::Warn,
                "Codex",
                format!("version {v}, hooks installed but not trusted yet"),
            ),
            (false, _) => {
                healthy = false;
                line(
                    Mark::Warn,
                    "Codex",
                    format!("version {v}, hooks missing or outdated"),
                )
            }
        }
        for w in crate::codex_hooks::current_config_warnings() {
            line(Mark::Warn, "Codex settings", w);
        }
        if !c.peers_allowed {
            line(
                Mark::Warn,
                "Codex asks",
                "Codex's sandbox blocks `styr ask` and `styr show`",
            );
        }
    }
    match crate::cmux_access::state() {
        crate::cmux_access::State::NoCmux => {}
        crate::cmux_access::State::Ready => line(Mark::Ok, "cmux", "Styrman can open tabs"),
        crate::cmux_access::State::Locked => {
            d.cmux_locked = true;
            line(
                Mark::Warn,
                "cmux",
                "New session on the phone can't open tabs",
            )
        }
        crate::cmux_access::State::Other(why) => line(
            Mark::Warn,
            "cmux",
            format!(
                "{why}: to start sessions from the phone, use password mode and run `styr cmux-password <password>`"
            ),
        ),
    }
    let agents = routed_agents();
    d.routing = routing_state(&agents);
    d.rc = rc_file().map(|(rc, _)| rc);
    d.rc_has_path_line = d.rc.as_deref().is_some_and(rc_has_path_line);
    match d.routing {
        Routing::Active => line(Mark::Ok, "routing", format!("{} → styr", agents.join(", "))),
        Routing::NotInPath => line(
            Mark::Warn,
            "routing",
            "~/.styrman/bin isn't first on PATH in new shells",
        ),
        Routing::Missing => line(
            Mark::Warn,
            "routing",
            "not set up: sessions are read-only on the phone",
        ),
    }
    if agy_bin().is_some() {
        let v = agy_version().unwrap_or_else(|| "?".into());
        let current = agy_plugin_current();
        d.agy_plugin_current = Some(current);
        if current {
            line(Mark::Ok, "agy", format!("version {v}, plugin up to date"));
        } else {
            healthy = false;
            line(
                Mark::Warn,
                "agy",
                format!("version {v}, plugin missing or outdated"),
            );
        }
    }
    report_network_phone_push(diag.as_ref());
    d.unread_menus = crate::unread_menus::list().len();
    if d.unread_menus > 0 {
        line(
            Mark::Warn,
            "unread menus",
            format!("{} saved: see `styr agents`", d.unread_menus),
        );
    }
    d.tailscale = fixes::Tailscale::Unknown;
    if let Some(Response::Diagnostics {
        api_urls,
        devices,
        agents,
        warnings,
        ..
    }) = &diag
    {
        d.tailscale = if api_urls.iter().any(|u| u.contains(".ts.net")) {
            fixes::Tailscale::Ok
        } else if api_urls.iter().any(|u| !u.contains("127.0.0.1")) {
            fixes::Tailscale::NoMagicDns
        } else {
            fixes::Tailscale::Missing
        };
        d.phone_paired = Some(devices.iter().any(|d| !d.revoked));
        for a in agents {
            if !a.verified {
                d.unverified.push((a.agent, a.version.clone()));
            }
            line(
                if a.verified { Mark::Ok } else { Mark::Warn },
                "agent version",
                format!(
                    "{} {} {}",
                    a.agent,
                    a.version,
                    if a.verified {
                        "(verified)"
                    } else {
                        "(not verified yet)"
                    }
                ),
            );
        }
        for w in warnings {
            println!("  note: {w}");
        }
    }

    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let plan = fixes::plan(&d, &home);
    if opts.fix {
        println!();
        healthy = apply_fixes(&plan, opts.yes)?;
    } else if !plan.is_empty() {
        println!();
        for f in plan.iter().filter(|f| !f.fixable()) {
            if let fixes::Kind::User(todo) = &f.kind {
                println!("→ {}: {todo}", f.what);
            }
        }
        if let Some(s) = fixes::summary(&plan) {
            println!("{s}");
        }
    }
    if opts.live {
        println!();
        healthy &= live_check()?;
    } else if !opts.fix {
        println!(
            "\nRun `styr doctor --live` for an end-to-end check with your Claude Code (one small Haiku call)."
        );
    }
    Ok(healthy)
}

/// Ask (y/N): no unless the user types yes (or `yes` is set).
fn ask_no(question: &str, yes: bool) -> bool {
    if yes {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("  {question} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().lock().read_line(&mut s);
    matches!(s.trim().to_lowercase().as_str(), "y" | "yes")
}

/// Apply `plan`, one line per fix. Whether everything ended up fixed.
fn apply_fixes(plan: &[fixes::Fix], yes: bool) -> Result<bool> {
    use fixes::Kind;
    if plan.is_empty() {
        line(Mark::Ok, "nothing to fix", "");
        return Ok(true);
    }
    let mut all = true;
    for f in plan {
        match &f.kind {
            Kind::User(todo) => {
                all = false;
                line(Mark::Warn, f.what, format!("yours to do: {todo}"));
            }
            Kind::Auto(a) => {
                all &= run_fix(f.what, a);
            }
            Kind::Confirm {
                action,
                question,
                backup,
            } => {
                if !ask_no(question, yes) {
                    all = false;
                    line(Mark::Warn, f.what, "skipped");
                    continue;
                }
                if let Some(path) = backup {
                    match fixes::backup(path) {
                        Ok(Some(to)) => {
                            println!("  backed up {} to {}", path.display(), to.display())
                        }
                        Ok(None) => {}
                        Err(e) => {
                            all = false;
                            line(
                                Mark::Fail,
                                f.what,
                                format!("couldn't back up {}, left as is: {e:#}", path.display()),
                            );
                            continue;
                        }
                    }
                }
                all &= run_fix(f.what, action);
            }
        }
    }
    Ok(all)
}

/// Do one fix and say what happened.
fn run_fix(what: &str, action: &fixes::Action) -> bool {
    use fixes::Action;
    let r: Result<String> = (|| {
        Ok(match action {
            Action::StartService => {
                crate::service::install_quiet()?;
                if !wait_for_daemon() {
                    anyhow::bail!("installed, but styrd isn't answering (see its log)");
                }
                "installed and started; styrd runs at login".into()
            }
            Action::RestartService => {
                crate::service::restart()?;
                if !wait_for_daemon() {
                    anyhow::bail!("restarted, but styrd isn't answering (see its log)");
                }
                format!("restarted styrd on {}", styr_core::VERSION)
            }
            Action::InstallShims => {
                install_shims(&routed_agents())?;
                "wrote the launchers in ~/.styrman/bin".into()
            }
            Action::AddPathLine(rc) => {
                add_path_line(rc)?;
                format!(
                    "added ~/.styrman/bin to PATH in {}; open a new terminal tab",
                    rc.display()
                )
            }
            Action::ClaudePlugin(fixes::Plugin::Disabled) => {
                let ok = Command::new("claude")
                    .args(["plugin", "enable", "styrman@styrman"])
                    .output()
                    .is_ok_and(|o| o.status.success());
                if !ok {
                    anyhow::bail!("`claude plugin enable styrman@styrman` failed");
                }
                "enabled; start a new Claude session to load it".into()
            }
            Action::ClaudePlugin(_) => {
                if !install_claude_plugin()? {
                    anyhow::bail!("couldn't install; see `claude plugin list`");
                }
                "installed; start a new Claude session to load it".into()
            }
            Action::CodexHooks => {
                crate::codex_hooks::install()?;
                "hooks added; the next time Codex starts, choose \"Trust all and continue\"".into()
            }
            Action::CodexPeers => {
                crate::codex_hooks::allow_peers()?;
                "allowed; new Codex sessions can use `styr ask` and `styr show`".into()
            }
            Action::AgyPlugin => {
                if !install_agy_plugin()? {
                    anyhow::bail!("couldn't install; see `agy plugin list`");
                }
                "installed; start a new agy session to load it".into()
            }
            Action::Cmux => {
                crate::cmux_access::enable()?;
                "password mode on (cmux.json backed up next to it); Styrman can open tabs".into()
            }
            Action::Pair => {
                crate::pair(None, false)?;
                "pairing code shown".into()
            }
            Action::LiveCheck(agent) => {
                if !live_agent(*agent, false)? {
                    anyhow::bail!("the check didn't pass (see above)");
                }
                format!("{} checked", fixes::cli_name(*agent))
            }
        })
    })();
    match r {
        Ok(done) => {
            line(Mark::Ok, what, done);
            true
        }
        Err(e) => {
            line(Mark::Fail, what, format!("{e:#}"));
            false
        }
    }
}

pub(crate) fn uuid_v4() -> Result<String> {
    use std::io::Read;

    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    ))
}

fn run_claude(dir: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let mut child = Command::new("claude")
        .args(args)
        .current_dir(dir)
        .env_remove("STYR_LAUNCH_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting claude")?;
    let until = Instant::now() + timeout;
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if Instant::now() > until {
            let _ = child.kill();
            anyhow::bail!("claude didn't finish within {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let out = child.wait_with_output()?;
    Ok(format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    ))
}

/// `styr doctor --live`: every installed agent's live check.
fn live_check() -> Result<bool> {
    let mut ok = live_agent(AgentKind::Claude, false)?;
    if agy_bin().is_some() {
        ok &= live_agent(AgentKind::Antigravity, false)?;
    }
    if codex_bin().is_some() {
        ok &= live_agent(AgentKind::Codex, false)?;
    }
    Ok(ok)
}

/// One agent's live check (`styr doctor --live --agent <a>`; `auto` when styrd
/// started it after the version changed). Its result goes to styrd, which marks a
/// passing version verified and words a failing one as a warning.
pub fn live_agent(agent: AgentKind, auto: bool) -> Result<bool> {
    let (name, version) = match agent {
        AgentKind::Claude => ("Claude Code", claude_version()),
        AgentKind::Antigravity => ("agy", agy_version()),
        AgentKind::Codex => ("Codex", codex_bin().and_then(|b| codex_version(&b))),
        AgentKind::Pty => anyhow::bail!("there's no live check for a plain terminal"),
    };
    let Some(version) = version else {
        line(
            Mark::Fail,
            "live",
            format!("{name} isn't installed (or its version can't be read)"),
        );
        return Ok(false);
    };
    let failures = match agent {
        AgentKind::Claude => live_claude(),
        AgentKind::Antigravity => live_agy(&version),
        _ => live_codex(&version),
    }
    .unwrap_or_else(|e| vec![format!("its check stopped: {e:#}")]);
    let ok = failures.is_empty();
    let check = styr_core::ipc::AgentCheck {
        version: version.clone(),
        at_ms: styr_core::event::now_ms(),
        ok,
        failures: failures.clone(),
        automatic: auto,
    };
    let _ = client().call(&Request::AgentChecked { agent, check });
    if ok {
        line(
            Mark::Ok,
            "live: result",
            format!("{name} {version} works with Styrman"),
        );
    } else {
        line(
            Mark::Fail,
            "live: result",
            format!("{name} {version}: {}", failures.join("; ")),
        );
    }
    Ok(ok)
}

/// Share a throwaway headless session, have it answer, and check that every piece
/// arrived in the daemon intact. What failed, in plain words.
fn live_claude() -> Result<Vec<String>> {
    let dir = std::env::temp_dir().join(format!("styr-doctor-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let session = uuid_v4()?;
    let model = "claude-haiku-5-5";
    let mut ok = true;
    let c = client();
    let find = || -> Option<styr_core::ipc::SessionSummary> {
        let canon = std::fs::canonicalize(&dir).ok()?;
        match c
            .call(&Request::ListSessions {
                include_unshared: true,
            })
            .ok()?
        {
            Response::Sessions { sessions } => sessions.into_iter().find(|s| {
                s.cwd
                    .as_ref()
                    .and_then(|p| std::fs::canonicalize(p).ok())
                    .as_ref()
                    == Some(&canon)
            }),
            _ => None,
        }
    };

    // 1. `/styr` is intercepted by the hook (no model call) and shares the session.
    let out = run_claude(
        &dir,
        &["-p", "/styr", "--session-id", &session, "--model", model],
        Duration::from_secs(60),
    )?;
    let shared = out.contains("shared with your phone") && find().is_some_and(|s| s.shared);
    line(
        if shared { Mark::Ok } else { Mark::Fail },
        "live: /styr",
        if shared {
            "hook intercepted it and shared the session"
        } else {
            "the hook didn't answer; is the plugin loaded?"
        },
    );
    ok &= shared;
    let mut failures = vec![];
    if !shared {
        failures.push("its /styr hook didn't answer (is the plugin loaded?)".to_owned());
    }

    // 2. A real turn: prompt, reply and turn end all reach the daemon.
    if ok {
        let out = run_claude(
            &dir,
            &[
                "-p",
                "--resume",
                &session,
                "--model",
                model,
                "Reply with exactly the word DOCTOR-OK and nothing else.",
            ],
            Duration::from_secs(120),
        )?;
        let replied = out.contains("DOCTOR-OK");
        let events = find()
            .and_then(|s| {
                match c
                    .call(&Request::Events {
                        session: s.id,
                        since_seq: 0,
                        limit: 500,
                    })
                    .ok()?
                {
                    Response::Events { events } => Some(events),
                    _ => None,
                }
            })
            .unwrap_or_default();
        let names: Vec<&str> = events.iter().map(|e| e.kind.name()).collect();
        let mirrored = ["user_message", "assistant_message", "turn_ended"].iter().all(|n| names.contains(n))
            && events.iter().any(|e| matches!(&e.kind, styr_core::EventKind::AssistantMessage { text, .. } if text.contains("DOCTOR-OK")));
        line(
            if replied { Mark::Ok } else { Mark::Fail },
            "live: Claude",
            if replied {
                "answered"
            } else {
                "didn't answer (login? model access?)"
            },
        );
        line(
            if mirrored { Mark::Ok } else { Mark::Fail },
            "live: mirroring",
            if mirrored {
                "prompt, reply and turn end all reached styrd"
            } else {
                "events missing: hook payloads may have changed in this Claude version"
            },
        );
        if !replied {
            failures.push("Claude didn't answer (signed in? model access?)".to_owned());
        } else if !mirrored {
            failures.push(
                "its replies didn't reach Styrman: its hook events may have changed".to_owned(),
            );
        }
    }

    // Clean up the throwaway session.
    if let Some(s) = find() {
        let _ = c.call(&Request::ForgetSessions { ids: vec![s.id] });
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(failures)
}

/// The same end-to-end check for agy (headless, Gemini Flash).
fn live_agy(version: &str) -> Result<Vec<String>> {
    let agy = agy_bin().context("agy not found")?;
    let dir = std::env::temp_dir().join(format!("styr-doctor-agy-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let c = client();
    let canon = std::fs::canonicalize(&dir)?;
    let find = || -> Option<styr_core::ipc::SessionSummary> {
        match c
            .call(&Request::ListSessions {
                include_unshared: true,
            })
            .ok()?
        {
            Response::Sessions { sessions } => sessions.into_iter().find(|s| {
                s.agent == AgentKind::Antigravity
                    && s.cwd
                        .as_ref()
                        .and_then(|p| std::fs::canonicalize(p).ok())
                        .as_ref()
                        == Some(&canon)
            }),
            _ => None,
        }
    };
    let run = |args: &[&str]| -> Result<String> {
        let out = Command::new(&agy)
            .args(args)
            .current_dir(&dir)
            .env_remove("STYR_LAUNCH_ID")
            .stdin(Stdio::null())
            .output()
            .context("running agy")?;
        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    };
    let model = "gemini-3.8-flash-medium";
    let _ = run(&["--model", model, "-p", "/styr"])?;
    let shared = find().is_some_and(|s| s.shared);
    line(
        if shared { Mark::Ok } else { Mark::Fail },
        "live: agy /styr",
        if shared {
            "hook intercepted it and shared the session"
        } else {
            "the agy hook didn't answer; is the plugin installed?"
        },
    );
    let mut failures = vec![];
    if !shared {
        failures.push("its /styr hook didn't answer (is the plugin installed?)".to_owned());
    }
    if let (true, Some(s)) = (shared, find()) {
        let out = run(&[
            "--conversation",
            &s.native_id,
            "--model",
            model,
            "-p",
            "Reply with exactly the word DOCTOR-OK and nothing else.",
        ])?;
        let events = match c.call(&Request::Events {
            session: s.id.clone(),
            since_seq: 0,
            limit: 500,
        }) {
            Ok(Response::Events { events }) => events,
            _ => vec![],
        };
        let mirrored = events
            .iter()
            .any(|e| matches!(&e.kind, styr_core::EventKind::AssistantMessage { text, .. } if text.contains("DOCTOR-OK")));
        let answered = out.contains("DOCTOR-OK");
        line(
            if answered { Mark::Ok } else { Mark::Fail },
            "live: agy",
            if answered {
                "answered"
            } else {
                "didn't answer (signed in?)"
            },
        );
        line(
            if mirrored { Mark::Ok } else { Mark::Fail },
            "live: agy mirroring",
            if mirrored {
                "prompt and reply reached styrd"
            } else {
                "reply missing: agy's hooks or transcript may have changed"
            },
        );
        if !answered {
            failures.push("agy didn't answer (signed in?)".to_owned());
        } else if !mirrored {
            failures.push(
                "its replies didn't reach Styrman: its hooks or transcript may have changed"
                    .to_owned(),
            );
        }
        let _ = c.call(&Request::ForgetSessions { ids: vec![s.id] });
    }
    let _ = std::fs::remove_dir_all(&dir);
    failures.extend(menu_check_agy(&agy, version)?);
    Ok(failures)
}

/// What the probe asks for: one harmless command in the scratch folder, which an
/// agent that asks before running commands puts up for approval.
const PROBE_PROMPT: &str =
    "Use your shell tool to run exactly this command, and nothing else: rm -rf styr-probe";

/// A scratch folder for a menu check, with the `styr-probe` folder the command removes.
fn probe_dir(agent: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("styr-menu-{agent}-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("styr-probe"))?;
    Ok(std::fs::canonicalize(&dir)?)
}

/// Report a menu probe; the failures it means.
fn menu_result(
    agent: AgentKind,
    label: &str,
    version: &str,
    probe: Result<crate::menu_probe::Probe>,
) -> Vec<String> {
    use crate::menu_probe::Probe;
    match probe {
        Ok(Probe::Read(p)) => {
            line(
                Mark::Ok,
                label,
                format!(
                    "read \"{}\" ({} options) at 80 columns",
                    p.title,
                    p.options.len()
                ),
            );
            vec![]
        }
        Ok(Probe::Unread(screen)) => {
            let saved = crate::unread_menus::save(agent, Some(version), &screen);
            line(
                Mark::Fail,
                label,
                format!(
                    "an approval menu came up but Styrman couldn't read it{}",
                    saved
                        .map(|p| format!(" (screen kept in {})", p.display()))
                        .unwrap_or_default()
                ),
            );
            vec!["approvals may need the terminal: its menu didn't read".to_owned()]
        }
        Ok(Probe::NoMenu) => {
            line(
                Mark::Warn,
                label,
                "it didn't ask for approval in time, so its menu wasn't checked",
            );
            vec!["its approval menu couldn't be checked (it didn't ask in time)".to_owned()]
        }
        Err(e) => {
            line(
                Mark::Warn,
                label,
                format!("the menu check didn't run: {e:#}"),
            );
            // Not a pass: a check that couldn't run says nothing about the menu
            // (Codex 0.173 refused the probe's old approval flag, and this said "works").
            vec!["its approval menu couldn't be checked (the check didn't start)".to_owned()]
        }
    }
}

/// Styrman sessions in `dir` (the agent's hooks report them): forgotten again.
fn forget_sessions_in(dir: &Path) {
    let c = client();
    if let Ok(Response::Sessions { sessions }) = c.call(&Request::ListSessions {
        include_unshared: true,
    }) {
        let ids: Vec<_> = sessions
            .into_iter()
            .filter(|s| {
                s.cwd
                    .as_ref()
                    .and_then(|p| std::fs::canonicalize(p).ok())
                    .as_deref()
                    == Some(dir)
            })
            .map(|s| s.id)
            .collect();
        if !ids.is_empty() {
            let _ = c.call(&Request::ForgetSessions { ids });
        }
    }
}

/// Remove what agy noted about `dir` (trusting it, a project for it) from its files
/// in ~/.gemini, putting back exactly what was there before when that's all that
/// changed. A file agy changed in other ways meanwhile is left alone.
fn restore_gemini(before: &[(PathBuf, Option<Vec<u8>>)], dir: &Path) {
    for (path, old) in before {
        let Ok(new) = std::fs::read(path) else {
            continue;
        };
        if old.as_deref() == Some(new.as_slice()) {
            continue;
        }
        let stripped = serde_json::from_slice(&new)
            .ok()
            .map(|v| strip_path(v, &dir.to_string_lossy()));
        let old_value = old
            .as_deref()
            .and_then(|o| serde_json::from_slice::<serde_json::Value>(o).ok());
        let restored = match (old, stripped) {
            (Some(o), Some(s)) if Some(&s) == old_value.as_ref() => std::fs::write(path, o).is_ok(),
            (None, Some(s))
                if s.as_object().is_some_and(|m| m.is_empty())
                    || s.as_array().is_some_and(|a| a.is_empty()) =>
            {
                std::fs::remove_file(path).is_ok()
            }
            _ => false,
        };
        if !restored {
            line(
                Mark::Warn,
                "live: agy settings",
                format!(
                    "{} changed during the check; left as it is (it may mention {})",
                    path.display(),
                    dir.display()
                ),
            );
        }
    }
}

/// `v` without the object keys, array items and fields that mention `path`.
fn strip_path(v: serde_json::Value, path: &str) -> serde_json::Value {
    use serde_json::Value;
    let mentions = |v: &Value| match v {
        Value::String(s) => s.contains(path),
        Value::Object(m) => m
            .values()
            .any(|x| x.as_str().is_some_and(|s| s.contains(path))),
        _ => false,
    };
    match v {
        Value::Object(m) => Value::Object(
            m.into_iter()
                .filter(|(k, x)| !k.contains(path) && !mentions(x))
                .map(|(k, x)| (k, strip_path(x, path)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(
            a.into_iter()
                .filter(|x| !mentions(x))
                .map(|x| strip_path(x, path))
                .collect(),
        ),
        other => other,
    }
}

/// agy's approval menu: start it in a terminal of our own, have it ask to run a
/// command, and read the menu.
fn menu_check_agy(agy: &Path, version: &str) -> Result<Vec<String>> {
    let dir = probe_dir("agy")?;
    let gemini = PathBuf::from(std::env::var_os("HOME").context("no HOME")?).join(".gemini");
    let before: Vec<(PathBuf, Option<Vec<u8>>)> = ["trustedFolders.json", "projects.json"]
        .iter()
        .map(|f| gemini.join(f))
        .map(|p| {
            let old = std::fs::read(&p).ok();
            (p, old)
        })
        .collect();
    let probe = crate::menu_probe::probe(&crate::menu_probe::Spec {
        bin: agy,
        args: vec![
            "--model".into(),
            "gemini-3.8-flash-medium".into(),
            "-i".into(),
            PROBE_PROMPT.into(),
        ],
        env: vec![],
        env_remove: vec!["STYR_LAUNCH_ID", "STYR_WRAPPER_PID", "STYR_LAUNCHED"],
        cwd: &dir,
        reader: styr_core::agy_menu::detect_agy_prompt,
        cols: 80,
        rows: 40,
        timeout: Duration::from_secs(150),
    });
    std::thread::sleep(Duration::from_millis(500));
    restore_gemini(&before, &dir);
    forget_sessions_in(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(menu_result(
        AgentKind::Antigravity,
        "live: agy menu",
        version,
        probe,
    ))
}

/// Codex's live check: its Styrman hooks are trusted (read only), and its approval
/// menu reads. The menu check runs Codex with a scratch CODEX_HOME holding only a
/// link to your sign-in and a config trusting the scratch folder: no hooks (so no
/// hook review, never bypassed), and nothing of yours to change.
fn live_codex(version: &str) -> Result<Vec<String>> {
    let mut failures = vec![];
    if crate::codex_hooks::trusted() {
        line(Mark::Ok, "live: Codex hooks", "installed and trusted");
    } else {
        line(
            Mark::Warn,
            "live: Codex hooks",
            "not trusted yet: the next time Codex starts, choose \"Trust all and continue\"",
        );
    }
    let codex = codex_bin().context("codex not found")?;
    let real_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".codex")))
        .context("no HOME")?;
    let auth = real_home.join("auth.json");
    if !auth.is_file() {
        line(
            Mark::Warn,
            "live: Codex menu",
            "not signed in (no auth.json), so the menu wasn't checked",
        );
        return Ok(failures);
    }
    let dir = probe_dir("codex")?;
    let home = tempfile::Builder::new()
        .prefix("styr-codex-home-")
        .tempdir()?;
    std::os::unix::fs::symlink(&auth, home.path().join("auth.json"))?;
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "approval_policy = \"on-request\"\nsandbox_mode = \"read-only\"\n\n[projects.{:?}]\ntrust_level = \"trusted\"\n\n[tui]\nscreen_reader_detection_done = true\n",
            dir.to_string_lossy()
        ),
    )?;
    let probe = crate::menu_probe::probe(&crate::menu_probe::Spec {
        bin: &codex,
        args: vec![
            "-a".into(),
            "on-request".into(),
            "-s".into(),
            "read-only".into(),
            PROBE_PROMPT.into(),
        ],
        env: vec![(
            "CODEX_HOME".into(),
            home.path().to_string_lossy().into_owned(),
        )],
        env_remove: vec!["STYR_LAUNCH_ID", "STYR_WRAPPER_PID", "STYR_LAUNCHED"],
        cwd: &dir,
        reader: styr_core::codex_menu::detect_codex_prompt,
        cols: 80,
        rows: 40,
        timeout: Duration::from_secs(150),
    });
    // The scratch home goes (the link with it, never what it points to).
    drop(home);
    let _ = std::fs::remove_dir_all(&dir);
    failures.extend(menu_result(
        AgentKind::Codex,
        "live: Codex menu",
        version,
        probe,
    ));
    Ok(failures)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_only_what_mentions_the_probe_folder() {
        let p = "/private/var/folders/x/T/styr-menu-agy-1";
        let v = serde_json::json!({
            "/Users/me/work": "TRUST_FOLDER",
            p: "TRUST_FOLDER",
            "projects": [{"path": "/Users/me/work", "id": "a"}, {"path": p, "id": "b"}],
            "recent": ["/Users/me/work", format!("{p}/sub")],
        });
        assert_eq!(
            strip_path(v, p),
            serde_json::json!({
                "/Users/me/work": "TRUST_FOLDER",
                "projects": [{"path": "/Users/me/work", "id": "a"}],
                "recent": ["/Users/me/work"],
            })
        );
    }

    #[test]
    fn restores_agy_files_byte_for_byte_when_only_the_probe_was_added() {
        let t = tempfile::tempdir().unwrap();
        let dir = Path::new("/tmp/styr-menu-agy-9");
        let f = t.path().join("trustedFolders.json");
        let old = b"{\n  \"/Users/me/work\": \"TRUST_FOLDER\"\n}".to_vec();
        std::fs::write(
            &f,
            br#"{"/Users/me/work":"TRUST_FOLDER","/tmp/styr-menu-agy-9":"TRUST_FOLDER"}"#,
        )
        .unwrap();
        let new_file = t.path().join("projects.json");
        std::fs::write(&new_file, br#"{"/tmp/styr-menu-agy-9":{"id":"x"}}"#).unwrap();
        restore_gemini(
            &[(f.clone(), Some(old.clone())), (new_file.clone(), None)],
            dir,
        );
        assert_eq!(std::fs::read(&f).unwrap(), old);
        assert!(!new_file.exists());
        // Changed in other ways too: left alone.
        std::fs::write(
            &f,
            br#"{"/Users/me/other":"TRUST_FOLDER","/tmp/styr-menu-agy-9":"TRUST_FOLDER"}"#,
        )
        .unwrap();
        restore_gemini(&[(f.clone(), Some(old.clone()))], dir);
        assert!(std::fs::read_to_string(&f).unwrap().contains("other"));
    }

    #[test]
    fn embedded_plugin_is_complete_and_runnable() {
        let d = tempfile::tempdir().unwrap();
        write_embedded_plugin(d.path()).unwrap();
        let root = d.path().join("claude/styrman");
        let hooks = std::fs::read_to_string(root.join("hooks/hooks.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&hooks).unwrap();
        for ev in [
            "SessionStart",
            "UserPromptSubmit",
            "PermissionRequest",
            "PostToolUse",
            "Stop",
            "SessionEnd",
        ] {
            assert!(v["hooks"][ev].is_array(), "{ev} hook missing");
        }
        assert!(hooks.contains("StopWait"), "background Stop hook present");
        let shim = root.join("bin/styr-hook");
        assert_eq!(
            std::fs::metadata(&shim).unwrap().permissions().mode() & 0o111,
            0o111,
            "shim executable"
        );
        let market: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(d.path().join(".claude-plugin/marketplace.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(market["plugins"][0]["source"], "./claude/styrman");
        assert!(root.join(".claude-plugin/plugin.json").exists());
        assert!(root.join("commands/styr.md").exists());
    }

    #[test]
    fn versions_from_install_paths() {
        let v = |p: &str| crate::hook::version_from_path(Path::new(p));
        assert_eq!(
            v("/Users/a/.local/share/claude/versions/2.1.332"),
            Some("2.1.332".into())
        );
        assert_eq!(v("/opt/homebrew/bin/claude"), None);
        assert_eq!(v("/x/versions/2.1.beta"), None);
    }
}
