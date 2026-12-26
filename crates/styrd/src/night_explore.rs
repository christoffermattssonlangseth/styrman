//! Explore nights (docs/night-runs.md, "Explore mode"): a direction (or ideas from
//! the folder's list) and a budget; each attempt is an agent in its own worktree
//! and branch (an own-branch session, `session_branches.rs`), started by styrd.
//!
//! While the night runs, permission requests from its sessions are answered by
//! styrd from the plan's `unattended` rules (`decide`), never waiting for anyone;
//! every answer is logged. An attempt ends when its turn ends, its minutes or the
//! night's total run out, its agent nears its usage limit, or at `stop_at`; then
//! styrd commits what it left, runs the project's checks and the plan's `eval`,
//! and reads the agent's log (`.styrman/attempt.md`, kept out of the branch).
//!
//! When every attempt has ended, the morning notebook is written: leads ranked by
//! evidence, dead ends with reasons, what was refused. It is stored, saved as a
//! result package, pushed and put in the morning brief. Everything it says is
//! exploratory: a lead is worth confirming, never a win.

use super::super::jobs::End;
use super::super::worktrees::{branch_tip, commit_count, commit_left_over, git, on_branch};
use super::super::{AutomaticDecision, Daemon};
use super::plan::{INSIDE_WORKTREE, Plan, Unattended};
use super::{detail, file_safe, sha256_hex, stage};
use crate::push::Notification;
use crate::store::night_explore_store::{AttemptRecord, ExploreRow, UnattendedRow};
use crate::store::night_store::NightRow;
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use styr_core::branches::BranchAction;
use styr_core::event::{
    EventKind, OptionKind, PermissionDecision, PermissionDecisionKind, PermissionDecisionScope,
    PermissionOption, PermissionOutcome, ToolInfo, ToolKind, now_ms,
};
use styr_core::ids::{AgentKind, DeviceId, SessionId};
use styr_core::jobs::JobReview;
use styr_core::night::{
    ConfirmDraft, EvalNumber, LeadAction, LeadResult, NightAttempt, NightCheck, NightDeadEnd,
    NightDetail, NightKind, NightLead, NightNotebook, NightRefusal, NightStage, NightState,
};
use styr_core::results::{ResultInput, ResultVersion};

/// The device a night's prompts and answers come from.
pub(crate) const DEVICE: &str = "night";
/// The attempt log, in the attempt's worktree (read at the end, kept out of the branch).
pub(crate) const LOG_PATH: &str = ".styrman/attempt.md";
/// How often the runner looks at its attempts.
const POLL: Duration = Duration::from_secs(2);
/// How long the plan's `eval` may run.
const EVAL_TIMEOUT: Duration = Duration::from_secs(600);
/// How much of an attempt log goes into the notebook's Markdown.
const LOG_LINES: usize = 40;

/// Starts an attempt's agent in its own worktree: (agent, repo, base branch,
/// base commit, branch stem, prompt) → its session.
pub(crate) type AttemptLaunch = Arc<
    dyn Fn(&Arc<Daemon>, AgentKind, &Path, &str, &str, String, String) -> Result<SessionId>
        + Send
        + Sync,
>;

/// Tests: an agent's `--version` and `--help` text, without running it.
pub(crate) type AgentHelp = Arc<dyn Fn(AgentKind) -> Option<String> + Send + Sync>;

/// Tests: whether an agent is near its usage limit (and why).
pub(crate) type NearLimit = Arc<dyn Fn(AgentKind) -> Option<String> + Send + Sync>;
/// Tests: whether a session's agent is still there.
pub(crate) type Alive = Arc<dyn Fn(&SessionId) -> bool + Send + Sync>;

/// A session of a running explore night: whose it is and what it may do.
#[derive(Debug, Clone)]
pub(crate) struct NightSession {
    pub night: String,
    pub attempt: u32,
    pub agent: AgentKind,
    pub worktree: PathBuf,
    /// The night's folder (the user's repo): its Always allow rules apply.
    pub folder: PathBuf,
    pub rules: Unattended,
}

/// The daemon's part (a field of [`Daemon`]).
#[derive(Default)]
pub struct Explore {
    /// Sessions of running explore nights. Only these get unattended answers.
    sessions: Mutex<HashMap<SessionId, NightSession>>,
    /// Tests: start agents with this instead of a terminal.
    launcher: OnceLock<AttemptLaunch>,
    /// Tests: an agent near its limit, without reading the usage sources.
    near_limit: OnceLock<NearLimit>,
    /// Tests: whether an attempt's agent is still there.
    alive: OnceLock<Alive>,
    /// Tests: how often to look, and how long a picked-up agent has to show up.
    poll: OnceLock<Duration>,
    pickup_grace: OnceLock<Duration>,
    /// Tests: agents' help text.
    agent_help: OnceLock<AgentHelp>,
    /// Agents' help text, read at most every few minutes.
    help_cache: Mutex<HashMap<AgentKind, (std::time::Instant, Option<String>)>>,
}

impl Explore {
    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, NightSession>> {
        self.sessions.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn session(&self, s: &SessionId) -> Option<NightSession> {
        self.sessions().get(s).cloned()
    }

    #[cfg(test)]
    pub(crate) fn use_launcher(&self, l: AttemptLaunch) {
        let _ = self.launcher.set(l);
    }

    #[cfg(test)]
    pub(crate) fn use_near_limit(&self, f: NearLimit) {
        let _ = self.near_limit.set(f);
    }

    #[cfg(test)]
    pub(crate) fn use_alive(&self, f: Alive) {
        let _ = self.alive.set(f);
    }

    #[cfg(test)]
    pub(crate) fn use_agent_help(&self, f: AgentHelp) {
        let _ = self.agent_help.set(f);
    }

    /// `<agent> --version` and `--help`, as the user's login shell runs them
    /// (`STYRMAN_AGENT_HELP_DIR/<agent>.txt` instead, for tests of a whole daemon).
    pub(crate) fn help(&self, agent: AgentKind) -> Option<String> {
        if let Some(f) = self.agent_help.get() {
            return f(agent);
        }
        let name = crate::budget::agent_name(agent);
        if let Some(dir) = std::env::var_os("STYRMAN_AGENT_HELP_DIR") {
            return std::fs::read_to_string(Path::new(&dir).join(format!("{name}.txt"))).ok();
        }
        {
            let cache = self.help_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((at, text)) = cache.get(&agent)
                && at.elapsed() < Duration::from_secs(300)
            {
                return text.clone();
            }
        }
        // Not under the lock: a slow probe of one agent doesn't hold up the others.
        let mut cmd = std::process::Command::new(crate::launcher::login_shell());
        cmd.arg("-l")
            .arg("-c")
            .arg(format!("{name} --version; {name} --help"))
            .current_dir(std::env::temp_dir());
        let text = super::sandbox::run_bounded(cmd, Duration::from_secs(30))
            .ok()
            .map(|(_, out, err)| format!("{out}\n{err}"))
            .filter(|t| t.contains("--"));
        self.help_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(agent, (std::time::Instant::now(), text.clone()));
        text
    }

    #[cfg(test)]
    pub(crate) fn use_timing(&self, poll: Duration, grace: Duration) {
        let _ = self.poll.set(poll);
        let _ = self.pickup_grace.set(grace);
    }
}

// ------------------------------------------------------------------ pure parts

/// The first line of `text`, at most `max` characters, cut at a word.
pub(crate) fn one_line(text: &str, max: usize) -> String {
    let line = text.trim().lines().next().unwrap_or("").trim();
    if line.chars().count() <= max {
        return line.to_owned();
    }
    let cut: String = line.chars().take(max).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(a, _)| a);
    format!("{}…", cut.trim_end_matches([',', ';', ':', '.']))
}

/// An idea's title: its first line up to a colon.
pub(crate) fn idea_title(text: &str) -> String {
    let line = one_line(text, 200);
    let head = line.split_once(": ").map_or(line.as_str(), |(h, _)| h);
    one_line(head, 80)
}

/// The agent an idea names, as in "… (Codex, M)".
pub(crate) fn idea_agent(text: &str) -> Option<AgentKind> {
    let mut rest = text;
    let mut found = None;
    while let Some(open) = rest.find('(') {
        let inner = &rest[open + 1..];
        let end = inner.find(')').unwrap_or(inner.len());
        let first = inner[..end]
            .split([',', ' ', ';'])
            .find(|w| !w.is_empty())
            .unwrap_or("")
            .to_lowercase();
        match first.as_str() {
            "claude" => found = Some(AgentKind::Claude),
            "codex" => found = Some(AgentKind::Codex),
            "agy" | "antigravity" => found = Some(AgentKind::Antigravity),
            _ => {}
        }
        rest = &inner[end.min(inner.len())..];
    }
    found
}

pub(crate) fn agent_label(a: AgentKind) -> &'static str {
    match a {
        AgentKind::Claude => "Claude",
        AgentKind::Codex => "Codex",
        AgentKind::Antigravity => "agy",
        AgentKind::Pty => "The agent",
    }
}

/// The oldest Claude Code with the settings a night needs (`sandbox`).
const CLAUDE_MIN: (u32, u32, u32) = (2, 1, 0);

fn version_in(text: &str) -> Option<(u32, u32, u32)> {
    text.split(|c: char| c.is_whitespace() || c == '(' || c == 'v')
        .find_map(|w| {
            let mut it = w.split('.').map(|p| p.parse::<u32>().ok());
            Some((it.next()??, it.next()??, it.next()??))
        })
}

/// How a night starts `agent`, restricted with its own flags (never by editing
/// the user's config): the arguments to add, or why it can't be restricted.
/// `help`: its `--version` and `--help` output.
/// The choices `--permission-mode` lists in an agent's `--help`.
pub(crate) fn permission_modes(help: &str) -> Vec<String> {
    let Some(at) = help.find("--permission-mode") else {
        return vec![];
    };
    let rest = &help[at..];
    let Some(open) = rest.find("(choices:") else {
        return vec![];
    };
    let rest = &rest[open + "(choices:".len()..];
    let list = &rest[..rest.find(')').unwrap_or(rest.len())];
    list.split(',')
        .map(|c| c.trim().trim_matches('"').to_owned())
        .filter(|c| !c.is_empty() && !c.contains(char::is_whitespace))
        .collect()
}

/// How an agent can be started restricted, judged from its `--help`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Restriction {
    /// Claude Code: `--restricted`, its sandbox, and this permission mode.
    Claude {
        mode: String,
    },
    Codex,
}

impl Restriction {
    /// For the plan check's notes.
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Claude { mode } => format!(
                "--restricted (no user, project or local settings, no MCP servers), --permission-mode {mode}, its sandbox on (writes only in the worktree and its own git files, no network, no sockets)"
            ),
            Self::Codex => "--sandbox workspace-write (no network, no extra writable folders), --ask-for-approval on-request".into(),
        }
    }
}

pub(crate) fn restriction(
    agent: AgentKind,
    help: Option<&str>,
) -> std::result::Result<Restriction, String> {
    let name = agent_label(agent);
    match agent {
        AgentKind::Claude => {
            let help = help.ok_or("Claude Code's --help couldn't be read")?;
            for flag in [
                "--settings",
                "--permission-mode",
                "--restricted",
                "--tools",
                "--plugin-dir",
                "--strict-mcp-config",
            ] {
                if !help.contains(flag) {
                    return Err(format!("this Claude Code has no {flag}"));
                }
            }
            match version_in(help) {
                Some(v) if v >= CLAUDE_MIN => {}
                Some((a, b, c)) => {
                    return Err(format!(
                        "Claude Code {a}.{b}.{c} is too old for its sandbox; 2.1 or later"
                    ));
                }
                None => return Err("Claude Code's version couldn't be read".into()),
            }
            // The mode that asks before every edit and command ("default", now
            // "manual"); never acceptEdits, auto, dontAsk or bypass.
            let modes = permission_modes(help);
            let mode = ["default", "manual"]
                .into_iter()
                .find(|m| modes.iter().any(|c| c == m))
                .ok_or("this Claude Code has no mode that asks for every action")?;
            Ok(Restriction::Claude { mode: mode.into() })
        }
        AgentKind::Codex => {
            let help = help.ok_or("Codex's --help couldn't be read")?;
            if !(help.contains("--sandbox") && help.contains("workspace-write")) {
                return Err("this Codex has no --sandbox workspace-write".into());
            }
            if !(help.contains("--ask-for-approval") && help.contains("on-request")) {
                return Err("this Codex has no --ask-for-approval on-request".into());
            }
            Ok(Restriction::Codex)
        }
        AgentKind::Antigravity | AgentKind::Pty => Err(format!(
            "{name} can't be limited to its worktree with its own flags"
        )),
    }
}

/// An attempt's git files: its worktree, the worktree's own git folder, the
/// repository's shared one, and its branch.
#[derive(Debug, Clone)]
pub(crate) struct AttemptGit {
    pub tree: PathBuf,
    pub gitdir: PathBuf,
    pub common: PathBuf,
    pub branch: String,
    /// Where its commits' objects go (see `objects`).
    pub store: PathBuf,
}

impl AttemptGit {
    pub(crate) fn of(tree: &Path, store: &Path) -> Result<Self> {
        let tree = tree.canonicalize()?;
        let abs = |p: String| -> PathBuf {
            let p = PathBuf::from(p.trim());
            let p = if p.is_absolute() { p } else { tree.join(p) };
            p.canonicalize().unwrap_or(p)
        };
        let gitdir = abs(git(&tree, &["rev-parse", "--absolute-git-dir"])?);
        let common = abs(git(&tree, &["rev-parse", "--git-common-dir"])?);
        let branch = git(&tree, &["symbolic-ref", "--quiet", "--short", "HEAD"])?
            .trim()
            .to_owned();
        ensure!(
            gitdir != common,
            "the attempt isn't in a worktree of its own"
        );
        Ok(Self {
            tree,
            gitdir,
            common,
            branch,
            store: store.to_path_buf(),
        })
    }

    /// With the repository's own object store: a goal's helper by day, whose commits
    /// need no import. Still loose objects only (see `links`).
    pub(crate) fn with_shared_store(tree: &Path) -> Result<Self> {
        let store = common_dir(tree)?.join("objects");
        Self::of(tree, &store)
    }

    /// Where the attempt's own commits go: a store of its own in styrd's night
    /// folder (never the shared object store, never somewhere `git worktree
    /// prune` removes), loose objects only. While the attempt runs, styrd lists
    /// it in the repository's `objects/info/alternates`, so the repository sees
    /// every commit on the branch; when the attempt ends, styrd checks each
    /// object and adds it to the repository (`import_store`).
    pub(crate) fn objects(&self) -> PathBuf {
        self.store.clone()
    }

    /// The environment the agent (and so git in its commands) runs with.
    pub(crate) fn env(&self) -> Vec<(String, String)> {
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let shared = self.common.join("objects");
        let mut env = vec![];
        // git finds the repository's own store by itself; naming it would also send the
        // objects of any other repository a command makes (a test's) there.
        if self.store != shared {
            env.extend([
                ("GIT_OBJECT_DIRECTORY".into(), s(&self.objects())),
                ("GIT_ALTERNATE_OBJECT_DIRECTORIES".into(), s(&shared)),
            ]);
        }
        env.extend([
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            ("GIT_CONFIG_KEY_0".into(), "gc.auto".into()),
            ("GIT_CONFIG_VALUE_0".into(), "0".into()),
        ]);
        env
    }

    /// The files a commit on its branch writes outside the worktree.
    fn writable(&self) -> Vec<PathBuf> {
        let r = self.common.join("refs/heads").join(&self.branch);
        vec![
            self.gitdir.clone(),
            self.store.clone(),
            r.clone(),
            PathBuf::from(format!("{}.lock", r.display())),
            self.common.join("logs/refs/heads").join(&self.branch),
        ]
    }

    /// What Codex's `workspace-write` sandbox needs besides the worktree for a commit on
    /// the attempt's branch: its worktree's git folder, its own object store and the
    /// branch's ref, ref lock and reflog files (the files, never their folders, which
    /// other helpers' branches share). Off macOS a file that doesn't exist yet can't be
    /// named, so it is left out.
    pub(crate) fn codex_roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![self.gitdir.clone(), self.store.clone()];
        let r = self.common.join("refs/heads").join(&self.branch);
        let lock = PathBuf::from(format!("{}.lock", r.display()));
        let log = self.common.join("logs/refs/heads").join(&self.branch);
        for file in [r, lock, log] {
            if cfg!(target_os = "macos") || file.exists() {
                roots.push(file);
            }
        }
        roots
    }

    /// The files that tie the worktree to its repository: never written by it.
    fn links(&self) -> Vec<PathBuf> {
        vec![
            self.tree.join(".git"),
            self.gitdir.join("commondir"),
            self.gitdir.join("gitdir"),
            self.gitdir.join("config.worktree"),
            // Loose objects only: no packs (whose index could claim objects the
            // repository has), no alternates of its own.
            self.store.join("pack"),
            self.store.join("info"),
        ]
    }
}

/// Claude Code's tools at night: the usual ones, nothing that reaches an MCP server.
const CLAUDE_TOOLS: &str =
    "Bash,Edit,Write,MultiEdit,Read,Glob,Grep,NotebookEdit,TodoWrite,WebSearch,WebFetch,Task";

/// `command` started restricted (see `launch_args`), quoted for the shell.
pub(crate) fn restricted_command(
    command: &str,
    r: &Restriction,
    g: &AttemptGit,
    plugin: Option<&Path>,
    may_ask: bool,
) -> String {
    restricted_command_in(command, r, g, plugin, may_ask, &[])
}

/// `restricted_command` with more folders a Codex helper by day may write (its build
/// folders); `extra` is ignored for Claude and at night.
pub(crate) fn restricted_command_in(
    command: &str,
    r: &Restriction,
    g: &AttemptGit,
    plugin: Option<&Path>,
    may_ask: bool,
    extra: &[PathBuf],
) -> String {
    let (env, args) = launch_args_in(r, g, plugin, may_ask, extra);
    let q = super::shell_quote;
    let env: Vec<String> = env.iter().map(|(k, v)| format!("{k}={}", q(v))).collect();
    let args: Vec<String> = args.iter().map(|a| q(a)).collect();
    format!("{} {command} {}", env.join(" "), args.join(" "))
}

/// What starts an attempt's agent restricted: (environment, arguments).
/// `may_ask`: somebody is there to answer (a goal's helper by day), so Claude may ask
/// to run a command outside its sandbox; at night it can't.
#[cfg(test)]
pub(crate) fn launch_args(
    r: &Restriction,
    g: &AttemptGit,
    plugin: Option<&Path>,
    may_ask: bool,
) -> (Vec<(String, String)>, Vec<String>) {
    launch_args_in(r, g, plugin, may_ask, &[])
}

/// `launch_args`. By day (`may_ask`) Codex's sandbox can also write what a commit and a
/// build need: the attempt's git folders and `extra` (its build folders); a command that
/// needs more shows Codex's menu. At night Codex writes in its worktree only.
pub(crate) fn launch_args_in(
    r: &Restriction,
    g: &AttemptGit,
    plugin: Option<&Path>,
    may_ask: bool,
    extra: &[PathBuf],
) -> (Vec<(String, String)>, Vec<String>) {
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let args = match r {
        Restriction::Claude { mode } => {
            let settings = serde_json::json!({
                "sandbox": {
                    "enabled": true,
                    "failIfUnavailable": true,
                    "allowUnsandboxedCommands": may_ask,
                    "autoAllowBashIfSandboxed": false,
                    "allowAppleEvents": false,
                    "network": {
                        "allowedDomains": [],
                        "allowAllUnixSockets": false,
                        "allowLocalBinding": false
                    },
                    "filesystem": {
                        "allowWrite": g.writable().iter().map(|p| s(p)).collect::<Vec<_>>(),
                        "denyWrite": g.links().iter().map(|p| s(p)).collect::<Vec<_>>()
                    }
                }
            });
            let mut a: Vec<String> = vec![
                "--restricted".into(),
                "--strict-mcp-config".into(),
                "--tools".into(),
                CLAUDE_TOOLS.into(),
                "--permission-mode".into(),
                mode.clone(),
                "--settings".into(),
                settings.to_string(),
            ];
            if let Some(p) = plugin {
                a.extend(["--plugin-dir".into(), s(p)]);
            }
            a
        }
        Restriction::Codex => {
            let roots: Vec<PathBuf> = if may_ask {
                g.codex_roots().into_iter().chain(extra.iter().cloned()).collect()
            } else {
                vec![]
            };
            vec![
                "--sandbox".into(),
                "workspace-write".into(),
                "--ask-for-approval".into(),
                "on-request".into(),
                "-c".into(),
                "sandbox_workspace_write.network_access=false".into(),
                "-c".into(),
                format!("sandbox_workspace_write.writable_roots={}", toml_paths(&roots)),
            ]
        }
    };
    let mut env = g.env();
    if may_ask && matches!(r, Restriction::Codex) {
        // No network in the sandbox: cargo says so at once instead of timing out.
        env.push(("CARGO_NET_OFFLINE".into(), "true".into()));
    }
    (env, args)
}

/// Paths as a TOML array of strings, for a `-c key=[...]` option.
fn toml_paths(paths: &[PathBuf]) -> String {
    let items: Vec<String> = paths
        .iter()
        .map(|p| serde_json::Value::String(p.to_string_lossy().into_owned()).to_string())
        .collect();
    format!("[{}]", items.join(","))
}

/// Styrman's own Claude Code plugin (its hooks), for a night's `--restricted`
/// sessions, which don't load the user's plugins: written where styrd keeps
/// night files, fresh at every launch.
const NIGHT_PLUGIN: &[(&str, &str, bool)] = &[
    (
        ".claude-plugin/plugin.json",
        include_str!("../../../plugins/claude/styrman/.claude-plugin/plugin.json"),
        false,
    ),
    (
        "hooks/hooks.json",
        include_str!("../../../plugins/claude/styrman/hooks/hooks.json"),
        false,
    ),
    (
        "bin/styr-hook",
        include_str!("../../../plugins/claude/styrman/bin/styr-hook"),
        true,
    ),
    (
        "skills/show/SKILL.md",
        include_str!("../../../plugins/claude/styrman/skills/show/SKILL.md"),
        false,
    ),
];

pub(crate) fn write_night_plugin(dir: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let root = dir.join("styrman");
    for (rel, body, exec) in NIGHT_PLUGIN {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap_or(&root))?;
        std::fs::write(&p, body)?;
        std::fs::set_permissions(
            &p,
            std::fs::Permissions::from_mode(if *exec { 0o755 } else { 0o644 }),
        )?;
    }
    Ok(root)
}

/// The repository's shared git folder, as git says (a linked worktree's too).
pub(crate) fn common_dir(repo: &Path) -> Result<PathBuf> {
    let c = git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let c = PathBuf::from(c.trim());
    Ok(c.canonicalize().unwrap_or(c))
}

/// Before styrd runs git in an attempt's worktree: its `.git` link and its git
/// folder's links are still the ones git made (an agent that pointed them at a
/// repository of its own could have git run its code).
pub(crate) fn verify_night_tree(repo: &Path, tree: &Path) -> Result<()> {
    let link = tree.join(".git");
    let meta = std::fs::symlink_metadata(&link).context("the worktree's .git")?;
    ensure!(meta.file_type().is_file(), "its .git link was replaced");
    let text = std::fs::read_to_string(&link)?;
    let gitdir = PathBuf::from(
        text.trim()
            .strip_prefix("gitdir: ")
            .context("its .git link was changed")?,
    );
    let common = common_dir(repo)?;
    let gd = gitdir.canonicalize().context("its git folder is gone")?;
    ensure!(
        gd.parent() == Some(common.join("worktrees").as_path()),
        "its .git link points somewhere else"
    );
    let back = std::fs::read_to_string(gd.join("gitdir")).unwrap_or_default();
    ensure!(
        Path::new(back.trim()).canonicalize().ok() == link.canonicalize().ok(),
        "its git folder points somewhere else"
    );
    let commondir = std::fs::read_to_string(gd.join("commondir")).unwrap_or_default();
    ensure!(
        gd.join(commondir.trim()).canonicalize().ok() == Some(common.clone()),
        "its git folder's repository was changed"
    );
    ensure!(
        !gd.join("config.worktree").exists(),
        "its git folder has a config of its own"
    );
    Ok(())
}

/// One import of a store at a time (imports of different stores side by side:
/// objects they share are added without replacing, see `import_store`).
struct Importing(PathBuf);

static IMPORTING: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

impl Importing {
    fn of(store: &Path) -> Self {
        loop {
            {
                let mut v = IMPORTING.lock().unwrap_or_else(|p| p.into_inner());
                if !v.iter().any(|s| s == store) {
                    v.push(store.to_owned());
                    return Importing(store.to_owned());
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Importing {
    fn drop(&mut self) {
        IMPORTING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|s| s != &self.0);
    }
}

/// One change to repositories' alternates files at a time in styrd.
static ALTERNATES: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn alternates_lock() -> std::sync::MutexGuard<'static, ()> {
    ALTERNATES.lock().unwrap_or_else(|p| p.into_inner())
}

/// The repository's entry (`<common>/worktrees/<id>`) for the worktree at
/// `tree`: the one whose `gitdir` file names `tree/.git`.
pub(crate) fn worktree_entry(common: &Path, tree: &Path) -> Option<PathBuf> {
    let want = tree.join(".git");
    let want_c = want.canonicalize().ok();
    std::fs::read_dir(common.join("worktrees"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|e| {
            let Ok(text) = std::fs::read_to_string(e.join("gitdir")) else {
                return false;
            };
            let p = Path::new(text.trim());
            p == want || (want_c.is_some() && p.canonicalize().ok() == want_c)
        })
}

fn alternates_file(common: &Path) -> PathBuf {
    common.join("objects/info/alternates")
}

/// List `store` in the repository's alternates (other lines kept as they are).
pub(crate) fn add_alternate(common: &Path, store: &Path) -> Result<()> {
    let _one = alternates_lock();
    add_alternate_locked(common, store)
}

fn add_alternate_locked(common: &Path, store: &Path) -> Result<()> {
    let f = alternates_file(common);
    let text = std::fs::read_to_string(&f).unwrap_or_default();
    let line = store.to_string_lossy();
    if text.lines().any(|l| l.trim() == line) {
        return Ok(());
    }
    std::fs::create_dir_all(f.parent().unwrap_or(common))?;
    let mut text = text;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&line);
    text.push('\n');
    write_atomically(&f, &text)
}

/// Take `store` out of the repository's alternates (only that line).
pub(crate) fn remove_alternate(common: &Path, store: &Path) -> Result<()> {
    let _one = alternates_lock();
    remove_alternate_locked(common, store)
}

fn remove_alternate_locked(common: &Path, store: &Path) -> Result<()> {
    let f = alternates_file(common);
    let Ok(text) = std::fs::read_to_string(&f) else {
        return Ok(());
    };
    let line = store.to_string_lossy();
    if !text.lines().any(|l| l.trim() == line) {
        return Ok(());
    }
    let kept: Vec<&str> = text.lines().filter(|l| l.trim() != line).collect();
    if kept.iter().all(|l| l.trim().is_empty()) {
        std::fs::remove_file(&f)?;
        return Ok(());
    }
    write_atomically(&f, &format!("{}\n", kept.join("\n")))
}

fn write_atomically(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension(format!("styrman-{}", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Add an attempt's objects to the repository, checked by git: the store must
/// hold loose objects only; they're copied to a private staging folder (so
/// nothing changes them after the check), `git fsck --strict` re-hashes each
/// one and checks its format, and only objects the repository doesn't have yet
/// are added (never replacing one). Then the store leaves the alternates and is
/// deleted. Err: nothing added, the store and alternates as they were.
/// Build folders older than this go, whatever their night.
pub(crate) const BUILDS_KEPT: Duration = Duration::from_secs(3 * 24 * 3600);

/// How long an ended attempt's agent gets to be gone before its objects are
/// imported (an import while it still writes keeps the store for later).
const AGENT_GONE: Duration = Duration::from_secs(10);

#[cfg(test)]
thread_local! {
    /// Run once in `import_store` after its copy (a late commit, in tests).
    pub(crate) static AFTER_COPY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// What became of an attempt's store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Imported {
    /// Its objects are the repository's own; the store is gone.
    Done(usize),
    /// A commit came in while it was imported: the store stays (and stays in
    /// the alternates) for the next import.
    Kept,
}

/// Whether `refs/heads/<branch>` (if there is one) is readable in `repo`.
fn branch_readable(repo: &Path, branch: &str) -> bool {
    let r = format!("refs/heads/{branch}");
    git(repo, &["rev-parse", "--verify", "--quiet", &r]).is_err()
        || git(repo, &["rev-list", "--objects", "--quiet", &r]).is_ok()
}

pub(crate) fn import_store(
    common: &Path,
    store: &Path,
    staging_in: &Path,
    repo: &Path,
    branch: &str,
) -> Result<Imported> {
    use std::os::unix::fs::PermissionsExt;
    let _one = Importing::of(store);
    if std::fs::symlink_metadata(store).is_err() {
        remove_alternate(common, store)?;
        return Ok(Imported::Done(0));
    }
    // With the store still seen: a branch pointing at something that isn't
    // anywhere is the attempt's doing, not a late commit.
    ensure!(
        branch_readable(repo, branch),
        "its branch points at objects that don't exist"
    );
    let meta = std::fs::symlink_metadata(store)?;
    ensure!(meta.is_dir(), "its object store was replaced");
    std::fs::create_dir_all(staging_in)?;
    let staging = tempfile::Builder::new()
        .prefix("import-")
        .tempdir_in(staging_in)?;
    let objects = staging.path().join("objects");
    let mut found: Vec<(String, String)> = vec![];
    for d in std::fs::read_dir(store)?.flatten() {
        let name = d.file_name().to_string_lossy().into_owned();
        let m = std::fs::symlink_metadata(d.path())?;
        ensure!(
            m.is_dir() && hex(&name, 2),
            "its object store holds more than loose objects ({name})"
        );
        for f in std::fs::read_dir(d.path())?.flatten() {
            let fname = f.file_name().to_string_lossy().into_owned();
            let fm = std::fs::symlink_metadata(f.path())?;
            if fname.starts_with("tmp_obj_") && fm.is_file() {
                continue; // a write git didn't finish
            }
            ensure!(
                fm.is_file() && (hex(&fname, 38) || hex(&fname, 62)),
                "its object store holds something that isn't an object ({name}/{fname})"
            );
            let dir = objects.join(&name);
            std::fs::create_dir_all(&dir)?;
            std::fs::copy(f.path(), dir.join(&fname))?;
            found.push((name.clone(), fname));
        }
    }
    if !found.is_empty() {
        let check = staging.path().join("check.git");
        let out = std::process::Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&check)
            .env_remove("GIT_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .output()?;
        ensure!(
            out.status.success(),
            "git init: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&check)
            .args([
                "fsck",
                "--strict",
                "--no-full",
                "--no-dangling",
                "--no-progress",
            ])
            // Each object on its own: no other store needed (nor followed).
            .env("GIT_OBJECT_DIRECTORY", &objects)
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_DIR")
            .output()?;
        let err = String::from_utf8_lossy(&out.stderr);
        let bad = err.lines().find(|l| {
            ["mismatch", "corrupt", "bad object", "invalid", "broken"]
                .iter()
                .any(|w| l.contains(w))
        });
        ensure!(
            out.status.success() && bad.is_none(),
            "its objects didn't check out: {}",
            one_line(
                bad.or_else(|| err.lines().find(|l| l.contains("error")))
                    .unwrap_or(&err),
                160
            )
        );
        let into = common.join("objects");
        for (d, f) in &found {
            let dest_dir = into.join(d);
            let dest = dest_dir.join(f);
            if std::fs::symlink_metadata(&dest).is_ok() {
                continue;
            }
            std::fs::create_dir_all(&dest_dir)?;
            // A file of its own (another import may be adding the same object),
            // linked in only if nothing is there yet.
            let mut tmp = tempfile::Builder::new()
                .prefix("tmp_obj_styrman_")
                .tempfile_in(&dest_dir)?;
            std::io::copy(
                &mut std::fs::File::open(objects.join(d).join(f))?,
                tmp.as_file_mut(),
            )?;
            tmp.as_file().sync_all()?;
            std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o444))?;
            match tmp.persist_noclobber(&dest) {
                Ok(_) => {}
                Err(e) if dest.exists() => drop(e),
                Err(e) => return Err(e.error.into()),
            }
        }
    }
    #[cfg(test)]
    AFTER_COPY.with(|h| {
        if let Some(f) = h.borrow_mut().take() {
            f()
        }
    });
    // Out of the alternates, and out of the way: a git commit still writing to
    // it fails from here on instead of landing somewhere about to go.
    remove_alternate(common, store)?;
    let parked = store.with_extension("importing");
    let _ = std::fs::remove_dir_all(&parked);
    std::fs::rename(store, &parked)?;
    if !branch_readable(repo, branch) {
        // A commit landed after the copy: everything back as it was.
        std::fs::rename(&parked, store)?;
        add_alternate(common, store)?;
        return Ok(Imported::Kept);
    }
    let _ = std::fs::remove_dir_all(&parked);
    Ok(Imported::Done(found.len()))
}

/// What the attempt's agent is told.
#[allow(clippy::too_many_arguments)]
pub(crate) fn attempt_prompt(
    night: &str,
    title: &str,
    direction: &str,
    from_idea: bool,
    nth: u32,
    of: u32,
    base: &str,
    minutes: u32,
    rules: &Unattended,
    eval: Option<&str>,
) -> String {
    let mut p = direction.trim().to_owned();
    if from_idea {
        p = format!("An idea from this project's list, to try tonight:\n\n{p}");
    }
    let allowed = rules
        .allow
        .iter()
        .map(|a| {
            if a == INSIDE_WORKTREE {
                "edits inside your worktree".to_owned()
            } else {
                format!("`{a}`")
            }
        })
        .chain(
            rules
                .workspace_rules()
                .then(|| "the user's Always allow rules".to_owned()),
        )
        .collect::<Vec<_>>();
    let allowed = if allowed.is_empty() {
        "nothing".to_owned()
    } else {
        allowed.join(", ")
    };
    p.push_str(&format!(
        "\n\n---\nThis is an unattended exploratory night (\"{title}\", night {night}) that Styrman started; nobody is watching until morning.\n"
    ));
    if of > 1 {
        p.push_str(&format!(
            "- You're attempt {nth} of {of} at this; the others work in parallel, so take an angle of your own.\n"
        ));
    }
    p.push_str(&format!(
        "- You're in your own git worktree, on your own branch made from {base}. Work only in this folder. You were started restricted: your commands run in your own sandbox (writes only here and in temp, no network), and Styrman refuses any edit or command that reaches outside this folder.\n\
         - Try things. Commit each attempt on your branch: `git add <files>` then `git commit -m '<message>'` (a one-line message in single quotes), including ones that didn't work out if they're worth seeing. Pushing, amending, switching branches, stash, rebase, reset and git's -c/-C options are refused.\n\
         - Nobody can answer permission prompts: Styrman answers them from the night's plan. Allowed: {allowed}; also always `git add`, `git commit -m`, `git status/diff/log/show` and `styr show <file>`. Everything else is refused and logged; work around a refusal or note it.\n\
         - Commands may not name paths outside this folder (absolute paths elsewhere, `~`, `..` out of it); interpreters run scripts in this folder, never code given inline (`python -c`, `node -e`).\n\
         - Keep a short log in {LOG_PATH} (Styrman reads it for the morning notebook and keeps it out of the branch; don't commit it):\n\
         \x20 # <one line: what you tried>\n\
         \x20 Outcome: lead | dead end\n\
         \x20 Why: <one line: why it's worth confirming, or why it's a dead end>\n\
         \x20 ## Tried / ## What happened / ## Evidence (commands, numbers, files)\n\
         - Show figures, plots or tables you make with `styr show <file>` (a file in this folder), so they're kept as result packages.\n\
         - You have about {minutes} minutes.\n"
    ));
    if let Some(e) = eval {
        p.push_str(&format!(
            "- At the end Styrman runs `{e}` in your worktree, sandboxed; its numbers are exploratory. If you change the files it names, it runs with the base's copies of them.\n"
        ));
    }
    p.push_str(
        "- This is exploration: say what you saw, with evidence. Never claim a win or that something is better; a lead is something worth confirming.\n\
         - End with a short summary.",
    );
    p
}

/// What an attempt log says about itself.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct LogSummary {
    pub title: Option<String>,
    /// Some(true): a lead; Some(false): a dead end.
    pub lead: Option<bool>,
    pub why: Option<String>,
}

pub(crate) fn parse_log(md: &str) -> LogSummary {
    let mut s = LogSummary::default();
    for line in md.lines().map(str::trim) {
        if s.title.is_none()
            && let Some(t) = line.strip_prefix("# ")
        {
            let t = t.trim();
            if !t.is_empty() {
                s.title = Some(one_line(t, 100));
            }
            continue;
        }
        let lower = line.trim_start_matches(['-', '*', ' ']).to_lowercase();
        let lower = lower.replace("**", "");
        if s.lead.is_none()
            && let Some(v) = lower.strip_prefix("outcome:")
        {
            let v = v.trim().replace(['_', '-'], " ");
            if v.starts_with("lead") {
                s.lead = Some(true);
            } else if v.starts_with("dead end") || v.starts_with("deadend") {
                s.lead = Some(false);
            }
        } else if s.why.is_none() && lower.starts_with("why:") {
            let raw = line.trim_start_matches(['-', '*', ' ']).replace("**", "");
            let why = raw[4..].trim();
            if !why.is_empty() {
                s.why = Some(one_line(why, 200));
            }
        }
    }
    s
}

/// The numbers an `eval` command printed: a JSON object (the whole output or its
/// last such line), else `name: 1.5` / `name=1.5` lines.
pub(crate) fn parse_eval(out: &str) -> BTreeMap<String, f64> {
    fn numbers(v: &serde_json::Value) -> Option<BTreeMap<String, f64>> {
        let o = v.as_object()?;
        let m: BTreeMap<String, f64> = o
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), v.as_f64().filter(|f| f.is_finite())?)))
            .filter(|(k, _)| k.len() <= 40)
            .take(20)
            .collect();
        (!m.is_empty()).then_some(m)
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(out.trim())
        && let Some(m) = numbers(&v)
    {
        return m;
    }
    for line in out.lines().rev() {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim())
            && let Some(m) = numbers(&v)
        {
            return m;
        }
    }
    let mut m = BTreeMap::new();
    for line in out.lines() {
        let Some((k, v)) = line.split_once([':', '=']) else {
            continue;
        };
        let k = k.trim();
        if k.is_empty()
            || k.len() > 40
            || !k
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ' '))
        {
            continue;
        }
        if let Ok(f) = v.trim().trim_end_matches('%').parse::<f64>()
            && f.is_finite()
            && m.len() < 20
        {
            m.insert(k.to_owned(), f);
        }
    }
    m
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NightRule {
    Guard,
    Plan,
    Approval,
}

/// How the night answers a request from one of its sessions.
/// `workspace`: what the rules say: Some(false) a workspace deny rule (always
/// taken into account), Some(true) an Always allow rule (only with
/// `also: workspace_rules`).
pub(crate) fn decide(
    rules: &Unattended,
    tool: &ToolInfo,
    worktree: &Path,
    workspace: Option<bool>,
) -> (bool, String, NightRule) {
    use NightRule::{Approval, Guard, Plan};
    use super::guard;
    use crate::daemon::learn::{risky_command, tool_paths};
    let inside_ok = rules.allow.iter().any(|a| a == INSIDE_WORKTREE);
    if tool.name == crate::terminals::TRUST_FOLDER {
        return if inside_ok {
            (true, "it's the attempt's own worktree".into(), Plan)
        } else {
            (
                false,
                "trusting the folder isn't in the night's allow list".into(),
                Plan,
            )
        };
    }
    if workspace == Some(false) {
        return (false, "a workspace rule denies it".into(), Approval);
    }
    if tool.kind == ToolKind::Other {
        return (
            false,
            "a request Styrman can't read is refused at night".into(),
            Guard,
        );
    }
    // Where it runs (Codex says, as `cwd`/`workdir`): the worktree or below.
    let mut base = worktree.to_path_buf();
    for k in ["cwd", "workdir", "working_directory", "dir"] {
        if let Some(d) = tool.input.get(k).and_then(|v| v.as_str()) {
            let d = worktree.join(d);
            if !crate::daemon::learn::really_inside(worktree, &d) {
                return (
                    false,
                    format!("it runs in {}, outside the attempt's worktree", d.display()),
                    Guard,
                );
            }
            base = d;
        }
    }
    let worktree_base = base.clone();
    let all_inside = |paths: &[PathBuf]| {
        paths
            .iter()
            .all(|p| crate::daemon::learn::really_inside(worktree, &worktree_base.join(p)))
    };
    let mut paths = tool_paths(tool);
    // Codex's patches: every file they name (moves too); headers not understood
    // here make the whole patch unreadable.
    if matches!(tool.name.as_str(), "apply_patch" | "ApplyPatch") {
        let text = ["patch", "input", "command"]
            .iter()
            .find_map(|k| tool.input.get(*k).and_then(|v| v.as_str()))
            .or(tool.input.as_str())
            .unwrap_or("");
        let parsed = styr_adapter_codex::patch_paths(text);
        if !parsed.unknown_headers.is_empty() {
            return (
                false,
                format!(
                    "a patch with a header Styrman doesn't read ({}) is refused at night",
                    one_line(&parsed.unknown_headers[0], 60)
                ),
                Guard,
            );
        }
        if let Some(p) = paths.as_mut() {
            p.extend(parsed.paths.iter().map(PathBuf::from));
        }
    }
    let writes = matches!(
        tool.kind,
        ToolKind::Edit | ToolKind::Delete | ToolKind::Move
    );
    if writes {
        match &paths {
            Some(p)
                if p.iter()
                    .any(|p| p.components().any(|c| c == std::path::Component::ParentDir)) =>
            {
                return (
                    false,
                    "writes outside the attempt's own worktree are always refused (`..`)".into(),
                    Guard,
                );
            }
            Some(p)
                if p.iter()
                    .any(|p| guard::through_symlink(worktree, &base.join(p))) =>
            {
                return (
                    false,
                    "a write through a symlink is refused at night".into(),
                    Guard,
                );
            }
            Some(p) if !p.is_empty() && all_inside(p) => {}
            Some(p) if p.is_empty() => {
                return (
                    false,
                    "a write that names no file is refused at night".into(),
                    Guard,
                );
            }
            _ => {
                return (
                    false,
                    "writes outside the attempt's own worktree are always refused".into(),
                    Guard,
                );
            }
        }
    }
    let command = (tool.kind == ToolKind::Execute)
        .then(|| crate::policy::extract_command(tool))
        .flatten();
    if tool.kind == ToolKind::Execute && command.is_none() {
        return (false, "a command it can't read".into(), Guard);
    }
    if let Some(c) = command {
        if risky_command(&guard::mask_single_quoted(c)) {
            return (
                false,
                "it could push, delete, switch branches or run anything; never at night".into(),
                Guard,
            );
        }
        if let Some(why) = guard::command_problem(c, &base) {
            return (false, why, Guard);
        }
        if let Some(b) = guard::builtin(c) {
            return (true, format!("a night's built-in ({b})"), Guard);
        }
    }
    for a in &rules.allow {
        let a = a.trim();
        if a == INSIDE_WORKTREE {
            let ok = match tool.kind {
                ToolKind::Edit | ToolKind::Delete | ToolKind::Move => true,
                ToolKind::Read => paths
                    .as_ref()
                    .is_some_and(|p| !p.is_empty() && all_inside(p)),
                ToolKind::Search => paths.as_ref().is_some_and(|p| all_inside(p)),
                _ => false,
            };
            if ok {
                return (true, "inside its worktree".into(), Plan);
            }
        } else if let Some(c) = command {
            let path_prefix = a.ends_with('/')
                && !crate::policy::has_shell_chaining(c)
                && !c.contains(['$', '\\', '(', ')', '#', '`', '|'])
                && crate::policy::normalize_prefix(c).is_some_and(|n| n.starts_with(a));
            if path_prefix || crate::policy::permission_allowed(&[a.to_owned()], tool) {
                return (true, format!("the plan allows `{a}`"), Plan);
            }
        } else if tool.name == a {
            return (true, format!("the plan allows {a}"), Plan);
        }
    }
    if workspace == Some(true) {
        return (true, "an Always allow rule".into(), Approval);
    }
    (false, "not in the night's allow list".into(), Plan)
}

/// What a request asked for, one line ("git push", "Edit /etc/hosts").
pub(crate) fn action_text(tool: &ToolInfo) -> String {
    if let Some(c) = crate::policy::extract_command(tool) {
        return one_line(c, 160);
    }
    if tool.name == crate::terminals::TRUST_FOLDER {
        return "trust the folder".into();
    }
    let t = if tool.title.trim().is_empty() {
        &tool.name
    } else {
        &tool.title
    };
    one_line(t, 160)
}

fn outcome_for(options: &[PermissionOption], allow: bool) -> PermissionOutcome {
    if allow {
        return crate::daemon::learn::allow_once(options).unwrap_or(PermissionOutcome::Selected {
            option: "allow_once".into(),
            kind: OptionKind::AllowOnce,
        });
    }
    let available = || {
        options
            .iter()
            .filter(|o| !crate::terminals::is_fallback_key(&o.id))
    };
    let opt = available()
        .find(|o| o.kind == OptionKind::RejectOnce)
        .or_else(|| available().find(|o| o.kind == OptionKind::RejectAlways));
    PermissionOutcome::Selected {
        option: opt.map(|o| o.id.clone()).unwrap_or_else(|| "deny".into()),
        kind: opt.map(|o| o.kind).unwrap_or(OptionKind::RejectOnce),
    }
}

/// An attempt's verdict for the notebook: (lead, why).
pub(crate) fn classify(a: &AttemptRecord) -> (bool, String) {
    let note = a.a.note.clone();
    if matches!(a.a.state.as_str(), "skipped" | "failed") {
        return (
            false,
            note.unwrap_or_else(|| {
                if a.a.state == "failed" && a.ladder_retry.is_some() {
                    "ladder retry failed".into()
                } else {
                    format!("it {}", a.a.state)
                }
            }),
        );
    }
    if a.left_branch {
        return (
            false,
            note.unwrap_or_else(|| "its branch was set aside".into()),
        );
    }
    let log = a.log.as_deref().map(parse_log).unwrap_or_default();
    match log.lead {
        Some(true) if a.commits == 0 => (false, note.unwrap_or_else(|| "nothing committed".into())),
        Some(true) => (
            true,
            log.why
                .unwrap_or_else(|| "the agent marked it a lead".into()),
        ),
        Some(false) => (
            false,
            log.why
                .or(note)
                .unwrap_or_else(|| "the agent marked it a dead end".into()),
        ),
        None if a.commits > 0 => (
            true,
            format!(
                "no attempt log; judged by its {} commit{} only",
                a.commits,
                if a.commits == 1 { "" } else { "s" }
            ),
        ),
        None => (
            false,
            match note {
                Some(n) => format!("nothing committed and no attempt log ({n})"),
                None => "nothing committed and no attempt log".into(),
            },
        ),
    }
}

/// How much evidence a lead has: the agent's own call, figures, checks, numbers,
/// commits and a log.
pub(crate) fn evidence_score(a: &AttemptRecord) -> i32 {
    let log = a.log.as_deref().map(parse_log).unwrap_or_default();
    let mut s = 0;
    if log.lead == Some(true) {
        s += 3;
    }
    s += 2 * a.result_ids.len().min(3) as i32;
    s += match a.checks_state.as_deref() {
        Some("passed") => 2,
        Some("failed" | "timed_out" | "error") => -2,
        _ => 0,
    };
    if !a.eval.is_empty() {
        s += 1;
    }
    if a.commits > 0 {
        s += 1;
    }
    if a.log.is_some() {
        s += 1;
    }
    s
}

fn fmt_num(x: f64) -> String {
    if x == x.trunc() && x.abs() < 1e9 {
        format!("{x:.0}")
    } else if x.abs() >= 100.0 {
        format!("{x:.1}")
    } else {
        format!("{x:.3}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }
}

fn eval_numbers(a: &AttemptRecord, base: &BTreeMap<String, f64>) -> Vec<EvalNumber> {
    a.eval
        .iter()
        .map(|(k, v)| EvalNumber {
            name: k.clone(),
            value: *v,
            base: base.get(k).copied(),
        })
        .collect()
}

fn eval_words(nums: &[EvalNumber]) -> Option<String> {
    (!nums.is_empty()).then(|| {
        let parts: Vec<String> = nums
            .iter()
            .map(|n| match n.base {
                Some(b) => format!("{} {} (base {})", n.name, fmt_num(n.value), fmt_num(b)),
                None => format!("{} {}", n.name, fmt_num(n.value)),
            })
            .collect();
        format!("{}, exploratory", parts.join(", "))
    })
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The morning notebook from the attempts and what was refused.
pub(crate) fn build_notebook(
    name: &str,
    attempts: &[AttemptRecord],
    base_eval: &BTreeMap<String, f64>,
    answers: &[UnattendedRow],
) -> NightNotebook {
    let mut leads: Vec<(i32, NightLead)> = vec![];
    let mut dead_ends = vec![];
    for a in attempts {
        let (lead, why) = classify(a);
        let log = a.log.as_deref().map(parse_log).unwrap_or_default();
        let title = log.title.clone().unwrap_or_else(|| a.a.title.clone());
        if lead {
            let eval = eval_numbers(a, base_eval);
            let mut ev = vec![];
            if a.commits > 0 {
                ev.push(plural(a.commits as usize, "commit", "commits"));
            }
            if let Some(c) = &a.checks_state {
                ev.push(format!("checks {}", c.replace('_', " ")));
            }
            if !a.result_ids.is_empty() {
                ev.push(plural(a.result_ids.len(), "figure", "figures"));
            }
            if let Some(e) = eval_words(&eval) {
                ev.push(e);
            }
            if let Some(c) = &a.eval_changed {
                ev.push(format!(
                    "it changed the evaluation ({c}); measured with the base's copy"
                ));
            }
            let evidence = if ev.is_empty() {
                why.clone()
            } else {
                format!("{}. {why}", ev.join(" · "))
            };
            leads.push((
                evidence_score(a),
                NightLead {
                    title,
                    evidence,
                    result_ids: a.result_ids.clone(),
                    branch: a.a.branch.clone(),
                    attempt: a.a.index,
                    agent: Some(a.a.agent),
                    session: a.a.session.clone(),
                    commits: a.commits,
                    checks_state: a.checks_state.clone(),
                    checks: a.checks.clone(),
                    eval,
                    log: a.log.clone(),
                    idea_id: a.a.idea_id.clone(),
                    review: a.review.clone(),
                },
            ));
        } else {
            dead_ends.push(NightDeadEnd {
                title,
                why,
                attempt: a.a.index,
                agent: Some(a.a.agent),
                branch: a.a.branch.clone(),
                log: a.log.clone(),
                idea_id: a.a.idea_id.clone(),
                review: a.review.clone(),
            });
        }
    }
    leads.sort_by(|(sa, la), (sb, lb)| sb.cmp(sa).then(la.attempt.cmp(&lb.attempt)));
    let agent_of = |i: Option<u32>| {
        i.and_then(|i| attempts.iter().find(|a| a.a.index == i))
            .map(|a| a.a.agent)
    };
    let refused: Vec<NightRefusal> = answers
        .iter()
        .filter(|u| !u.allowed)
        .map(|u| NightRefusal {
            at_ms: u.at_ms,
            attempt: u.attempt,
            agent: u.agent.or_else(|| agent_of(u.attempt)),
            action: u.action.clone(),
            why: u.why.clone(),
        })
        .collect();
    let mut headline = format!(
        "Night {name}: {}, {}",
        plural(leads.len(), "lead", "leads"),
        plural(dead_ends.len(), "dead end", "dead ends")
    );
    if !refused.is_empty() {
        headline.push_str(&format!(
            ", {} refused",
            plural(refused.len(), "action", "actions")
        ));
    }
    NightNotebook {
        leads: leads.into_iter().map(|(_, l)| l).collect(),
        dead_ends,
        allowed: answers.iter().filter(|u| u.allowed).count() as u32,
        refused,
        headline,
    }
}

fn clock(ms: i64) -> String {
    let secs = (ms / 1000) as libc::time_t;
    // SAFETY: localtime_r only reads and writes the structs passed in.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

/// "9 Dec".
pub(crate) fn day(ms: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = (ms / 1000) as libc::time_t;
    // SAFETY: as above.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        format!("{} {}", tm.tm_mday, MONTHS[tm.tm_mon.clamp(0, 11) as usize])
    }
}

/// The notebook as Markdown (its result package).
pub(crate) fn notebook_markdown(
    n: &NightRow,
    plan: &Plan,
    nb: &NightNotebook,
    attempts: &[AttemptRecord],
    result_names: &HashMap<String, String>,
    stopped: bool,
) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    let _ = writeln!(s, "# {}: exploratory notebook\n", n.title);
    let _ = writeln!(s, "**{}.**\n", nb.headline);
    let _ = writeln!(
        s,
        "Everything here is exploratory: a lead is worth confirming, not a result. Nothing in this notebook says one thing is better than another; a confirm night can (\"Confirm tonight\").\n"
    );
    if let Some(d) = plan.direction.as_deref().filter(|d| !d.trim().is_empty()) {
        let _ = writeln!(s, "Direction: {}\n", d.trim());
    }
    if let Some(a) = attempts.first() {
        let _ = writeln!(
            s,
            "Base: {} at {} · {} · plan sha256 {}\n",
            a.base,
            &a.base_commit[..a.base_commit.len().min(8)],
            plural(attempts.len(), "attempt", "attempts"),
            &n.plan_sha256[..n.plan_sha256.len().min(12)]
        );
    }
    if stopped && let Some(e) = &n.error {
        let _ = writeln!(s, "{e}\n");
    }
    let _ = writeln!(
        s,
        "Agents ran restricted (Claude Code in its sandbox, asking for every action; Codex in its workspace-write sandbox); every request was answered by the plan's rules. The checks and `eval` ran {}.\n",
        super::sandbox::Confinement::here().describe()
    );
    let _ = writeln!(s, "## Leads\n");
    if nb.leads.is_empty() {
        let _ = writeln!(s, "None tonight.\n");
    }
    for (k, l) in nb.leads.iter().enumerate() {
        let _ = writeln!(s, "### {}. {}\n", k + 1, l.title);
        let mut facts = vec![];
        if let Some(a) = l.agent {
            facts.push(agent_label(a).to_owned());
        }
        if let Some(b) = &l.branch {
            facts.push(format!("branch `{b}`"));
        }
        facts.push(plural(l.commits as usize, "commit", "commits"));
        if let Some(c) = &l.checks {
            facts.push(format!("checks: {c}"));
        }
        let _ = writeln!(s, "{}\n", facts.join(" · "));
        let _ = writeln!(s, "Evidence: {}\n", l.evidence);
        if let Some(e) = eval_words(&l.eval) {
            let _ = writeln!(s, "Eval (exploratory): {e}\n");
        }
        for r in &l.result_ids {
            let name = result_names.get(r).map_or("figure", String::as_str);
            let _ = writeln!(s, "- Figure: {name} (result {r})");
        }
        if !l.result_ids.is_empty() {
            s.push('\n');
        }
        if let Some(log) = &l.log {
            let lines: Vec<&str> = log.lines().collect();
            for line in lines.iter().take(LOG_LINES) {
                let _ = writeln!(s, "> {line}");
            }
            if lines.len() > LOG_LINES {
                let _ = writeln!(s, "> …");
            }
            s.push('\n');
        }
    }
    let _ = writeln!(s, "## Dead ends\n");
    if nb.dead_ends.is_empty() {
        let _ = writeln!(s, "None.\n");
    }
    for d in &nb.dead_ends {
        let who = d.agent.map(agent_label).unwrap_or("");
        let _ = writeln!(s, "- **{}** ({who}): {}", d.title, d.why);
    }
    if !nb.dead_ends.is_empty() {
        s.push('\n');
    }
    let _ = writeln!(s, "## Refused while nobody was there\n");
    if nb.refused.is_empty() {
        let _ = writeln!(s, "Nothing was refused.");
    }
    for r in &nb.refused {
        let who = match (r.attempt, r.agent) {
            (Some(i), Some(a)) => format!("attempt {} ({})", i + 1, agent_label(a)),
            (Some(i), None) => format!("attempt {}", i + 1),
            _ => "an attempt".into(),
        };
        let _ = writeln!(
            s,
            "- {} {who}: refused `{}`: {}",
            clock(r.at_ms),
            r.action,
            r.why
        );
    }
    let _ = writeln!(
        s,
        "\n{} allowed by the plan's rules.",
        plural(nb.allowed as usize, "request was", "requests were")
    );
    s
}

/// A YAML string (JSON's double-quoted form is valid YAML).
fn yaml_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// A draft confirm plan with the lead's branch as a variant against the base.
pub(crate) fn confirm_plan(
    night: &str,
    lead_no: usize,
    lead: &NightLead,
    base: &str,
    eval: Option<&str>,
) -> String {
    let branch = lead.branch.as_deref().unwrap_or("");
    let explore_eval = eval
        .map(|e| {
            format!(
                "  # The explore night measured with `{}` (exploratory numbers). A confirm\n  # night needs a command that writes one JSON line per task to {{out}}.\n",
                e.replace('\n', " ")
            )
        })
        .unwrap_or_default();
    format!(
        r#"# Draft confirm plan from explore night "{night_c}", lead {lead_no}: {title}
# Not locked or started. Fill in the evaluation and metrics, then
# `styr night check <this plan's name>`. Only a confirm night says whether it's better.
kind: confirm
title: {title_q}
goal: {goal}
baseline: {base_q}
variants:
  - name: lead
    ref: {branch_q}
evaluation:
{explore_eval}  command: python eval/run.py --tasks {{tasks}} --out {{out}} --seed {{seed}}
  tasks: eval/tasks.jsonl
  holdout: {{ fraction: 0.3, seed: 7 }}
  repeats: 3
  seeds: [1, 2, 3]
  protected: [eval/]
  timeout_per_task: 300s
metrics:
  primary: {{ name: score, better: higher }}
alpha: 0.05
budget:
  stop_at: "07:30"
"#,
        title = one_line(&lead.title, 100),
        night_c = one_line(night, 60),
        base_q = yaml_str(base),
        branch_q = yaml_str(branch),
        title_q = yaml_str(&format!("Confirm: {}", one_line(&lead.title, 90))),
        goal = yaml_str(&format!(
            "Measure whether \"{}\" holds up against {base}.",
            one_line(&lead.title, 90)
        )),
    )
}

/// The night's own untracked files in its folder (repo-relative): its plan, its
/// Confirm drafts and notebook. An apply doesn't count them as uncommitted work.
pub(crate) fn night_files(folder: &Path, name: &str) -> Vec<String> {
    let dir = folder.join(".styrman/nights");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return vec![];
    };
    let mut out: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|f| {
            f == &format!("{name}.yaml")
                || f == &format!("{name}.yml")
                || f == &format!("{name}.notebook.md")
                || (f.starts_with(&format!("{name}-lead-")) && f.ends_with(".yaml"))
        })
        .map(|f| format!(".styrman/nights/{f}"))
        .collect();
    out.sort();
    out
}

/// The attempt log, read without following a link and at most 64 KiB: None when
/// it isn't a plain file inside the worktree.
pub(crate) fn read_log(tree: &Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let path = tree.join(LOG_PATH);
    if !crate::daemon::learn::inside(tree, &path) {
        return None;
    }
    if !std::fs::symlink_metadata(&path).ok()?.file_type().is_file() {
        return None;
    }
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .ok()?;
    let mut buf = Vec::new();
    f.take(64 * 1024).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).chars().take(20_000).collect())
}

/// The files an `eval` command names (relative paths that exist at `commit`):
/// what an attempt mustn't change for its numbers to mean anything.
pub(crate) fn eval_paths(repo: &Path, commit: &str, command: &str) -> Vec<String> {
    let Some(ws) = super::guard::words(command) else {
        return vec![];
    };
    let mut out = vec![];
    for w in ws {
        let w = w.trim_start_matches("./").trim_end_matches('/');
        if w.is_empty()
            || w.starts_with(['-', '/', '~', '{'])
            || w.contains("..")
            || w.contains(['{', '}', '='])
        {
            continue;
        }
        if git(repo, &["cat-file", "-e", &format!("{commit}:{w}")]).is_ok() {
            // The script's whole folder (its helpers, data, expected answers),
            // unless it sits at the top of the repository.
            if let Some(dir) = Path::new(w).parent().filter(|d| !d.as_os_str().is_empty()) {
                let dir = dir.to_string_lossy().into_owned();
                if !out.contains(&dir) {
                    out.push(dir);
                }
            }
            if !out.contains(&w.to_owned()) {
                out.push(w.to_owned());
            }
        }
    }
    // A file inside a protected folder is covered by the folder.
    let dirs: Vec<String> = out.clone();
    out.retain(|p| {
        !dirs
            .iter()
            .any(|d| p != d && p.starts_with(&format!("{d}/")))
    });
    out
}

/// The plan's `eval` in `dir`: its numbers, or why there are none.
pub(crate) fn run_eval(
    dir: &Path,
    command: &str,
    target: Option<&Path>,
) -> std::result::Result<BTreeMap<String, f64>, String> {
    let jail = super::sandbox::Jail::with_target(dir, target).map_err(|e| format!("{e:#}"))?;
    // The output file lives in the run's temp folder, which the jail may write.
    let out_path = jail.tmp_path().join("eval-out.txt");
    let cmd = command.replace("{out}", &super::shell_quote(&out_path.to_string_lossy()));
    match super::sandbox::run_shell(&jail, &cmd, EVAL_TIMEOUT) {
        Err(e) => Err(format!("{e:#}")),
        Ok((ok, stdout, stderr)) => {
            let text = if command.contains("{out}") {
                std::fs::read_to_string(&out_path).unwrap_or_default()
            } else {
                stdout
            };
            let m = parse_eval(&text);
            if !ok {
                let tail: String = stderr
                    .lines()
                    .rev()
                    .take(3)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join(" / ");
                return Err(format!("the eval command failed: {}", one_line(&tail, 200)));
            }
            if m.is_empty() {
                return Err("the eval command printed no numbers".into());
            }
            Ok(m)
        }
    }
}

// ------------------------------------------------------------------ the daemon's part

pub(super) fn stages() -> Vec<NightStage> {
    ["explore", "notebook"]
        .iter()
        .map(|n| NightStage {
            name: (*n).into(),
            started_ms: None,
            finished_ms: None,
        })
        .collect()
}

fn ended(state: &str) -> bool {
    matches!(state, "done" | "stopped" | "skipped" | "failed")
}

/// What happened to a lead's branch, in the notebook's words.
fn review_word(r: Option<JobReview>) -> Option<String> {
    r.map(|r| {
        match r {
            JobReview::Merged => "applied",
            JobReview::Approved => "kept",
            JobReview::Discarded => "discarded",
        }
        .to_owned()
    })
}

impl Daemon {
    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    pub fn register_night_session_for_test(
        &self,
        night: &str,
        session: &SessionId,
        worktree: &Path,
    ) -> Result<()> {
        let g = self.lock();
        let row = g.store.night(night)?.context("missing test night")?;
        let record = g.store.session(session)?.context("missing test session")?;
        self.explore.sessions().insert(
            session.clone(),
            NightSession {
                night: row.id,
                attempt: 0,
                agent: record.native.agent,
                worktree: worktree.to_path_buf(),
                folder: PathBuf::from(row.folder),
                rules: Plan::parse(&row.plan_yaml)?.unattended_rules(),
            },
        );
        Ok(())
    }

    fn explore_row(&self, id: &str) -> Result<ExploreRow> {
        Ok(self
            .lock()
            .store
            .explore(id)?
            .unwrap_or_else(|| ExploreRow {
                night_id: id.to_owned(),
                ..Default::default()
            }))
    }

    fn update_explore(&self, id: &str, f: impl FnOnce(&mut ExploreRow)) -> Result<ExploreRow> {
        let g = self.lock();
        let mut e = g.store.explore(id)?.unwrap_or_else(|| ExploreRow {
            night_id: id.to_owned(),
            ..Default::default()
        });
        f(&mut e);
        g.store.save_explore(&e)?;
        Ok(e)
    }

    fn update_attempt(
        &self,
        id: &str,
        index: u32,
        f: impl FnOnce(&mut AttemptRecord),
    ) -> Result<()> {
        self.update_explore(id, |e| {
            if let Some(a) = e.attempts.iter_mut().find(|a| a.a.index == index) {
                f(a);
            }
        })?;
        Ok(())
    }

    /// The night's detail with its attempts and notebook (explore nights).
    pub(crate) fn full_detail(&self, n: &NightRow) -> NightDetail {
        let mut d = detail(n);
        if n.kind == NightKind::Explore
            && let Ok(Some(e)) = self.lock().store.explore(&n.id)
        {
            let now = now_ms();
            d.summary.attempts = e
                .attempts
                .iter()
                .map(|a| {
                    let mut w = a.a.clone();
                    if w.state == "running"
                        && let Some(s) = w.started_ms
                    {
                        w.progress = ((now - s) as f64 / (w.minutes.max(1) as f64 * 60_000.0))
                            .clamp(0.0, 1.0);
                    }
                    w
                })
                .collect();
            d.summary.notebook = e.notebook;
        }
        d
    }

    /// The ideas named in the plan, resolved in the folder's list now:
    /// (number, id, text), or the problems.
    fn plan_ideas(&self, folder: &Path, plan: &Plan) -> (Vec<(u32, String, String)>, Vec<String>) {
        if plan.ideas.is_empty() {
            return (vec![], vec![]);
        }
        let list = match self.ideas_for(folder) {
            Ok(l) => l,
            Err(e) => return (vec![], vec![format!("reading the folder's ideas: {e:#}")]),
        };
        let mut out = vec![];
        let mut problems = vec![];
        for n in &plan.ideas {
            match list.get((*n as usize).wrapping_sub(1)) {
                Some(i) => out.push((*n, i.id.clone(), i.text.clone())),
                None => problems.push(format!(
                    "there's no idea {n} for this folder ({} in `styr ideas`)",
                    list.len()
                )),
            }
        }
        (out, problems)
    }

    /// The base branch an explore night starts from: the plan's, else the one
    /// checked out.
    fn explore_base(folder: &Path, plan: &Plan) -> Result<(String, String)> {
        let base = match plan.baseline.as_deref().filter(|b| !b.trim().is_empty()) {
            Some(b) => b.trim().to_owned(),
            None => git(folder, &["symbolic-ref", "--quiet", "--short", "HEAD"]).context(
                "the checkout isn't on a branch; say which with `baseline: main` in the plan",
            )?,
        };
        let commit = branch_tip(folder, &base)
            .with_context(|| format!("`baseline`: {base} isn't a local branch"))?;
        Ok((base, commit))
    }

    /// The attempts a plan makes: its ideas, then each agent's tries at the direction.
    fn plan_attempts(
        &self,
        folder: &Path,
        plan: &Plan,
        base: &str,
        base_commit: &str,
    ) -> Result<Vec<AttemptRecord>> {
        let (ideas, problems) = self.plan_ideas(folder, plan);
        if !problems.is_empty() {
            bail!("{}", problems.join("; "));
        }
        let counts = plan.agent_counts().map_err(anyhow::Error::msg)?;
        let fallback = counts.first().map_or(AgentKind::Claude, |(a, _)| *a);
        let minutes = plan.attempt_minutes();
        let new = |index: u32, agent, title: String, direction: String| AttemptRecord {
            a: NightAttempt {
                index,
                agent,
                title,
                idea_id: None,
                idea_number: None,
                session: None,
                branch: None,
                state: "waiting".into(),
                started_ms: None,
                finished_ms: None,
                minutes,
                progress: 0.0,
                note: None,
                outcome: None,
            },
            direction,
            nth: 1,
            of: 1,
            worktree: None,
            base: base.to_owned(),
            base_commit: base_commit.to_owned(),
            log: None,
            commits: 0,
            checks_state: None,
            checks: None,
            eval: BTreeMap::new(),
            eval_error: None,
            result_ids: vec![],
            summary: None,
            review: None,
            used_ms: 0,
            eval_changed: None,
            left_branch: false,
            ladder_retry: None,
        };
        let mut out = vec![];
        for (number, id, text) in ideas {
            let mut a = new(
                out.len() as u32,
                idea_agent(&text).unwrap_or(fallback),
                idea_title(&text),
                text.clone(),
            );
            a.a.idea_id = Some(id);
            a.a.idea_number = Some(number);
            out.push(a);
        }
        if let Some(direction) = plan.direction.as_deref().filter(|d| !d.trim().is_empty()) {
            for (agent, count) in counts {
                for k in 1..=count {
                    let mut a = new(
                        out.len() as u32,
                        agent,
                        one_line(direction, 80),
                        direction.trim().to_owned(),
                    );
                    a.nth = k;
                    a.of = count;
                    out.push(a);
                }
            }
        }
        Ok(out)
    }

    /// `styr night check` for an explore plan: what it would try, and problems.
    pub(super) fn explore_check(&self, folder: &Path, plan: &Plan, check: &mut NightCheck) {
        if git(folder, &["rev-parse", "--git-dir"]).is_err() {
            check
                .problems
                .push(format!("{} isn't a git repository", folder.display()));
            return;
        }
        match Self::explore_base(folder, plan) {
            Ok((base, _)) => check.baseline = base,
            Err(e) => check.problems.push(format!("{e:#}")),
        }
        let (ideas, problems) = self.plan_ideas(folder, plan);
        check.problems.extend(problems);
        let launchable = crate::launcher::launchable_agents();
        let mut lines = vec![];
        for (n, _, text) in &ideas {
            let agent = idea_agent(text)
                .or_else(|| plan.agent_counts().ok()?.first().map(|(a, _)| *a))
                .unwrap_or(AgentKind::Claude);
            lines.push(format!(
                "idea {n} ({}): {}",
                agent_label(agent),
                idea_title(text)
            ));
            if !launchable.contains(&agent) {
                check.notes.push(format!(
                    "{} isn't set up on this machine (`styr setup`); idea {n} would fail",
                    agent_label(agent)
                ));
            }
        }
        for (agent, count) in plan.agent_counts().unwrap_or_default() {
            lines.push(format!("{} × {count} on the direction", agent_label(agent)));
            if !launchable.contains(&agent) {
                check.notes.push(format!(
                    "{} isn't set up on this machine (`styr setup`); its attempts would fail",
                    agent_label(agent)
                ));
            }
        }
        // Every agent of the night must start restricted (its own flags), or the
        // plan doesn't run.
        let mut agents: Vec<AgentKind> = ideas
            .iter()
            .map(|(_, _, text)| {
                idea_agent(text)
                    .or_else(|| plan.agent_counts().ok()?.first().map(|(a, _)| *a))
                    .unwrap_or(AgentKind::Claude)
            })
            .chain(
                plan.agent_counts()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(a, _)| a),
            )
            .collect();
        agents.sort_by_key(|a| crate::budget::agent_name(*a));
        agents.dedup();
        for agent in agents {
            let unrestrictable = matches!(agent, AgentKind::Antigravity | AgentKind::Pty);
            if !unrestrictable && !launchable.contains(&agent) {
                continue;
            }
            match restriction(agent, self.explore.help(agent).as_deref()) {
                Ok(r) => check.notes.push(format!(
                    "{} starts restricted: {}",
                    agent_label(agent),
                    r.describe()
                )),
                Err(e) => check
                    .problems
                    .push(format!("{} can't run unattended: {e}", agent_label(agent))),
            }
        }
        check.notes.push(format!(
            "the checks and `eval` run {}",
            super::sandbox::Confinement::here().describe()
        ));
        check.variants = lines.clone();
        let total: usize = ideas.len()
            + plan
                .agent_counts()
                .unwrap_or_default()
                .iter()
                .map(|(_, c)| *c as usize)
                .sum::<usize>();
        check.notes.insert(
            0,
            format!(
                "{} in parallel, {} minutes each{}: {}",
                plural(total, "attempt", "attempts"),
                plan.attempt_minutes(),
                plan.total_minutes()
                    .map(|t| format!(", {t} agent-minutes in all"))
                    .unwrap_or_default(),
                lines.join("; ")
            ),
        );
    }

    /// Lock an explore plan: its text, its base and the attempts it makes.
    pub(super) fn explore_lock(
        &self,
        folder: &Path,
        name: &str,
        text: String,
        plan: &Plan,
        planned: Option<&NightRow>,
    ) -> Result<NightRow> {
        git(folder, &["rev-parse", "--git-dir"])
            .with_context(|| format!("{} isn't a git repository", folder.display()))?;
        let (base, base_commit) = Self::explore_base(folder, plan)?;
        let attempts = self.plan_attempts(folder, plan, &base, &base_commit)?;
        if attempts.is_empty() {
            bail!("the plan makes no attempts");
        }
        let now = now_ms();
        let row = NightRow {
            id: planned
                .map(|n| n.id.clone())
                .unwrap_or_else(|| styr_core::ids::SessionId::generate().to_string()),
            name: name.into(),
            folder: folder.to_string_lossy().into_owned(),
            kind: NightKind::Explore,
            title: plan.title.clone().unwrap_or_else(|| name.into()),
            state: NightState::Locked,
            machine: Self::host_name(),
            plan_sha256: sha256_hex(text.as_bytes()),
            plan_yaml: text,
            tasks_text: None,
            tasks_sha256: None,
            created_ms: planned.map_or(now, |n| n.created_ms),
            locked_ms: Some(now),
            start_at_ms: None,
            stop_at_ms: None,
            started_ms: None,
            finished_ms: None,
            variants: vec![],
            stages: stages(),
            holdout: vec![],
            flaky_tasks: 0,
            report_md: None,
            report_result_id: None,
            chart_result_id: None,
            error: None,
        };
        let g = self.lock();
        g.store.save_night(&row)?;
        g.store.save_explore(&ExploreRow {
            night_id: row.id.clone(),
            attempts,
            notebook: None,
            base_eval: BTreeMap::new(),
        })?;
        drop(g);
        tracing::info!(night = %row.id, name, "explore plan locked");
        Ok(row)
    }

    // ------------------------------------------------------------ unattended answers

    /// A request from a session of a running explore night, answered from the
    /// plan: never waits. Called with the store locked (`auto_decide_permission`).
    pub(crate) fn night_decision(
        &self,
        store: &crate::store::Store,
        session: &SessionId,
        tool: &ToolInfo,
        options: &[PermissionOption],
    ) -> Result<Option<AutomaticDecision>> {
        let Some((s, allowed, why, decided_by)) = self.night_verdict(store, session, tool)? else {
            return Ok(None);
        };
        let action = action_text(tool);
        self.log_night_answer(store, &s, session, &action, allowed, &why)?;
        let text = if allowed {
            format!("Night: allowed `{action}` ({why})")
        } else {
            format!("Night: refused `{action}` ({why})")
        };
        Ok(Some(AutomaticDecision {
            outcome: outcome_for(options, allowed),
            notice: text,
            warning: !allowed,
            decided_by,
        }))
    }

    /// How a night answers a request of one of its sessions (None: not a night's).
    fn night_verdict(
        &self,
        store: &crate::store::Store,
        session: &SessionId,
        tool: &ToolInfo,
    ) -> Result<Option<(NightSession, bool, String, PermissionDecision)>> {
        if tool.name == crate::daemon::briefs::RESERVE_TOOL {
            return Ok(None);
        }
        let Some(s) = self.explore.session(session) else {
            return Ok(None);
        };
        let mode = store.team_mode()?;
        let workspace = if mode == crate::policy::Mode::Team {
            Self::folder_workspace(store, &s.folder)?
        } else {
            None
        };
        let rule = self.night_workspace_verdict(store, &s, mode, workspace.as_ref(), tool)?;
        let (allowed, why, source) = decide(
            &s.rules,
            tool,
            &s.worktree,
            rule.as_ref().map(|(allow, _)| *allow),
        );
        let decided_by = match rule {
            Some((_, explanation)) if source == NightRule::Approval => explanation,
            _ => {
                let (scope, scope_name, workspace_id) = match workspace {
                    Some(workspace) => (
                        PermissionDecisionScope::Workspace,
                        workspace.name,
                        Some(workspace.id),
                    ),
                    None => (
                        PermissionDecisionScope::Repo,
                        crate::daemon::learn::repo_name(&s.folder.to_string_lossy()),
                        None,
                    ),
                };
                let (change_at, changed_by) = if source == NightRule::Guard {
                    (
                        "Styrman’s built-in night guard".into(),
                        "Styrman maintainers",
                    )
                } else if let Some(night) = store.night(&s.night).ok().flatten() {
                    (
                        format!(".styrman/nights/{}.yaml for the next run", night.name),
                        "a maintainer of the night plan",
                    )
                } else {
                    (
                        ".styrman/nights/ for the next run".into(),
                        "a maintainer of the night plan",
                    )
                };
                PermissionDecision {
                    kind: if source == NightRule::Guard {
                        PermissionDecisionKind::NightGuard
                    } else {
                        PermissionDecisionKind::NightPlan
                    },
                    text: format!(
                        "{} by {} ({why})",
                        if allowed { "Allowed" } else { "Denied" },
                        if source == NightRule::Guard {
                            "the night guard"
                        } else {
                            "the night plan"
                        }
                    ),
                    scope,
                    scope_name,
                    workspace_id,
                    change_at,
                    changed_by: changed_by.into(),
                    destination: None,
                }
            }
        };
        Ok(Some((s, allowed, why, decided_by)))
    }

    /// Every answer goes to the notebook and the audit log.
    fn log_night_answer(
        &self,
        store: &crate::store::Store,
        s: &NightSession,
        session: &SessionId,
        action: &str,
        allowed: bool,
        why: &str,
    ) -> Result<()> {
        store.add_unattended(
            &s.night,
            &UnattendedRow {
                at_ms: now_ms(),
                attempt: Some(s.attempt),
                agent: Some(s.agent),
                action: action.to_owned(),
                allowed,
                why: why.to_owned(),
            },
        )?;
        let _ = store.insert_audit(
            &crate::daemon::audit::AuditEntry::new(
                if allowed {
                    crate::daemon::audit::AuditKind::Approve
                } else {
                    crate::daemon::audit::AuditKind::Denied
                },
                format!(
                    "night {}: {} `{action}` unattended ({why})",
                    s.night,
                    if allowed { "allowed" } else { "refused" }
                ),
            )
            .session(session.as_str()),
        );
        tracing::info!(night = %s.night, %session, allowed, %action, "unattended answer: {why}");
        Ok(())
    }

    /// What the rules say: Some(false) a workspace deny rule (always looked at),
    /// Some(true) an Always allow rule (only if the plan takes them).
    fn night_workspace_verdict(
        &self,
        store: &crate::store::Store,
        s: &NightSession,
        mode: crate::policy::Mode,
        workspace: Option<&styr_core::ipc::WorkspaceInfo>,
        tool: &ToolInfo,
    ) -> Result<Option<(bool, PermissionDecision)>> {
        use styr_core::team::ApprovalLevel;
        if mode == crate::policy::Mode::Team {
            let Some(w) = workspace else {
                return Ok(None);
            };
            let Some(rule) = crate::policy::evaluate_workspace_rules(&w.rules, tool) else {
                return Ok(None);
            };
            let allowed = match rule.level {
                ApprovalLevel::Deny => false,
                ApprovalLevel::AutoAllow if s.rules.workspace_rules() => true,
                _ => return Ok(None),
            };
            let action = if allowed { "Allowed" } else { "Denied" };
            let explanation = crate::policy::workspace_rule_decision(
                w,
                format!("{action} by workspace rule ‘{}’", rule.pattern_label()),
            );
            return Ok(Some((allowed, explanation)));
        }
        if !s.rules.workspace_rules() {
            return Ok(None);
        }
        if !crate::daemon::learn::enabled(store)? {
            return Ok(None);
        }
        use crate::daemon::learn::{
            learned_explanation, linked_worktree_of, repo_name, rule_matches,
        };
        let folder = s.folder.to_string_lossy();
        let rules = store.allow_rules()?;
        let matched = if let Some(rule) = rules
            .iter()
            .find(|r| r.repo == folder && rule_matches(&r.kind, &r.key, tool, &s.worktree))
        {
            Some(rule)
        } else {
            if !rules.iter().any(|r| r.worktrees) {
                return Ok(None);
            }
            let Some((main, _)) = linked_worktree_of(&s.folder) else {
                return Ok(None);
            };
            rules.iter().find(|r| {
                r.worktrees
                    && Path::new(&r.repo) == main
                    && rule_matches(&r.kind, &r.key, tool, &s.worktree)
            })
        };
        Ok(matched.map(|rule| {
            let repo = repo_name(&rule.repo);
            (
                true,
                learned_explanation(
                    &rule.kind,
                    &rule.key,
                    &repo,
                    repo_name(&s.folder.to_string_lossy()),
                ),
            )
        }))
    }

    /// Requests the agent shows in its terminal (not through a hook): answered
    /// the same way. `seen`: the last event looked at. Err: a request that
    /// couldn't be answered (the attempt can't go on without someone there).
    async fn answer_open_requests(
        self: &Arc<Self>,
        session: &SessionId,
        seen: &mut u64,
    ) -> std::result::Result<(), String> {
        let events = match self.lock().store.events_since(session, *seen, 10_000) {
            Ok(e) => e,
            Err(_) => return Ok(()),
        };
        for ev in events {
            *seen = (*seen).max(ev.seq);
            let EventKind::PermissionRequested {
                request,
                tool,
                options,
                ..
            } = &ev.kind
            else {
                continue;
            };
            if !self.request_open(session, request) {
                continue;
            }
            let verdict = {
                let g = self.lock();
                self.night_verdict(&g.store, session, tool)
            };
            let Ok(Some((s, allowed, why, decided_by))) = verdict else {
                continue;
            };
            let action = action_text(tool);
            let PermissionOutcome::Selected { option, .. } = outcome_for(options, allowed) else {
                continue;
            };
            let answered = self
                .answer_permission_only_for_night(session, request, &option, decided_by)
                .await;
            let g = self.lock();
            match answered {
                Ok(()) => {
                    let _ = self.log_night_answer(&g.store, &s, session, &action, allowed, &why);
                }
                Err(e) => {
                    let why = format!(
                        "{} ({why}), but the answer didn't reach the agent: {}",
                        if allowed { "allowed" } else { "refused" },
                        one_line(&e, 120)
                    );
                    let _ = self.log_night_answer(&g.store, &s, session, &action, false, &why);
                    return Err(format!(
                        "a request couldn't be answered: {}",
                        one_line(&e, 120)
                    ));
                }
            }
        }
        Ok(())
    }

    async fn answer_permission_only_for_night(
        self: &Arc<Self>,
        session: &SessionId,
        request: &styr_core::ids::RequestId,
        option: &str,
        decided_by: PermissionDecision,
    ) -> std::result::Result<(), String> {
        let device = DeviceId::from(DEVICE);
        if let Some(r) = self
            .resolve_screen_permission(
                session,
                request,
                option,
                device.clone(),
                false,
                None,
                Some(decided_by.clone()),
            )
            .await
        {
            return r.map(|_| ()).map_err(|e| format!("{e:#}"));
        }
        self.broker
            .resolve_automatic(session, request, option, device, decided_by)
            .map_err(|e| e.to_string())
    }

    // ------------------------------------------------------------ the runner

    fn attempt_alive(&self, s: &SessionId) -> bool {
        match self.explore.alive.get() {
            Some(f) => f(s),
            None => self.terminals.is_live(s),
        }
    }

    fn agent_near(&self, agent: AgentKind, share: f64, starting: bool) -> Option<String> {
        if let Some(f) = self.explore.near_limit.get() {
            return f(agent);
        }
        let name = crate::budget::agent_name(agent);
        let budget =
            self.budget_for_start(agent, starting && self.explore.launcher.get().is_none());
        starting
            .then(|| self.reserve_reason(agent, &budget))
            .flatten()
            .or_else(|| {
                budget
                    .agents
                    .iter()
                    .find(|a| a.agent == name)
                    .and_then(|a| super::super::jobs::near_limit_at(a, budget.at_ms, share))
            })
    }

    fn register(&self, n: &NightRow, plan: &Plan, a: &AttemptRecord) {
        let (Some(s), Some(tree)) = (&a.a.session, &a.worktree) else {
            return;
        };
        let session = SessionId::from(s.as_str());
        self.workload
            .track_agent(&format!("night-{}", n.id), &session);
        self.explore.sessions().insert(
            session,
            NightSession {
                night: n.id.clone(),
                attempt: a.a.index,
                agent: a.a.agent,
                worktree: PathBuf::from(tree),
                folder: PathBuf::from(&n.folder),
                rules: plan.unattended_rules(),
            },
        );
    }

    fn unregister(&self, session: Option<&String>) {
        if let Some(s) = session {
            self.explore.sessions().remove(&SessionId::from(s.as_str()));
        }
    }

    /// Stop an attempt's agent at once: no more automatic answers, its turn
    /// interrupted, its session ended. The slow part (commit, checks, eval) comes
    /// after, in `finish_attempt`.
    fn halt_attempt(&self, session: &SessionId, interrupt: bool) {
        self.explore.sessions().remove(session);
        if interrupt {
            self.stop_job_agent(session);
        }
        if self.terminals.is_live(session) {
            let _ = self.end_session(session);
        }
    }

    /// Wait (at most `limit`) until an attempt's agent is really gone, so no git
    /// command of its is still writing when its objects are imported.
    fn wait_gone(&self, sessions: &[SessionId], limit: Duration) {
        let until = std::time::Instant::now() + limit;
        while sessions.iter().any(|s| self.attempt_alive(s)) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// An attempt's own object store (see `AttemptGit::objects`).
    pub(crate) fn night_store(&self, tree: &Path) -> Result<PathBuf> {
        // Resolved, so it's written to the alternates and taken out the same way.
        let d = self.nights_dir()?.join("stores");
        std::fs::create_dir_all(&d)?;
        Ok(d.canonicalize()?
            .join(tree.file_name().context("a worktree without a name")?))
    }

    /// Before an attempt's agent starts: its object store, listed in the
    /// repository's alternates so the repository sees every commit it makes.
    pub(crate) fn prepare_store(&self, tree: &Path) -> Result<AttemptGit> {
        let g = AttemptGit::of(tree, &self.night_store(tree)?)?;
        std::fs::create_dir_all(g.objects())?;
        add_alternate(&g.common, &g.objects())?;
        Ok(g)
    }

    /// Build folders of any night not touched for `older`: removed.
    pub(crate) fn sweep_builds(&self, older: Duration) {
        let Ok(d) = self.nights_dir() else { return };
        let Ok(entries) = std::fs::read_dir(d.join("targets")) else {
            return;
        };
        for e in entries.flatten() {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > older);
            if old {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }

    /// Its build folder, once its branch is applied or discarded.
    fn forget_build(&self, tree: &Path) {
        if let (Ok(d), Some(name)) = (self.nights_dir(), tree.file_name()) {
            let _ = std::fs::remove_dir_all(d.join("targets").join(name));
        }
    }

    /// Its build output, kept across its checks (the night's and Apply's).
    pub(crate) fn night_target(&self, tree: &Path) -> Option<PathBuf> {
        let t = self
            .nights_dir()
            .ok()?
            .join("targets")
            .join(tree.file_name()?);
        std::fs::create_dir_all(&t).ok()?;
        t.canonicalize().ok()
    }

    /// Bring an attempt's objects into the repository (checked) and take its
    /// store out of the alternates. When they don't check out, or its branch
    /// points at something the repository can't read, the branch and the
    /// worktree's registration go (the repository stays consistent), and its
    /// files and objects are kept in the night folder: Some(why).
    pub(crate) fn import_attempt(&self, repo: &Path, tree: &Path, branch: &str) -> Option<String> {
        let common = match common_dir(repo) {
            Ok(c) => c,
            Err(e) => return Some(format!("its repository can't be read: {e:#}")),
        };
        let store = self.night_store(tree).ok()?;
        let staging = self.nights_dir().ok()?.join("staging");
        let failed = match import_store(&common, &store, &staging, repo, branch) {
            Ok(Imported::Done(_)) => None,
            Ok(Imported::Kept) => {
                // Consistent as it is; the next import (Apply, a stop) takes it.
                tracing::info!(?tree, "a late commit: the attempt's store stays for now");
                None
            }
            Err(e) => Some(format!("{e:#}")),
        }?;
        tracing::warn!(?tree, "night attempt set aside: {failed}");
        let kept = self.nights_dir().ok()?.join("kept");
        let _ = std::fs::create_dir_all(&kept);
        let _ = git(repo, &["update-ref", "-d", &format!("refs/heads/{branch}")]);
        // Only this attempt's own worktree is unregistered (never a prune of the
        // repository, which would drop any of yours whose folder is away).
        let entry = worktree_entry(&common, tree);
        if tree.exists() {
            let to = kept.join(tree.file_name().unwrap_or_default());
            if std::fs::rename(tree, &to).is_err() {
                let _ = git(
                    repo,
                    &["worktree", "remove", "--force", &tree.to_string_lossy()],
                );
            }
        }
        if let Some(e) = entry
            && !tree.exists()
        {
            let _ = std::fs::remove_dir_all(e);
        }
        let _ = remove_alternate(&common, &store);
        Some(format!(
            "{failed}; its branch was removed, its files and objects kept in {}",
            kept.display()
        ))
    }

    /// However a night's runner ends (done, failed, panicked, stopped): none of
    /// its sessions keeps automatic answers, and agents still there are stopped.
    /// Attempts still marked running or waiting are marked stopped with `why`.
    pub(crate) fn release_night(&self, id: &str, why: &str) {
        let mut sessions: Vec<SessionId> = {
            let mut m = self.explore.sessions();
            let mine: Vec<SessionId> = m
                .iter()
                .filter(|(_, s)| s.night == id)
                .map(|(k, _)| k.clone())
                .collect();
            m.retain(|_, s| s.night != id);
            mine
        };
        let Ok(Some(row)) = self.lock().store.explore(id) else {
            for s in &sessions {
                self.halt_attempt(s, true);
            }
            return;
        };
        for a in &row.attempts {
            if a.a.state == "running"
                && let Some(s) = &a.a.session
            {
                sessions.push(SessionId::from(s.as_str()));
            }
        }
        sessions.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        sessions.dedup();
        for s in &sessions {
            self.halt_attempt(s, true);
        }
        // Their objects into the repository, so nothing there depends on a store
        // (once their agents are really gone).
        self.wait_gone(&sessions, AGENT_GONE);
        if let Ok(n) = self.night_row(id) {
            for a in &row.attempts {
                if let (Some(t), Some(b)) = (&a.worktree, &a.a.branch)
                    && let Some(why) = self.import_attempt(Path::new(&n.folder), Path::new(t), b)
                {
                    let note = format!("set aside: {why}");
                    let _ = self.update_attempt(id, a.a.index, |a| {
                        a.a.note = Some(note);
                        a.left_branch = true;
                    });
                }
            }
        }
        if row
            .attempts
            .iter()
            .any(|a| matches!(a.a.state.as_str(), "running" | "waiting"))
        {
            let at = now_ms();
            let _ = self.update_explore(id, |e| {
                for a in e.attempts.iter_mut() {
                    if matches!(a.a.state.as_str(), "running" | "waiting") {
                        a.a.state = if a.a.state == "running" {
                            "stopped"
                        } else {
                            "skipped"
                        }
                        .into();
                        a.a.note = Some(why.to_owned());
                        a.a.outcome = Some("dead_end".into());
                        a.a.progress = 1.0;
                        a.a.finished_ms = Some(at);
                    }
                }
            });
        }
        if !sessions.is_empty() {
            tracing::info!(night = %id, sessions = sessions.len(), "night released: {why}");
        }
    }

    fn attempt_route(
        &self,
        plan: &Plan,
        a: &AttemptRecord,
    ) -> Result<(AgentKind, styr_core::size::SizeChoice)> {
        if let Some(r) = &a.ladder_retry {
            return Ok((a.a.agent, r.choice.clone()));
        }
        self.route_start(
            a.a.agent,
            &super::super::sizes::SizeRequest::sized(plan.size),
            (plan.routing || plan.ladder || plan.size.is_some()).then_some(a.direction.as_str()),
        )
    }

    fn usage_for_attempt(
        self: &Arc<Self>,
        id: &str,
        title: &str,
        a: &AttemptRecord,
        routed: &(AgentKind, styr_core::size::SizeChoice),
    ) -> Result<Option<styr_core::usage::QueuedStart>> {
        if self.explore.launcher.get().is_some() {
            return Ok(None);
        }
        let index = a.a.index;
        let key = format!("night-{id}-{index}");
        if let Ok(start) = self.usage_start(&key, None) {
            return Ok(Some(start));
        }
        let (picked, choice) = routed.clone();
        let budget = self.budget_for_start(picked, true);
        self.defer_start(
            key,
            format!("night {title}, attempt {}", index + 1),
            picked,
            super::super::usage_queue::Target::Night {
                id: id.into(),
                index,
                routed: Some((picked, choice)),
            },
            true,
            true,
            false,
            &budget,
        )
    }

    /// Start one attempt's agent in its own worktree (blocking: git).
    fn launch_attempt(
        self: &Arc<Self>,
        n: &NightRow,
        plan: &Plan,
        a: &AttemptRecord,
        substitute: Option<(
            AgentKind,
            &str,
            Option<&(AgentKind, styr_core::size::SizeChoice)>,
        )>,
    ) -> Result<(SessionId, String, PathBuf, String)> {
        let (picked, choice) = match substitute.and_then(|(_, _, r)| r).cloned() {
            Some(r) => r,
            None => self.attempt_route(plan, a)?,
        };
        let actual = substitute.map_or(picked, |(agent, _, _)| agent);
        if self.explore.launcher.get().is_none() {
            let budget = self.budget_for_start(actual, true);
            if let Some(reason) = self.reserve_reason(actual, &budget) {
                bail!("{reason}");
            }
            if let Some(reason) = self.usage_limit_reason(actual, &budget) {
                bail!("{reason}");
            }
        }
        let size = super::super::sizes::launch_choice(super::super::sizes::substitute_choice(
            &self.size_table(),
            picked,
            actual,
            choice,
            substitute.map_or("", |(_, why, _)| why),
        ));
        let folder = Path::new(&n.folder);
        let prompt = attempt_prompt(
            &n.name,
            &n.title,
            &a.direction,
            a.a.idea_id.is_some(),
            a.nth,
            a.of,
            &a.base,
            a.a.minutes
                .saturating_sub((a.used_ms / 60_000) as u32)
                .max(1),
            &plan.unattended_rules(),
            plan.eval.as_deref(),
        );
        // No routed size (named agent, unsure classifier): run without the ladder.
        let ladder = plan.ladder && size.is_some();
        if plan.ladder && !ladder {
            tracing::info!(night = %n.name, "ladder skipped: no routed size for this attempt");
        }
        let prompt = if ladder {
            super::super::ladder::instructed(&prompt)
        } else {
            prompt
        };
        let prompt = if let Some(retry) = &a.ladder_retry {
            retry.prompt(&prompt)
        } else {
            prompt
        };
        let stem = format!(
            "night/{}/{}-{}{}",
            file_safe(&n.name),
            a.a.index + 1,
            crate::budget::agent_name(actual),
            if a.ladder_retry.is_some() {
                "-retry"
            } else {
                ""
            },
        );
        let session = if let Some(launcher) = self.explore.launcher.get() {
            let session = launcher(self, actual, folder, &a.base, &a.base_commit, stem, prompt)?;
            if let Some(choice) = size.as_ref() {
                self.record_size(&session, actual, choice, folder, None);
            }
            session
        } else {
            let d = self;
            let agent = actual;
            let repo = folder;
            let base = a.base.as_str();
            let commit = a.base_commit.as_str();
            if !crate::launcher::launchable_agents().contains(&agent) {
                bail!("{agent} isn't set up on the machine (run `styr setup`)");
            }
            // Started restricted, with the agent's own flags, or not at all.
            let r = restriction(agent, d.explore.help(agent).as_deref())
                .map_err(|e| anyhow::anyhow!("not started unattended: {e}"))?;
            let plugin = match agent {
                AgentKind::Claude => Some(write_night_plugin(&d.nights_dir()?.join("plugin"))?),
                _ => None,
            };
            d.launch_worktree(
                agent,
                repo,
                Some(base),
                Some(commit),
                Some(prompt),
                DeviceId::from(DEVICE),
                None,
                None,
                size.clone(),
                Some(stem),
                None,
                false,
                move |title: &str, cwd: &Path, command: &str, launch: &str, ws: Option<&str>| {
                    let g = d.prepare_store(cwd)?;
                    crate::launcher::open_terminal(
                        title,
                        cwd,
                        &restricted_command(command, &r, &g, plugin.as_deref(), false),
                        launch,
                        ws,
                    )
                },
            )?
        };
        // Read the stored starter at launch, since the lead may have handed off
        // while this attempt was waiting or while its worktree was being prepared.
        // A starter that has ended (no handoff) or stopped sharing leaves the
        // attempt top-level, where phones still show it.
        let starter = self
            .lock()
            .store
            .meta(&format!(
                "{}{}",
                crate::store::night_store::NIGHT_STARTER_KEY,
                n.id
            ))
            .ok()
            .flatten()
            .map(|s| SessionId::from(s.as_str()));
        let starter_live = starter.is_some_and(|s| {
            self.summary(&s)
                .ok()
                .flatten()
                .is_some_and(|s| s.shared && s.status != styr_core::status::SessionStatus::Done)
        });
        let linked = if starter_live {
            self.lock().store.link_night_attempt(&n.id, &session)
        } else {
            Ok(false)
        };
        match linked {
            Ok(true) => self.notify_session_changed(&session),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, %session, "couldn't save who started this night attempt");
            }
        }
        let record = self
            .session_branch_record(&session)?
            .context("the attempt's session has no own branch")?;
        if let Some(size) = size.as_ref().filter(|_| ladder) {
            self.record_ladder_step(
                &session,
                size,
                plan.ladder_stuck_minutes,
                a.ladder_retry.as_ref(),
            )?;
            self.record_ladder_location(&session, &record.info.branch, Some(&record.tree))?;
        }
        let _ = self.rename_shared(
            &session,
            &format!("night {} · {}", n.name, one_line(&a.a.title, 50)),
        );
        Ok((session, record.info.branch, record.tree, record.base_commit))
    }

    /// Commit what the attempt left, measure it, run checks and eval (blocking).
    fn finish_attempt(
        self: &Arc<Self>,
        n: &NightRow,
        plan: &Plan,
        index: u32,
        end: End,
        note: Option<String>,
    ) -> Result<()> {
        let e = self.explore_row(&n.id)?;
        let a = e
            .attempts
            .iter()
            .find(|a| a.a.index == index)
            .cloned()
            .context("no such attempt")?;
        let session = a.a.session.as_deref().map(SessionId::from);
        if let Some(s) = &session {
            if matches!(end, End::Budget) {
                self.stop_job_agent(s);
            }
            if self.terminals.is_live(s) {
                let _ = self.end_session(s);
            }
        }
        self.unregister(a.a.session.as_ref());
        let now = now_ms();
        let used = a.a.started_ms.map_or(0, |s| (now - s).max(0));
        let mut rec = a.clone();
        rec.used_ms += used;
        rec.a.finished_ms = Some(now);
        rec.a.progress = 1.0;
        let (state, mut why) = match &end {
            End::Idle(_) => ("done", None),
            End::SessionEnded => ("done", None),
            End::Budget => ("stopped", None),
            End::Stuck(m) => ("failed", Some(m.clone())),
            End::TurnFailed(m) => (
                "failed",
                Some(format!("its turn failed: {}", one_line(m, 120))),
            ),
            End::Lost | End::Gone => ("failed", Some("its agent went away".to_owned())),
            End::NotStarted(m) => (
                "failed",
                Some(format!("it couldn't start: {}", one_line(m, 160))),
            ),
        };
        if note.is_some() {
            why = note;
        }
        rec.a.state = state.into();
        rec.a.note = why;
        if let Some(s) = &session {
            rec.summary = self.last_answer(s).map(|t| one_line(&t, 400));
            rec.result_ids = self
                .lock()
                .store
                .results(None, Some(s.as_str()))
                .map(|r| r.into_iter().map(|r| r.id).collect())
                .unwrap_or_default();
        }
        if let (Some(tree), Some(branch)) = (rec.worktree.clone(), rec.a.branch.clone()) {
            let tree = PathBuf::from(tree);
            let repo = Path::new(&n.folder);
            // Before any git command there: its links are git's own, and its
            // commits are in the repository's store.
            if let Some(s) = &session {
                self.wait_gone(
                    std::slice::from_ref(s),
                    if plan.ladder {
                        Duration::from_secs(25)
                    } else {
                        AGENT_GONE
                    },
                );
                if plan.ladder && self.attempt_alive(s) {
                    let reason = "the first attempt did not stop; kept its tree for inspection";
                    self.ladder_abandon(s, reason)?;
                    rec.a.state = "failed".into();
                    rec.a.note = Some(reason.into());
                    rec.a.outcome = Some("dead_end".into());
                    self.update_attempt(&n.id, index, |a| *a = rec)?;
                    return Ok(());
                }
            }
            let tampered = match self.import_attempt(repo, &tree, &branch) {
                Some(why) => Some(why),
                None if tree.exists() => verify_night_tree(repo, &tree)
                    .err()
                    .map(|e| format!("{e:#}")),
                None => None,
            };
            if let Some(t) = &tampered {
                rec.left_branch = true;
                rec.a.note = Some(format!("not touched: {t}; kept as it is for a look"));
            }
            if tree.exists() && tampered.is_none() {
                let base_commit = rec.base_commit.clone();
                rec.left_branch = !on_branch(&tree, &branch);
                if let Err(e) = self.tidy_attempt_tree(&tree, &branch, &base_commit, &mut rec) {
                    rec.a.note.get_or_insert_with(|| format!("{e:#}"));
                }
            }
            if rec.left_branch && tampered.is_none() {
                rec.a.note = Some(format!(
                    "it left its branch {branch}; kept as it is for a look"
                ));
            }
            rec.commits =
                commit_count(repo, &rec.base_commit, &format!("refs/heads/{branch}")).unwrap_or(0);
            if (rec.commits > 0 || (plan.ladder && matches!(end, End::Idle(_))))
                && tree.exists()
                && !rec.left_branch
                && (!plan.ladder || repo.join(styr_core::checks::CONFIG_PATH).is_file())
                && let Some(c) = self.night_checks(repo, &tree)
            {
                rec.checks_state = Some(c.state.as_str().to_owned());
                rec.checks = Some(c.summary.clone());
                // Apply goes by this verdict unless the branch moves.
                if let Some(s) = &session
                    && let Ok(tip) = branch_tip(repo, &branch)
                    && let Ok(Some(mut row)) = self.session_branch_record(s)
                {
                    row.info.checks = Some(c);
                    row.info.checked = true;
                    row.info.commits = rec.commits;
                    row.checked_tip = Some(tip);
                    let _ = self.lock().store.save_session_branch(&row);
                }
            }
            if let Some(cmd) = plan.eval.as_deref()
                && tree.exists()
                && !rec.left_branch
            {
                let (m, changed) =
                    self.attempt_eval(n, index, cmd, &branch, &rec.base_commit, &tree);
                rec.eval_changed = changed;
                match m {
                    Ok(m) => rec.eval = m,
                    Err(e) => rec.eval_error = Some(e),
                }
            }
        }
        if let Some(s) = &session
            && self.ladder_history(s).is_some()
        {
            let failure = match &end {
                End::Stuck(why) => Some(why.clone()),
                End::Idle(_) => self
                    .ladder_problem(
                        s,
                        a.a.started_ms.unwrap_or(now),
                        now,
                        plan.ladder_stuck_minutes,
                    )
                    .or_else(|| {
                        matches!(rec.checks_state.as_deref(), Some("failed" | "timed_out")).then(
                            || {
                                format!(
                                    "checks failed: {}",
                                    rec.checks.as_deref().unwrap_or("failed")
                                )
                            },
                        )
                    }),
                End::TurnFailed(_) | End::SessionEnded => self.ladder_problem(
                    s,
                    a.a.started_ms.unwrap_or(now),
                    now,
                    plan.ladder_stuck_minutes,
                ),
                _ => None,
            };
            if !rec.left_branch
                && (matches!(end, End::Idle(_) | End::Stuck(_))
                    || (matches!(end, End::TurnFailed(_) | End::SessionEnded) && failure.is_some()))
            {
                let retry = self
                    .pending_ladder_retry(s)
                    .or(self.ladder_finish(s, failure.as_deref())?);
                if let Some(retry) = retry
                    && rec.used_ms < i64::from(rec.a.minutes) * 60_000
                    && !self.attempt_alive(s)
                {
                    // Keep the first attempt's tree and branch on its session.
                    // Only the second step becomes the night attempt's result.
                    rec.ladder_retry = Some(retry);
                    rec.a.state = "waiting".into();
                    rec.a.note = Some("escalation ladder · waiting for usage".into());
                    rec.a.session = None;
                    rec.a.branch = None;
                    rec.a.started_ms = None;
                    rec.a.finished_ms = None;
                    rec.a.progress = 0.0;
                    rec.a.outcome = None;
                    rec.worktree = None;
                    rec.log = None;
                    rec.commits = 0;
                    rec.checks_state = None;
                    rec.checks = None;
                    rec.eval.clear();
                    rec.eval_error = None;
                    rec.result_ids.clear();
                    rec.summary = None;
                    rec.eval_changed = None;
                    self.update_attempt(&n.id, index, |a| *a = rec)?;
                    return Ok(());
                }
                if failure.is_some() {
                    rec.a.state = "failed".into();
                    rec.a.note = failure;
                }
            } else {
                self.ladder_abandon(s, rec.a.note.as_deref().unwrap_or("stopped"))?;
            }
        }
        let (lead, _) = classify(&rec);
        rec.a.outcome = Some(if lead { "lead" } else { "dead_end" }.into());
        if let Some(t) = rec.log.as_deref().and_then(|l| parse_log(l).title) {
            rec.a.title = t;
        }
        // Nothing to look at: clean the worktree and branch up now (not when the
        // agent switched its worktree elsewhere: that's kept for a look).
        if !lead
            && rec.commits == 0
            && !rec.left_branch
            && let Some(s) = &session
            && self.session_branch_record(s)?.is_some()
        {
            if let Some(t) = &rec.worktree {
                self.forget_build(Path::new(t));
            }
            match self.review_session_branch(s, BranchAction::Discard, None) {
                Ok(_) => {
                    rec.a.branch = None;
                    rec.worktree = None;
                }
                Err(e) => tracing::info!(night = %n.id, "couldn't clean up a dead end: {e:#}"),
            }
        }
        self.update_attempt(&n.id, index, |a| *a = rec)?;
        Ok(())
    }

    /// Read and remove the attempt log, keep it out of the branch, and commit what
    /// the agent left.
    fn tidy_attempt_tree(
        &self,
        tree: &Path,
        branch: &str,
        base_commit: &str,
        rec: &mut AttemptRecord,
    ) -> Result<()> {
        let log_file = tree.join(LOG_PATH);
        if let Some(text) = read_log(tree) {
            rec.log = Some(text);
        }
        let in_base = git(
            tree,
            &["cat-file", "-e", &format!("{base_commit}:{LOG_PATH}")],
        )
        .is_ok();
        // Only the log itself (a file or a link), and only when its folder is
        // really in the worktree.
        let folder_inside = log_file
            .parent()
            .is_some_and(|p| crate::daemon::learn::inside(tree, p));
        if !in_base && folder_inside && std::fs::symlink_metadata(&log_file).is_ok() {
            std::fs::remove_file(&log_file)?;
        }
        if !on_branch(tree, branch) {
            bail!("the agent left its branch {branch}; nothing more was committed");
        }
        if !git(tree, &["status", "--porcelain"])?.is_empty() {
            commit_left_over(tree, "Night: what the attempt left uncommitted")?;
        }
        Ok(())
    }

    /// Run (or pick up) an explore night until its notebook is written.
    pub(super) async fn run_explore(self: &Arc<Self>, id: &str, flag: &AtomicBool) -> Result<()> {
        // Whatever way this returns (an error, a panic): no automatic answers stay.
        struct Unregister<'a>(&'a Daemon, &'a str);
        impl Drop for Unregister<'_> {
            fn drop(&mut self) {
                self.0.explore.sessions().retain(|_, s| s.night != self.1);
            }
        }
        let _unregister = Unregister(self, id);
        let n = self.night_row(id)?;
        let plan = Plan::parse(&n.plan_yaml)?;
        let poll = *self.explore.poll.get().unwrap_or(&POLL);
        let grace = *self
            .explore
            .pickup_grace
            .get()
            .unwrap_or(&super::super::jobs::PICKUP_GRACE);
        let stop_at = || self.night_row(id).ok().and_then(|n| n.stop_at_ms);
        let should_stop =
            || flag.load(Ordering::SeqCst) || stop_at().is_some_and(|s| now_ms() >= s);

        let n = self.night_row(id)?;
        if matches!(n.state, NightState::Locked | NightState::Building) {
            self.update_night(id, |n| {
                n.state = NightState::Building;
                n.started_ms.get_or_insert(now_ms());
                stage(n, "explore", true);
            })?;
        }
        if matches!(n.state, NightState::Locked | NightState::Building) {
            let stopped = self
                .explore_attempts(id, &plan, &should_stop, poll, grace)
                .await?;
            return self.write_notebook(id, stopped).await;
        }
        // Analysing: it was writing the notebook.
        self.write_notebook(id, n.error.is_some()).await
    }

    /// Launch, watch and finish the attempts. Returns whether the night stopped early.
    async fn explore_attempts(
        self: &Arc<Self>,
        id: &str,
        plan: &Plan,
        should_stop: &(dyn Fn() -> bool + Sync),
        poll: Duration,
        grace: Duration,
    ) -> Result<bool> {
        let n = self.night_row(id)?;
        let share = plan.usage_share();
        let total_ms = plan.total_minutes().map(|m| m as i64 * 60_000);
        let started = now_ms();
        // Picked up after a restart: running attempts' agents must show up again.
        let mut grace_until: HashMap<u32, i64> = HashMap::new();
        for a in self.explore_row(id)?.attempts {
            if a.a.state == "running" {
                self.register(&n, plan, &a);
                grace_until.insert(a.a.index, started + grace.as_millis() as i64);
            }
        }
        let mut seen: HashMap<u32, u64> = HashMap::new();
        let mut last_usage_ms = 0i64;
        let mut stopped = false;
        // Attempts being finished (commit, checks, eval: slow), in the background
        // while this loop keeps watching the others.
        let mut finishing = Finishing::default();
        loop {
            finishing.collect(self, id);
            // Attempts that end this round: halted at once, finished together after.
            let mut ending: Vec<(u32, End, Option<String>)> = vec![];
            let now = now_ms();
            let e = self.explore_row(id)?;
            let stop_now = should_stop();
            stopped |= stop_now;
            let used_ms: i64 = e
                .attempts
                .iter()
                .map(|a| match (a.a.state.as_str(), a.a.started_ms) {
                    ("running", Some(s)) => a.used_ms + (now - s).max(0),
                    _ => a.used_ms,
                })
                .sum();
            let out_of_total = total_ms.is_some_and(|t| used_ms >= t);
            let check_usage = now - last_usage_ms >= 60_000;
            if check_usage {
                last_usage_ms = now;
            }
            for a in &e.attempts {
                let index = a.a.index;
                match a.a.state.as_str() {
                    "waiting" if finishing.has(index) => {}
                    "waiting" => {
                        use styr_core::usage::{StartChoice, StartState};
                        let mut queued = None;
                        let mut substitute = None;
                        let mut ladder_queue = None;
                        let skip = if stop_now || out_of_total {
                            let key = a.ladder_retry.as_ref().map_or_else(
                                || format!("night-{id}-{index}"),
                                |r| format!("ladder-{}", r.previous),
                            );
                            let _ = self.decide_start(&key, None, StartChoice::Cancel, now);
                            Some(if stop_now {
                                "the night stopped before it started".to_owned()
                            } else {
                                "the night's total budget was used up".to_owned()
                            })
                        } else if let Some(retry) = &a.ladder_retry {
                            match self.claim_ladder_start(
                                &retry.previous,
                                a.a.agent,
                                true,
                                self.explore.launcher.get().is_some(),
                                share,
                            ) {
                                Ok(Some(key)) => {
                                    ladder_queue = Some(key);
                                    substitute = Some((
                                        a.a.agent,
                                        String::new(),
                                        Some((a.a.agent, retry.choice.clone())),
                                    ));
                                    None
                                }
                                Ok(None) => continue,
                                Err(e) => Some(format!("ladder retry not started: {e:#}")),
                            }
                        } else {
                            let routed = self.attempt_route(plan, a)?;
                            let (d, id, title, rec, queue_route) = (
                                self.clone(),
                                id.to_owned(),
                                n.title.clone(),
                                a.clone(),
                                routed.clone(),
                            );
                            queued = tokio::task::spawn_blocking(move || {
                                d.usage_for_attempt(&id, &title, &rec, &queue_route)
                            })
                            .await??;
                            match queued.as_ref() {
                                Some(start) if start.state == StartState::Ready => {
                                    substitute = self.claim_night_start(&start.id)?;
                                    if substitute.is_none() {
                                        continue;
                                    }
                                    None
                                }
                                Some(start)
                                    if start.state.pending()
                                        || start.state == StartState::Launching =>
                                {
                                    continue;
                                }
                                Some(start) => Some(
                                    start
                                        .note
                                        .clone()
                                        .unwrap_or_else(|| "queued start ended".into()),
                                ),
                                None => {
                                    let why = self
                                        .agent_near(routed.0, share, true)
                                        .map(|w| format!("skipped: {w}"));
                                    // Use the same rule for checking usage and launching.
                                    substitute = Some((routed.0, String::new(), Some(routed)));
                                    why
                                }
                            }
                        };
                        if let Some(why) = skip {
                            self.update_attempt(id, index, |a| {
                                a.a.state = "skipped".into();
                                a.a.note = Some(why);
                                a.a.outcome = Some("dead_end".into());
                                a.a.progress = 1.0;
                            })?;
                            continue;
                        }
                        let (d, row, p, rec) = (self.clone(), n.clone(), plan.clone(), a.clone());
                        // Waiting attempts either claimed a queued decision or made
                        // a fresh decision above. Do not consult an edited rule again.
                        let actual = substitute.as_ref().context("no routing decision")?.0;
                        let launched = tokio::task::spawn_blocking(move || {
                            d.launch_attempt(
                                &row,
                                &p,
                                &rec,
                                substitute.as_ref().map(|(agent, why, routed)| {
                                    (*agent, why.as_str(), routed.as_ref())
                                }),
                            )
                        })
                        .await?;
                        if let Some(key) = ladder_queue
                            .as_deref()
                            .or_else(|| queued.as_ref().map(|s| s.id.as_str()))
                        {
                            let result = launched
                                .as_ref()
                                .map(|(session, ..)| session.clone())
                                .map_err(|error| anyhow::anyhow!("{error:#}"));
                            self.complete_usage_start(key, now_ms(), result)?;
                        }
                        match launched {
                            Ok((session, branch, tree, base_commit)) => {
                                seen.remove(&index);
                                grace_until.remove(&index);
                                let at = if plan.ladder {
                                    self.summary(&session)?
                                        .map_or_else(now_ms, |s| s.created_ms)
                                } else {
                                    now_ms()
                                };
                                self.update_attempt(id, index, |a| {
                                    a.a.state = "running".into();
                                    if a.ladder_retry.is_some() {
                                        a.a.note = None;
                                    }
                                    a.a.agent = actual;
                                    a.a.session = Some(session.to_string());
                                    a.a.branch = Some(branch);
                                    a.a.started_ms = Some(at);
                                    a.worktree = Some(tree.to_string_lossy().into_owned());
                                    a.base_commit = base_commit;
                                })?;
                                let a = self
                                    .explore_row(id)?
                                    .attempts
                                    .into_iter()
                                    .find(|x| x.a.index == index);
                                if let Some(a) = a {
                                    self.register(&n, plan, &a);
                                }
                                tracing::info!(night = %id, attempt = index, %session, "explore attempt started");
                            }
                            Err(err) => {
                                tracing::warn!(night = %id, attempt = index, "explore attempt couldn't start: {err:#}");
                                self.update_attempt(id, index, |a| {
                                    a.a.state = "failed".into();
                                    a.a.note = Some(format!(
                                        "it couldn't start: {}",
                                        one_line(&format!("{err:#}"), 160)
                                    ));
                                    a.a.outcome = Some("dead_end".into());
                                    a.a.progress = 1.0;
                                    a.a.finished_ms = Some(now_ms());
                                })?;
                            }
                        }
                    }
                    "running" if finishing.has(index) => {}
                    "running" => {
                        let Some(session) = a.a.session.as_deref().map(SessionId::from) else {
                            ending.push((index, End::NotStarted("no session".into()), None));
                            continue;
                        };
                        let since = a.a.started_ms.unwrap_or(now);
                        let cursor = seen.entry(index).or_insert(0);
                        let unanswered = self.answer_open_requests(&session, cursor).await.err();
                        let mut end = self.job_end_so_far(&session, since);
                        let mut note = None;
                        if end.is_none()
                            && let Some(m) = unanswered
                        {
                            end = Some(End::Budget);
                            note = Some(format!("stopped: {m}"));
                        }
                        if end.is_none() && grace_until.get(&index).is_some_and(|t| now >= *t) {
                            grace_until.remove(&index);
                            if !self.attempt_alive(&session) {
                                end = Some(End::Gone);
                            }
                        }
                        if end.is_none() && a.used_ms + now - since >= a.a.minutes as i64 * 60_000 {
                            end = Some(End::Budget);
                            note = Some(format!("stopped at its {} minutes", a.a.minutes));
                        }
                        if end.is_none() && out_of_total {
                            end = Some(End::Budget);
                            note = Some("stopped: the night's total budget was used up".into());
                        }
                        if end.is_none() && stop_now {
                            end = Some(End::Budget);
                            note = Some("stopped with the night".into());
                        }
                        if end.is_none()
                            && check_usage
                            && let Some(w) = self.agent_near(a.a.agent, share, false)
                        {
                            end = Some(End::Budget);
                            note = Some(format!("stopped: {w}"));
                        }
                        if end.is_none()
                            && plan.ladder
                            && self.ladder_history(&session).is_some()
                            && let Some(reason) =
                                self.ladder_problem(&session, since, now, plan.ladder_stuck_minutes)
                        {
                            end = Some(End::Stuck(reason));
                        }
                        if let Some(end) = end {
                            self.halt_attempt(&session, matches!(end, End::Budget | End::Stuck(_)));
                            ending.push((index, end, note));
                        }
                    }
                    _ => {}
                }
            }
            for (index, end, note) in ending {
                finishing.start(self, &n, plan, index, end, note);
            }
            let e = self.explore_row(id)?;
            if finishing.is_empty() && e.attempts.iter().all(|a| ended(&a.a.state)) {
                break;
            }
            tokio::time::sleep(poll).await;
        }
        self.update_night(id, |n| stage(n, "explore", false))?;
        Ok(stopped)
    }

    /// The project's checks (as configured in the user's folder, not as the
    /// attempt may have changed them) in the attempt's worktree, jailed.
    pub(crate) fn night_checks(
        &self,
        folder: &Path,
        tree: &Path,
    ) -> Option<styr_core::jobs::JobChecks> {
        use styr_core::checks::ChecksState;
        let target = self.night_target(tree);
        let jail = match super::sandbox::Jail::with_target(tree, target.as_deref()) {
            Ok(j) => j,
            Err(e) => {
                return Some(styr_core::jobs::JobChecks {
                    state: ChecksState::Error,
                    summary: format!("couldn't run confined: {e:#}"),
                });
            }
        };
        let w = jail.wrap();
        let inner = self.checks.shell();
        let shell = super::super::checks::Shell {
            prefix: w.prefix,
            env: w.env,
            preamble: w.preamble,
            ..inner
        };
        let (mut c, tail) = self.checks_in_with_tail(tree, folder, &shell)?;
        // A failure the jail caused isn't the attempt's.
        if matches!(c.state, ChecksState::Failed | ChecksState::Error)
            && let Some(line) = super::sandbox::blocked_by_jail(&tail)
        {
            c.state = ChecksState::Error;
            c.summary = format!(
                "couldn't run confined (the sandbox refused: {line}); {}",
                c.summary
            );
        }
        Some(c)
    }

    /// The plan's eval for an attempt, jailed. When the attempt changed a file the
    /// command names, it runs in a scratch checkout of the attempt with the base's
    /// copies of those files: (numbers, what it changed).
    fn attempt_eval(
        &self,
        n: &NightRow,
        index: u32,
        cmd: &str,
        branch: &str,
        base_commit: &str,
        tree: &Path,
    ) -> (
        std::result::Result<BTreeMap<String, f64>, String>,
        Option<String>,
    ) {
        let folder = Path::new(&n.folder);
        let named = eval_paths(folder, base_commit, cmd);
        let changed: Vec<String> = git(
            folder,
            &[
                "diff",
                "--name-only",
                base_commit,
                &format!("refs/heads/{branch}"),
            ],
        )
        .unwrap_or_default()
        .lines()
        .filter(|f| {
            named
                .iter()
                .any(|p| f == p || f.starts_with(&format!("{p}/")))
        })
        .map(str::to_owned)
        .collect();
        if changed.is_empty() {
            return (
                run_eval(tree, cmd, self.night_target(tree).as_deref()),
                None,
            );
        }
        let what = format!(
            "{}{}",
            changed
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            if changed.len() > 3 { ", …" } else { "" }
        );
        let Ok(dir) = self.nights_dir().map(|d| {
            d.join(&n.id)
                .join("checkouts")
                .join(format!("eval-{}", index + 1))
        }) else {
            return (Err("no folder for the eval".into()), Some(what));
        };
        let _ = std::fs::create_dir_all(dir.parent().unwrap_or(&dir));
        let res = (|| -> std::result::Result<BTreeMap<String, f64>, String> {
            git(
                folder,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    "--force",
                    &dir.to_string_lossy(),
                    &format!("refs/heads/{branch}"),
                ],
            )
            .map_err(|e| format!("{e:#}"))?;
            for p in &named {
                // The base's copy; files the attempt added under it go too.
                let _ = git(
                    &dir,
                    &["rm", "-r", "-q", "--cached", "--ignore-unmatch", "--", p],
                );
                let _ = std::fs::remove_dir_all(dir.join(p));
                let _ = std::fs::remove_file(dir.join(p));
                git(&dir, &["checkout", base_commit, "--", p]).map_err(|e| format!("{e:#}"))?;
            }
            run_eval(&dir, cmd, None)
        })();
        let _ = git(
            folder,
            &["worktree", "remove", "--force", &dir.to_string_lossy()],
        );
        let _ = std::fs::remove_dir_all(&dir);
        (res, Some(what))
    }

    /// The plan's eval on the base, in a scratch checkout (blocking).
    fn base_eval(&self, n: &NightRow, cmd: &str, commit: &str) -> BTreeMap<String, f64> {
        let Ok(dir) = self
            .nights_dir()
            .map(|d| d.join(&n.id).join("checkouts").join("base"))
        else {
            return BTreeMap::new();
        };
        let folder = Path::new(&n.folder);
        let _ = std::fs::create_dir_all(dir.parent().unwrap_or(&dir));
        if git(
            folder,
            &[
                "worktree",
                "add",
                "--detach",
                "--force",
                &dir.to_string_lossy(),
                commit,
            ],
        )
        .is_err()
        {
            return BTreeMap::new();
        }
        let m = run_eval(&dir, cmd, None).unwrap_or_default();
        let _ = git(
            folder,
            &["worktree", "remove", "--force", &dir.to_string_lossy()],
        );
        let _ = std::fs::remove_dir_all(&dir);
        m
    }

    /// Build, store and save the notebook, push it, and end the night.
    pub(super) async fn write_notebook(self: &Arc<Self>, id: &str, stopped: bool) -> Result<()> {
        let n = self.update_night(id, |n| {
            n.state = NightState::Analysing;
            stage(n, "notebook", true);
            if stopped && n.error.is_none() {
                n.error = Some(match n.stop_at_ms {
                    Some(_) => "Stopped at the plan's stop time.".into(),
                    None => "Stopped.".into(),
                });
            }
        })?;
        let plan = Plan::parse(&n.plan_yaml)?;
        let d = self.clone();
        let row = n.clone();
        let (md, nb) = tokio::task::spawn_blocking(move || -> Result<(String, NightNotebook)> {
            let mut e = d.explore_row(&row.id)?;
            if let Some(cmd) = plan.eval.as_deref()
                && e.base_eval.is_empty()
                && e.attempts.iter().any(|a| !a.eval.is_empty())
                && let Some(commit) = e.attempts.first().map(|a| a.base_commit.clone())
            {
                e.base_eval = d.base_eval(&row, cmd, &commit);
            }
            let answers = d.lock().store.unattended(&row.id)?;
            let nb = build_notebook(&row.name, &e.attempts, &e.base_eval, &answers);
            // Build folders are big: once an attempt's checks are recorded, Apply
            // goes by them (and builds afresh only if the branch moves).
            for a in &e.attempts {
                if a.checks_state.is_some()
                    && let Some(t) = &a.worktree
                {
                    d.forget_build(Path::new(t));
                }
            }
            d.sweep_builds(BUILDS_KEPT);
            let names: HashMap<String, String> = {
                let g = d.lock();
                nb.leads
                    .iter()
                    .flat_map(|l| l.result_ids.iter())
                    .filter_map(|r| Some((r.clone(), g.store.result(r).ok()??.name)))
                    .collect()
            };
            let md = notebook_markdown(&row, &plan, &nb, &e.attempts, &names, stopped);
            e.notebook = Some(nb.clone());
            d.lock().store.save_explore(&e)?;
            Ok((md, nb))
        })
        .await??;
        let result_id = self.save_notebook(&n, &md, &nb.headline)?;
        let n = self.update_night(id, |n| {
            n.report_md = Some(md.clone());
            n.report_result_id = Some(result_id);
            stage(n, "notebook", false);
            n.state = if stopped {
                NightState::Stopped
            } else {
                NightState::Reported
            };
            n.finished_ms = Some(now_ms());
        })?;
        tracing::info!(night = %id, "{}", nb.headline);
        self.notify_explore(&n, nb.headline.clone());
        let _ = self.bus.send(super::super::BusMsg::IdeasChanged);
        Ok(())
    }

    fn save_notebook(&self, n: &NightRow, md: &str, headline: &str) -> Result<String> {
        let folder = Path::new(&n.folder);
        let v = ResultVersion {
            version: 0,
            sha256: String::new(),
            bytes: 0,
            mime: "text/markdown".into(),
            session: format!("night:{}", n.id),
            agent: "styrd".into(),
            session_title: Some(format!("Night run: {}", n.title)),
            machine: Self::host_name(),
            created_ms: now_ms(),
            caption: Some(format!("{headline} (exploratory)")),
            command: None,
            guessed: false,
            inputs: vec![ResultInput {
                path: format!(".styrman/nights/{}.yaml (locked)", n.name),
                sha256: Some(n.plan_sha256.clone()),
                bytes: Some(n.plan_yaml.len() as u64),
            }],
            code: None,
        };
        let rec = self.record_made_result(
            folder,
            &format!(".styrman/nights/{}.notebook.md", n.name),
            md.as_bytes(),
            v,
        )?;
        if let Ok(dir) = self.nights_dir().map(|d| d.join(&n.id)) {
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(dir.join("notebook.md"), md);
        }
        Ok(rec.id)
    }

    fn notify_explore(self: &Arc<Self>, n: &NightRow, body: String) {
        let note = Notification {
            title: match n.state {
                NightState::Stopped => "Night run stopped".into(),
                _ => "Night notebook ready".into(),
            },
            body,
            session: None,
            category: Some("NIGHT"),
            collapse_id: Some(format!("night-{}", n.id)),
            request: Some(format!("night-{}", n.id)),
        };
        let d = self.clone();
        tokio::spawn(async move {
            d.push_to_devices(&note, false).await;
        });
    }

    // ------------------------------------------------------------ lead actions

    fn lead_attempt(&self, n: &NightRow, lead: u32, dead_end: bool) -> Result<(ExploreRow, u32)> {
        if n.kind != NightKind::Explore {
            bail!(
                "night {} is a confirm night; it has variants, not leads",
                n.name
            );
        }
        let e = self.explore_row(&n.id)?;
        let nb = e.notebook.as_ref().with_context(|| {
            format!(
                "night {} has no notebook yet ({})",
                n.name,
                n.state.as_str()
            )
        })?;
        let attempt = if dead_end {
            nb.dead_ends
                .get(lead as usize)
                .map(|d| d.attempt)
                .with_context(|| format!("night {} has no dead end {}", n.name, lead + 1))?
        } else {
            nb.leads
                .get(lead as usize)
                .map(|l| l.attempt)
                .with_context(|| format!("night {} has no lead {}", n.name, lead + 1))?
        };
        Ok((e, attempt))
    }

    /// "Confirm tonight": a draft confirm plan with the lead's branch as a variant
    /// against the base, written next to the night's plan. Not locked or started.
    pub(crate) fn night_confirm(&self, id: &str, lead: u32) -> Result<ConfirmDraft> {
        let n = self.night_by_id(id)?;
        let (e, _) = self.lead_attempt(&n, lead, false)?;
        let nb = e.notebook.as_ref().context("no notebook")?;
        let l = &nb.leads[lead as usize];
        let branch = l
            .branch
            .as_deref()
            .context("this lead has no branch to confirm")?;
        let folder = Path::new(&n.folder);
        if branch_tip(folder, branch).is_err() {
            bail!("the lead's branch {branch} is gone (applied or discarded)");
        }
        let base = e
            .attempts
            .iter()
            .find(|a| a.a.index == l.attempt)
            .map_or_else(|| "main".to_owned(), |a| a.base.clone());
        let plan = Plan::parse(&n.plan_yaml)?;
        let yaml = confirm_plan(&n.name, lead as usize + 1, l, &base, plan.eval.as_deref());
        let dir = folder.join(".styrman").join("nights");
        std::fs::create_dir_all(&dir)?;
        let stem = format!("{}-lead-{}", n.name, lead + 1);
        let mut name = stem.clone();
        let mut k = 2;
        while dir.join(format!("{name}.yaml")).exists() || dir.join(format!("{name}.yml")).exists()
        {
            name = format!("{stem}-{k}");
            k += 1;
        }
        let path = dir.join(format!("{name}.yaml"));
        std::fs::write(&path, &yaml)?;
        tracing::info!(night = %n.id, lead, path = %path.display(), "draft confirm plan written");
        Ok(ConfirmDraft {
            name,
            plan_yaml: yaml,
            path: path.to_string_lossy().into_owned(),
        })
    }

    /// Apply or discard a lead's (or dead end's) branch, by the own-branch rules.
    /// An idea is marked done only when its branch is applied.
    #[cfg(test)]
    pub(crate) fn night_lead(
        &self,
        id: &str,
        lead: u32,
        action: LeadAction,
        dead_end: bool,
        phone: Option<Option<&crate::policy::Person>>,
    ) -> Result<LeadResult> {
        self.night_lead_step(id, lead, action, dead_end, phone, None, false)
    }

    pub(crate) async fn night_lead_tiered(
        self: &std::sync::Arc<Self>,
        id: &str,
        lead: u32,
        action: LeadAction,
        dead_end: bool,
        phone: Option<Option<&crate::policy::Person>>,
    ) -> Result<LeadResult> {
        let phone = phone.map(|person| person.cloned());
        let actor = phone
            .as_ref()
            .and_then(|p| p.as_ref())
            .map(|p| p.id.clone());
        let parent = self
            .lock()
            .store
            .meta(&format!(
                "{}{id}",
                crate::store::night_store::NIGHT_STARTER_KEY
            ))?
            .map(SessionId::new);
        let id = id.to_owned();
        let daemon = self.clone();
        self.apply_with_review(actor, parent, move |review, resume| {
            daemon.night_lead_step(
                &id,
                lead,
                action,
                dead_end,
                phone.as_ref().map(|p| p.as_ref()),
                Some(review),
                resume,
            )
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    fn night_lead_step(
        &self,
        id: &str,
        lead: u32,
        action: LeadAction,
        dead_end: bool,
        phone: Option<Option<&crate::policy::Person>>,
        review: Option<&crate::daemon::session_branches::BranchReviewer<'_>>,
        resume_review: bool,
    ) -> Result<LeadResult> {
        let n = self.night_by_id(id)?;
        let (e, attempt) = self.lead_attempt(&n, lead, dead_end)?;
        let a = e
            .attempts
            .iter()
            .find(|a| a.a.index == attempt)
            .context("no such attempt")?;
        if a.review
            .as_deref()
            .is_some_and(|r| r == "applied" || r == "discarded")
        {
            bail!(
                "that branch was already {}",
                a.review.as_deref().unwrap_or("")
            );
        }
        let session =
            a.a.session
                .as_deref()
                .map(SessionId::from)
                .context("that attempt never started")?;
        let res = self.review_session_branch_step(
            &session,
            match action {
                LeadAction::Apply => BranchAction::Apply,
                LeadAction::Discard => BranchAction::Discard,
            },
            phone,
            &night_files(Path::new(&n.folder), &n.name),
            review,
            resume_review,
        )?;
        if res.branch.review.is_some()
            && let Some(t) = &a.worktree
        {
            self.forget_build(Path::new(t));
        }
        let review = review_word(res.branch.review);
        let idea = a.a.idea_id.clone();
        self.update_explore(&n.id, |e| {
            if let Some(a) = e.attempts.iter_mut().find(|a| a.a.index == attempt) {
                a.review = review.clone().or(a.review.take());
                if review.as_deref() == Some("discarded") {
                    a.a.branch = None;
                }
            }
            if let Some(nb) = e.notebook.as_mut() {
                for l in nb.leads.iter_mut().filter(|l| l.attempt == attempt) {
                    l.review = review.clone().or(l.review.take());
                    if review.as_deref() == Some("discarded") {
                        l.branch = None;
                    }
                }
                for d in nb.dead_ends.iter_mut().filter(|d| d.attempt == attempt) {
                    d.review = review.clone().or(d.review.take());
                    if review.as_deref() == Some("discarded") {
                        d.branch = None;
                    }
                }
            }
        })?;
        if review.as_deref() == Some("applied")
            && let Some(idea) = idea
            && self.lock().store.delete_idea(&idea).unwrap_or(false)
        {
            tracing::info!(night = %n.id, %idea, "idea done: its night branch was applied");
        }
        let _ = self.bus.send(super::super::BusMsg::IdeasChanged);
        Ok(LeadResult {
            message: res.message,
            night: self.full_detail(&self.night_row(&n.id)?),
        })
    }

    /// "tried 9 Dec, branch ready" for each idea a night attempted (its latest try).
    pub(crate) fn idea_tries(&self) -> HashMap<String, String> {
        let all = self.lock().store.all_explore_attempts().unwrap_or_default();
        let mut latest: HashMap<String, AttemptRecord> = HashMap::new();
        for (_, a) in all {
            let Some(idea) = a.a.idea_id.clone() else {
                continue;
            };
            if a.a.state == "waiting" {
                continue;
            }
            let newer = latest
                .get(&idea)
                .is_none_or(|b| a.a.started_ms.unwrap_or(0) >= b.a.started_ms.unwrap_or(0));
            if newer {
                latest.insert(idea, a);
            }
        }
        latest
            .into_iter()
            .map(|(idea, a)| {
                let when =
                    a.a.started_ms
                        .or(a.a.finished_ms)
                        .map(day)
                        .unwrap_or_default();
                let what = match (
                    a.a.state.as_str(),
                    a.a.outcome.as_deref(),
                    a.review.as_deref(),
                ) {
                    ("running", _, _) => "being tried tonight",
                    ("skipped", _, _) => "skipped",
                    (_, _, Some("kept")) => "branch kept",
                    (_, _, Some("discarded")) => "discarded",
                    (_, _, Some("applied")) => "applied",
                    (_, Some("lead"), _) if a.a.branch.is_some() => "branch ready",
                    (_, Some("lead"), _) => "a lead",
                    _ => "dead end",
                };
                (idea, format!("tried {when}, {what}"))
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "night_explore_tests.rs"]
mod tests;

/// Attempts being finished in the background (each its own blocking task). An
/// attempt whose finishing fails or panics is marked failed.
#[derive(Default)]
struct Finishing {
    set: tokio::task::JoinSet<(u32, Result<()>)>,
    which: HashMap<tokio::task::Id, u32>,
}

impl Finishing {
    fn has(&self, index: u32) -> bool {
        self.which.values().any(|i| *i == index)
    }

    fn is_empty(&self) -> bool {
        self.which.is_empty()
    }

    fn start(
        &mut self,
        d: &Arc<Daemon>,
        n: &NightRow,
        plan: &Plan,
        index: u32,
        end: End,
        note: Option<String>,
    ) {
        if self.has(index) {
            return;
        }
        let (d, row, p) = (d.clone(), n.clone(), plan.clone());
        let h = self
            .set
            .spawn_blocking(move || (index, d.finish_attempt(&row, &p, index, end, note)));
        self.which.insert(h.id(), index);
    }

    /// Note the ones that are done.
    fn collect(&mut self, d: &Daemon, night: &str) {
        while let Some(r) = self.set.try_join_next_with_id() {
            let (index, err) = match r {
                Ok((tid, (i, res))) => {
                    self.which.remove(&tid);
                    (Some(i), res.err().map(|e| format!("{e:#}")))
                }
                Err(e) => (
                    self.which.remove(&e.id()),
                    Some(format!("finishing it stopped: {e}")),
                ),
            };
            let Some(index) = index else { continue };
            if let Some(e) = err {
                tracing::warn!(night = %night, attempt = index, "finishing an attempt: {e}");
                let _ = d.update_attempt(night, index, |a| {
                    a.a.state = "failed".into();
                    a.a.note.get_or_insert(e);
                    a.a.outcome = Some("dead_end".into());
                    a.a.progress = 1.0;
                    a.a.finished_ms = Some(now_ms());
                });
            }
            tracing::info!(night = %night, attempt = index, "explore attempt ended");
        }
    }
}
