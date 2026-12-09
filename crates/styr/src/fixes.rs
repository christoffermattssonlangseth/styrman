//! What `styr doctor --fix` may do about what `styr doctor` found.
//!
//! `styr doctor` fills in a [`Diagnosis`]; [`plan`] turns it into a list of [`Fix`]es,
//! each one of three kinds:
//! - **auto**: only touches Styrman's own things (its service, `~/.styrman/bin`),
//! - **confirm**: changes something of the user's (an agent's config, the shell rc,
//!   cmux's settings), or runs an agent: asked (y/N), and the file backed up first,
//! - **user**: only the user can do it (sign in to Tailscale, "Trust all" in Codex:
//!   Styrman never trusts hooks on the user's behalf).
//!
//! Deciding is pure, so it is tested here without touching anything.

use std::path::{Path, PathBuf};
use styr_core::ids::AgentKind;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Daemon {
    #[default]
    NotAnswering,
    Running {
        version: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Plugin {
    #[default]
    Ok,
    Disabled,
    Outdated,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Routing {
    /// Shims installed and first on PATH in a new interactive shell.
    #[default]
    Active,
    NotInPath,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tailscale {
    #[default]
    Ok,
    NoMagicDns,
    Missing,
    /// styrd isn't answering, so nobody knows.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Codex {
    pub hooks_installed: bool,
    pub trusted: bool,
    pub peers_allowed: bool,
}

/// Everything `styr doctor` found, as plain data.
#[derive(Debug, Clone, Default)]
pub struct Diagnosis {
    pub daemon: Daemon,
    /// This `styr`'s version.
    pub cli_version: String,
    /// Whether the launchd/systemd service is loaded; `None` where there is none.
    pub service_loaded: Option<bool>,
    /// Linux: the user's services stop at logout.
    pub linger_off: bool,
    pub claude_found: bool,
    pub claude_plugin: Plugin,
    /// `None` when Codex isn't installed.
    pub codex: Option<Codex>,
    /// `None` when agy isn't installed; else whether its plugin is current.
    pub agy_plugin_current: Option<bool>,
    /// cmux is there but only lets its own processes open tabs.
    pub cmux_locked: bool,
    pub routing: Routing,
    /// The shell rc file, and whether it already has Styrman's PATH line.
    pub rc: Option<PathBuf>,
    pub rc_has_path_line: bool,
    pub tailscale: Tailscale,
    /// `None` when styrd isn't answering.
    pub phone_paired: Option<bool>,
    pub unread_menus: usize,
    /// Agent versions in use that no live check has passed yet.
    pub unverified: Vec<(AgentKind, String)>,
}

/// Something `--fix` can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Install (or load) and start the background service.
    StartService,
    /// Restart styrd so it runs this styr's version.
    RestartService,
    /// Write the `~/.styrman/bin` launchers.
    InstallShims,
    /// Append Styrman's PATH line to the shell rc.
    AddPathLine(PathBuf),
    ClaudePlugin(Plugin),
    CodexHooks,
    CodexPeers,
    AgyPlugin,
    Cmux,
    Pair,
    LiveCheck(AgentKind),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Auto(Action),
    /// Ask (y/N) first; back up `backup` (when it exists) before changing it.
    Confirm {
        action: Action,
        question: String,
        backup: Option<PathBuf>,
    },
    /// Only the user can do this: what to do.
    User(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fix {
    /// The part this is about ("styrd", "Codex hooks", …).
    pub what: &'static str,
    pub kind: Kind,
}

impl Fix {
    pub fn fixable(&self) -> bool {
        !matches!(self.kind, Kind::User(_))
    }
}

/// `agy` for Antigravity, as `styr doctor --agent` takes it.
pub fn cli_name(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Antigravity => "agy",
        a => a.as_str(),
    }
}

/// `1.2.10` > `1.2.9`; anything unparsable compares as 0.
pub fn version_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let parts = |s: &str| -> Vec<u64> {
        s.split(|c: char| !c.is_ascii_digit())
            .take_while(|p| !p.is_empty())
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    parts(a).cmp(&parts(b))
}

/// The fixes for `d`, in the order to apply them (the service first: pairing and
/// live checks need it).
pub fn plan(d: &Diagnosis, home: &Path) -> Vec<Fix> {
    use Kind::*;
    let mut v = Vec::new();
    let mut push = |what, kind| v.push(Fix { what, kind });

    match (&d.daemon, d.service_loaded) {
        (Daemon::NotAnswering, Some(_)) | (Daemon::Running { .. }, Some(false)) => {
            push("background service", Auto(Action::StartService))
        }
        (Daemon::NotAnswering, None) => push(
            "styrd",
            User("start `styrd` (for example from a systemd user unit)".into()),
        ),
        (Daemon::Running { version }, _) => match version_cmp(version, &d.cli_version) {
            std::cmp::Ordering::Less if d.service_loaded == Some(true) => {
                push("styrd", Auto(Action::RestartService))
            }
            std::cmp::Ordering::Less => push(
                "styrd",
                User(format!(
                    "styrd is {version}, styr is {}: restart styrd",
                    d.cli_version
                )),
            ),
            std::cmp::Ordering::Greater => push(
                "styr",
                User(format!(
                    "this styr is {} but styrd is {version}: an older styr is first on PATH (`which -a styr`); update or remove it",
                    d.cli_version
                )),
            ),
            std::cmp::Ordering::Equal => {}
        },
    }
    if d.linger_off {
        push(
            "keeps running",
            User("run `loginctl enable-linger $USER` so styrd keeps running after logout".into()),
        );
    }

    if !d.claude_found {
        push(
            "Claude Code",
            User("install Claude Code, then run `styr doctor --fix` again".into()),
        );
    } else if d.claude_plugin != Plugin::Ok {
        let doing = match d.claude_plugin {
            Plugin::Disabled => "Enable",
            Plugin::Outdated => "Update",
            _ => "Install",
        };
        push(
            "Claude plugin",
            Confirm {
                action: Action::ClaudePlugin(d.claude_plugin),
                question: format!(
                    "{doing} Styrman's Claude Code plugin (hooks + /styr)? Claude records it in ~/.claude/settings.json."
                ),
                backup: Some(home.join(".claude/settings.json")),
            },
        );
    }

    if let Some(c) = d.codex {
        if !c.hooks_installed {
            push(
                "Codex hooks",
                Confirm {
                    action: Action::CodexHooks,
                    question:
                        "Add Styrman's hooks to ~/.codex/hooks.json? Your own hooks are kept."
                            .into(),
                    backup: Some(home.join(".codex/hooks.json")),
                },
            );
        }
        if !c.hooks_installed || !c.trusted {
            push(
                "Codex trust",
                User(
                    "start Codex and choose \"Trust all and continue\" for Styrman's hooks (Styrman never trusts them for you)".into(),
                ),
            );
        }
        if !c.peers_allowed {
            push(
                "Codex asks",
                Confirm {
                    action: Action::CodexPeers,
                    question: "Let Codex run `styr ask`, `styr peers`, `styr show` and `styr notes propose` outside its sandbox? Adds rules to ~/.codex/rules/default.rules.".into(),
                    backup: Some(home.join(".codex/rules/default.rules")),
                },
            );
        }
    }

    if d.agy_plugin_current == Some(false) {
        push(
            "agy plugin",
            Confirm {
                action: Action::AgyPlugin,
                question: "Install Styrman's agy plugin and /styr skill (`agy plugin install`)?"
                    .into(),
                backup: None,
            },
        );
    }

    if d.cmux_locked {
        push(
            "cmux",
            Confirm {
                action: Action::Cmux,
                question: "Let Styrman open cmux tabs for sessions you start from the phone? Switches cmux's socket to password mode (cmux.json is backed up first).".into(),
                backup: None,
            },
        );
    }

    match d.routing {
        Routing::Active => {}
        Routing::Missing => push("routing", Auto(Action::InstallShims)),
        Routing::NotInPath => {}
    }
    if d.routing != Routing::Active {
        match (&d.rc, d.rc_has_path_line) {
            (Some(_), true) if d.routing == Routing::NotInPath => push(
                "routing",
                User("~/.styrman/bin is in your shell config but not first on PATH: open a new terminal tab, or move Styrman's PATH line to the end of the file".into()),
            ),
            (Some(_), true) => {}
            (Some(rc), false) => push(
                "routing",
                Confirm {
                    action: Action::AddPathLine(rc.clone()),
                    question: format!(
                        "Put ~/.styrman/bin first on PATH by adding one line to {}?",
                        rc.display()
                    ),
                    backup: Some(rc.clone()),
                },
            ),
            (None, _) => push(
                "routing",
                User("add ~/.styrman/bin to the front of PATH in your shell config".into()),
            ),
        }
    }

    match d.tailscale {
        Tailscale::Ok | Tailscale::Unknown => {}
        Tailscale::NoMagicDns => push(
            "Tailscale",
            User("turn on MagicDNS in the Tailscale admin console".into()),
        ),
        Tailscale::Missing => push(
            "Tailscale",
            User(
                "install Tailscale here and on the phone, then sign in (`tailscale up`, or open the Tailscale app)".into(),
            ),
        ),
    }

    let daemon_up = matches!(d.daemon, Daemon::Running { .. });
    if daemon_up && d.phone_paired == Some(false) {
        push(
            "phone",
            Confirm {
                action: Action::Pair,
                question: "Show a pairing QR code for your phone now?".into(),
                backup: None,
            },
        );
    }
    if d.unread_menus > 0 {
        push(
            "unread menus",
            User(format!(
                "{} agent menu{} Styrman couldn't read: see `styr agents`",
                d.unread_menus,
                if d.unread_menus == 1 { "" } else { "s" }
            )),
        );
    }
    if daemon_up {
        for (agent, version) in d.unverified.iter().filter(|(a, _)| *a != AgentKind::Pty) {
            push(
                "agent version",
                Confirm {
                    action: Action::LiveCheck(*agent),
                    question: format!(
                        "Check {} {version} end to end now (`styr doctor --live --agent {}`, one small agent call)?",
                        cli_name(*agent),
                        cli_name(*agent)
                    ),
                    backup: None,
                },
            );
        }
    }
    v
}

/// The closing line of plain `styr doctor`, when something can be fixed.
pub fn summary(fixes: &[Fix]) -> Option<String> {
    match fixes.iter().filter(|f| f.fixable()).count() {
        0 => None,
        1 => Some("1 thing can be fixed: run `styr doctor --fix`".into()),
        n => Some(format!("{n} things can be fixed: run `styr doctor --fix`")),
    }
}

/// Where `path`'s backup goes: next to it, stamped.
pub fn backup_path(path: &Path, stamp: u64) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!("{name}.{stamp}.styrman-bak"))
}

/// Copy `path` aside before changing it. `None` when there was nothing to keep.
pub fn backup(path: &Path) -> anyhow::Result<Option<PathBuf>> {
    use std::os::unix::fs::PermissionsExt;
    if !path.is_file() {
        return Ok(None);
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let to = backup_path(path, stamp);
    std::fs::copy(path, &to)?;
    std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600))?;
    Ok(Some(to))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy() -> Diagnosis {
        Diagnosis {
            daemon: Daemon::Running {
                version: "1.2.0".into(),
            },
            cli_version: "1.2.0".into(),
            service_loaded: Some(true),
            claude_found: true,
            codex: Some(Codex {
                hooks_installed: true,
                trusted: true,
                peers_allowed: true,
            }),
            agy_plugin_current: Some(true),
            rc: Some("/h/.zshrc".into()),
            rc_has_path_line: true,
            phone_paired: Some(true),
            ..Default::default()
        }
    }

    fn plan_of(d: &Diagnosis) -> Vec<Fix> {
        plan(d, Path::new("/h"))
    }

    #[test]
    fn nothing_to_do_when_healthy() {
        assert!(plan_of(&healthy()).is_empty());
        assert_eq!(summary(&plan_of(&healthy())), None);
    }

    #[test]
    fn daemon_down_starts_the_service_and_skips_what_needs_it() {
        let d = Diagnosis {
            daemon: Daemon::NotAnswering,
            phone_paired: None,
            unverified: vec![(AgentKind::Codex, "0.174.0".into())],
            ..healthy()
        };
        let p = plan_of(&d);
        assert_eq!(p[0].kind, Kind::Auto(Action::StartService));
        assert_eq!(p.len(), 1, "no pairing or live check without styrd: {p:?}");
        // Without a service manager, only the user can start it.
        let d = Diagnosis {
            service_loaded: None,
            ..d
        };
        assert!(matches!(plan_of(&d)[0].kind, Kind::User(_)));
    }

    #[test]
    fn service_not_loaded_but_daemon_up_still_installs_it() {
        let d = Diagnosis {
            service_loaded: Some(false),
            ..healthy()
        };
        assert_eq!(plan_of(&d)[0].kind, Kind::Auto(Action::StartService));
    }

    #[test]
    fn older_styrd_restarts_newer_styrd_means_an_old_styr() {
        let old_daemon = Diagnosis {
            daemon: Daemon::Running {
                version: "1.1.9".into(),
            },
            ..healthy()
        };
        assert_eq!(
            plan_of(&old_daemon)[0].kind,
            Kind::Auto(Action::RestartService)
        );
        let old_cli = Diagnosis {
            daemon: Daemon::Running {
                version: "1.10.0".into(),
            },
            ..healthy()
        };
        let p = plan_of(&old_cli);
        assert!(matches!(&p[0].kind, Kind::User(s) if s.contains("which -a styr")));
        assert_eq!(summary(&p), None);
    }

    #[test]
    fn agent_config_changes_ask_and_back_up_first() {
        let d = Diagnosis {
            claude_plugin: Plugin::Missing,
            codex: Some(Codex {
                hooks_installed: false,
                trusted: false,
                peers_allowed: false,
            }),
            ..healthy()
        };
        let p = plan_of(&d);
        let backups: Vec<_> = p
            .iter()
            .filter_map(|f| match &f.kind {
                Kind::Confirm { backup, .. } => backup.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(
            backups,
            [
                PathBuf::from("/h/.claude/settings.json"),
                "/h/.codex/hooks.json".into(),
                "/h/.codex/rules/default.rules".into()
            ]
        );
        assert!(
            !p.iter().any(|f| matches!(f.kind, Kind::Auto(_))),
            "nothing of the agents' is changed without asking: {p:?}"
        );
        assert_eq!(
            summary(&p).as_deref(),
            Some("3 things can be fixed: run `styr doctor --fix`")
        );
    }

    #[test]
    fn codex_trust_is_always_left_to_the_user() {
        let d = Diagnosis {
            codex: Some(Codex {
                hooks_installed: true,
                trusted: false,
                peers_allowed: true,
            }),
            ..healthy()
        };
        let p = plan_of(&d);
        assert_eq!(p.len(), 1);
        assert!(matches!(&p[0].kind, Kind::User(s) if s.contains("Trust all")));
    }

    #[test]
    fn routing_writes_shims_itself_but_asks_before_the_shell_rc() {
        let d = Diagnosis {
            routing: Routing::Missing,
            rc_has_path_line: false,
            ..healthy()
        };
        let p = plan_of(&d);
        assert_eq!(p[0].kind, Kind::Auto(Action::InstallShims));
        assert!(matches!(
            &p[1].kind,
            Kind::Confirm { action: Action::AddPathLine(rc), backup: Some(b), .. }
                if rc == Path::new("/h/.zshrc") && b == rc
        ));
        // The line is there but a later PATH change wins: the user's to sort out.
        let d = Diagnosis {
            routing: Routing::NotInPath,
            ..healthy()
        };
        let p = plan_of(&d);
        assert_eq!(p.len(), 1);
        assert!(matches!(&p[0].kind, Kind::User(_)));
    }

    #[test]
    fn tailscale_unread_menus_and_missing_claude_are_the_users() {
        let d = Diagnosis {
            tailscale: Tailscale::Missing,
            unread_menus: 2,
            claude_found: false,
            claude_plugin: Plugin::Missing,
            ..healthy()
        };
        let p = plan_of(&d);
        assert_eq!(p.len(), 3);
        assert!(p.iter().all(|f| !f.fixable()));
        assert!(
            p.iter()
                .any(|f| matches!(&f.kind, Kind::User(s) if s.contains("styr agents")))
        );
    }

    #[test]
    fn unpaired_phone_and_unverified_agents_are_offered() {
        let d = Diagnosis {
            phone_paired: Some(false),
            unverified: vec![(AgentKind::Antigravity, "1.5.27".into())],
            ..healthy()
        };
        let p = plan_of(&d);
        assert!(matches!(
            &p[0].kind,
            Kind::Confirm {
                action: Action::Pair,
                ..
            }
        ));
        assert!(matches!(
            &p[1].kind,
            Kind::Confirm { action: Action::LiveCheck(AgentKind::Antigravity), question, .. }
                if question.contains("--agent agy")
        ));
    }

    #[test]
    fn versions_compare_numerically() {
        use std::cmp::Ordering::*;
        assert_eq!(version_cmp("1.2.10", "1.2.9"), Greater);
        assert_eq!(version_cmp("0.9.0", "0.9.0"), Equal);
        assert_eq!(version_cmp("0.9.0", "0.10.0"), Less);
    }

    #[test]
    fn backup_copies_next_to_the_file_in_a_temp_home() {
        let home = tempfile::tempdir().unwrap();
        let rc = home.path().join(".zshrc");
        assert_eq!(backup(&rc).unwrap(), None, "nothing to back up");
        std::fs::write(&rc, "export A=1\n").unwrap();
        let b = backup(&rc).unwrap().unwrap();
        assert_eq!(b.parent(), rc.parent());
        assert!(
            b.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".zshrc.")
        );
        assert_eq!(std::fs::read_to_string(b).unwrap(), "export A=1\n");
        assert_eq!(
            backup_path(Path::new("/h/.codex/hooks.json"), 7),
            Path::new("/h/.codex/hooks.json.7.styrman-bak")
        );
    }
}
