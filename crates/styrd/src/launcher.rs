//! Starting a new session from the phone: pick a folder in your home directory and an
//! agent, and Styrman opens a new cmux tab there running that agent (through the same
//! `~/.styrman/bin` routing as when you type it), already shared with the phone.
//!
//! Only `claude`, `codex` or `agy` can be started, only in a folder inside your home
//! directory, and the agent asks for approvals exactly as it would at the keyboard.

use crate::daemon::Daemon;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use styr_core::event::{EventKind, EventSource};
use styr_core::ids::{AgentKind, DeviceId, SessionId};
use styr_core::phone::{FolderEntry, FolderListing};
use styr_core::size::SizeChoice;

/// The phone's first message waits at most this long for the agent to start.
pub(crate) const START_GRACE: Duration = Duration::from_secs(90);
pub(crate) type TerminalOpener = fn(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str>;

const MAX_ENTRIES: usize = 400;
const MAX_RECENT: usize = 12;
const MAX_FILES: usize = 200;

pub(crate) fn home() -> Result<PathBuf> {
    let h = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(std::fs::canonicalize(h)?)
}

/// `path` as a real directory inside the home directory (symlinks resolved).
pub fn inside_home(path: &Path) -> Result<PathBuf> {
    let home = home()?;
    let real =
        std::fs::canonicalize(path).with_context(|| format!("{} doesn't exist", path.display()))?;
    if !real.starts_with(&home) {
        bail!("only folders inside your home directory can be used");
    }
    if !real.is_dir() {
        bail!("{} isn't a folder", real.display());
    }
    Ok(real)
}

/// A folder name typed on the phone: one plain path component.
pub fn valid_folder_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() || name.len() > 100 {
        bail!("give the folder a name (up to 100 characters)");
    }
    if name.contains('/') || name.contains('\0') || name.starts_with('.') {
        bail!("a folder name can't contain '/' or start with '.'");
    }
    Ok(name)
}

/// The checked-out branch of a git repository at `dir` (from .git/HEAD).
fn git_branch(dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(dir.join(".git/HEAD")).ok()?;
    let head = head.trim();
    Some(match head.strip_prefix("ref: refs/heads/") {
        Some(b) => b.to_owned(),
        None => format!("detached at {}", head.chars().take(7).collect::<String>()),
    })
}

/// The agents `styr setup` routed through Styrman (it only does so when installed).
pub fn launchable_agents() -> Vec<AgentKind> {
    // Unit tests use fake launchers; never inspect the real Styrman bin directory.
    if cfg!(test) {
        return styr_core::size::SIZED_AGENTS.to_vec();
    }
    if launches_off() {
        return vec![];
    }
    let Ok(home) = home() else { return vec![] };
    [
        (AgentKind::Claude, "claude"),
        (AgentKind::Codex, "codex"),
        (AgentKind::Antigravity, "agy"),
    ]
    .into_iter()
    .filter(|(_, bin)| home.join(".styrman/bin").join(bin).exists())
    .map(|(a, _)| a)
    .collect()
}

/// `STYR_NO_LAUNCH=1`: this daemon starts no agent, terminal or shell (the crash
/// rehearsal's fake daemon, where random taps reach Start session and the like).
pub fn launches_off() -> bool {
    std::env::var("STYR_NO_LAUNCH").as_deref() == Ok("1")
}

fn command_name(agent: AgentKind) -> Option<&'static str> {
    match agent {
        AgentKind::Claude => Some("claude"),
        AgentKind::Codex => Some("codex"),
        AgentKind::Antigravity => Some("agy"),
        AgentKind::Pty => None,
    }
}

pub(crate) fn resume_command(agent: AgentKind, native: &str, mode: Option<&str>) -> Result<String> {
    anyhow::ensure!(
        !native.starts_with("launch:"),
        "This session doesn't have a conversation to resume yet."
    );
    anyhow::ensure!(
        !native.is_empty()
            && native.len() <= 128
            && !native.starts_with('-')
            && native
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)),
        "This session has an invalid conversation id."
    );
    let command = match agent {
        AgentKind::Claude => {
            let mut command = format!("styr claude --resume {native}");
            if let Some(mode) = mode.filter(|m| crate::terminals::MODES.contains(m)) {
                command.push_str(&format!(" --permission-mode {mode}"));
            }
            command
        }
        AgentKind::Codex => format!("styr codex resume {native}"),
        AgentKind::Antigravity => format!("styr agy --conversation={native}"),
        AgentKind::Pty => bail!("This agent can't be reopened from the phone."),
    };
    Ok(command)
}

/// cmux (a Mac app); never on Linux, where sessions run in tmux.
fn cmux_bin() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let app = PathBuf::from("/Applications/cmux.app/Contents/Resources/bin/cmux");
    if app.exists() {
        return Some(app);
    }
    std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join("cmux"))
            .find(|c| c.exists())
    })
}

pub(crate) fn random_hex() -> String {
    let mut b = [0u8; 8];
    rand::fill(&mut b);
    hex::encode(b)
}

pub(crate) fn folder_entries(dir: &Path, hide_library: bool) -> Result<Vec<FolderEntry>> {
    let mut entries: Vec<FolderEntry> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            // Hidden folders and macOS's own (Library) are noise in a picker.
            if name.starts_with('.') || (hide_library && name == "Library") {
                return None;
            }
            let path = e.path();
            Some(FolderEntry {
                is_repo: path.join(".git").exists(),
                path: path.to_string_lossy().into_owned(),
                name,
            })
        })
        .collect();
    entries.sort_by_key(|e| e.name.to_lowercase());
    entries.truncate(MAX_ENTRIES);
    Ok(entries)
}

impl Daemon {
    /// Advisory preview of the checkout that a non-isolated phone launch would use.
    pub(crate) fn launch_checkout_peers(
        &self,
        device: &str,
        cwd: &str,
    ) -> Result<Vec<styr_core::ipc::CheckoutPeer>> {
        self.checkout_peers_for_cwd(device, Path::new(cwd))
    }

    /// Folders for the phone's picker: subfolders of `path` (default: home), plus the
    /// folders recent sessions ran in.
    pub fn list_folders(&self, path: Option<&str>) -> Result<FolderListing> {
        let home = home()?;
        let dir = match path {
            Some(p) if !p.is_empty() => inside_home(Path::new(p))?,
            _ => home.clone(),
        };
        let mut files: Vec<String> = std::fs::read_dir(&dir)?
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| !t.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect();
        files.sort_by_key(|n| n.to_lowercase());
        let more_files = files.len() > MAX_FILES;
        files.truncate(MAX_FILES);
        let entries = folder_entries(&dir, dir == home)?;
        let mut recent: Vec<String> = Vec::new();
        for s in self.summaries(true)? {
            let Some(cwd) = s.cwd else { continue };
            let Ok(real) = inside_home(&cwd) else {
                continue;
            };
            let real = real.to_string_lossy().into_owned();
            if !recent.contains(&real) {
                recent.push(real);
            }
            if recent.len() == MAX_RECENT {
                break;
            }
        }
        Ok(FolderListing {
            path: dir.to_string_lossy().into_owned(),
            parent: (dir != home)
                .then(|| dir.parent().map(|p| p.to_string_lossy().into_owned()))
                .flatten(),
            home: home.to_string_lossy().into_owned(),
            git_branch: git_branch(&dir),
            entries,
            recent,
            agents: launchable_agents(),
            files,
            more_files,
        })
    }

    /// Make a new folder inside `parent` and list it.
    pub fn create_folder(&self, parent: &str, name: &str) -> Result<FolderListing> {
        let parent = inside_home(Path::new(parent))?;
        let name = valid_folder_name(name)?;
        let path = parent.join(name);
        if path.exists() {
            bail!("“{name}” already exists there");
        }
        std::fs::create_dir(&path)
            .with_context(|| format!("couldn't create {}", path.display()))?;
        tracing::info!(path = %path.display(), "folder created from the phone");
        self.list_folders(Some(&path.to_string_lossy()))
    }

    /// Open a new terminal in `cwd` running `agent` (see `open_terminal`), shared with
    /// the phone. Returns the
    /// session (a placeholder until the agent's first hook adopts it). `prompt` is
    /// typed into the agent once it's ready for input.
    ///
    /// Records `sessions.started_by` before sharing or launching; in team mode, fails
    /// closed (launching nothing) if the owner cannot be recorded.
    pub fn start_session(
        self: &Arc<Self>,
        agent: AgentKind,
        cwd: &str,
        prompt: Option<String>,
        device: DeviceId,
        started_by: Option<&str>,
        size: Option<SizeChoice>,
    ) -> Result<SessionId> {
        if !launchable_agents().contains(&agent) {
            bail!("{} isn't set up on the machine (run `styr setup`)", agent);
        }
        self.start_session_with(
            agent,
            cwd,
            prompt,
            device,
            None,
            started_by,
            size,
            open_terminal,
        )
    }

    /// `start_session`, as a new tab in cmux workspace `workspace` when given (an
    /// agent's `styr new`: the new agent opens beside it, like ⌘T, not ⌘N).
    pub fn start_session_in(
        self: &Arc<Self>,
        agent: AgentKind,
        cwd: &str,
        prompt: Option<String>,
        device: DeviceId,
        workspace: Option<&str>,
        size: Option<SizeChoice>,
    ) -> Result<SessionId> {
        if !launchable_agents().contains(&agent) {
            bail!("{} isn't set up on the machine (run `styr setup`)", agent);
        }
        self.start_session_with(
            agent,
            cwd,
            prompt,
            device,
            workspace,
            None,
            size,
            open_terminal,
        )
    }

    pub(crate) fn start_session_with<F>(
        self: &Arc<Self>,
        agent: AgentKind,
        cwd: &str,
        prompt: Option<String>,
        device: DeviceId,
        workspace: Option<&str>,
        started_by: Option<&str>,
        size: Option<SizeChoice>,
        open: F,
    ) -> Result<SessionId>
    where
        F: FnOnce(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str>,
    {
        let cwd = inside_home(Path::new(cwd))?;
        self.launch_at(
            agent, cwd, prompt, device, workspace, started_by, size, open,
        )
    }

    pub(crate) fn launch_at<F>(
        self: &Arc<Self>,
        agent: AgentKind,
        cwd: PathBuf,
        prompt: Option<String>,
        device: DeviceId,
        workspace: Option<&str>,
        started_by: Option<&str>,
        size: Option<SizeChoice>,
        open: F,
    ) -> Result<SessionId>
    where
        F: FnOnce(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str>,
    {
        self.launch_at_with_id(
            agent,
            cwd,
            prompt,
            device,
            workspace,
            started_by,
            random_hex(),
            size,
            None,
            None,
            false,
            open,
        )
    }

    pub(crate) fn launch_at_with_id<F>(
        self: &Arc<Self>,
        agent: AgentKind,
        cwd: PathBuf,
        prompt: Option<String>,
        device: DeviceId,
        workspace: Option<&str>,
        started_by: Option<&str>,
        launch: String,
        size: Option<SizeChoice>,
        form: Option<styr_core::forms::FormSubmission>,
        area: Option<&str>,
        include_handoffs: bool,
        open: F,
    ) -> Result<SessionId>
    where
        F: FnOnce(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str>,
    {
        self.launch_at_with_role(
            agent, cwd, prompt, device, workspace, started_by, launch, size, form, area,
            include_handoffs, None, None, open,
        )
    }

    pub(crate) fn launch_at_with_role<F>(
        self: &Arc<Self>,
        agent: AgentKind,
        cwd: PathBuf,
        prompt: Option<String>,
        device: DeviceId,
        workspace: Option<&str>,
        started_by: Option<&str>,
        launch: String,
        size: Option<SizeChoice>,
        form: Option<styr_core::forms::FormSubmission>,
        area: Option<&str>,
        include_handoffs: bool,
        role: Option<styr_core::ipc::SessionRole>,
        lead_name: Option<&str>,
        open: F,
    ) -> Result<SessionId>
    where
        F: FnOnce(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str>,
    {
        let is_lead = role == Some(styr_core::ipc::SessionRole::Lead);
        let unattended = device.as_str() == crate::daemon::night::explore::DEVICE;
        // Before anything is created or claimed.
        self.admit_claude_login(agent)?;
        // The one place every launch passes: take the goal's helper slot (or the
        // replaced session's) before anything is created; freed again on failure.
        let slot = if is_lead {
            None
        } else {
            self.admit_goal_launch(&crate::daemon::goal_limits::current_origin(), true)?
        };
        let lead_name = lead_name.filter(|name| !name.is_empty()).unwrap_or("Lead");
        // What a crash interrupted, when no Lead has been told yet (recovery.rs):
        // held for this launch, told once the Lead has its first prompt.
        let recovery_note = is_lead.then(|| self.recovery_claim_note()).flatten();
        let prompt = if is_lead {
            let first = match (prompt.as_deref(), recovery_note.as_deref()) {
                (Some(prompt), Some(note)) => Some(format!("{prompt}\n\n{note}")),
                (prompt, note) => prompt.or(note).map(str::to_owned),
            };
            Some(self.lead_prompt(Some(lead_name), first.as_deref())?)
        } else {
            prompt
        };
        if let Some(area) = area {
            crate::daemon::context_packs::scope(&cwd, Some(area))?;
        }
        let name = command_name(agent).context("that agent can't be started from the phone")?;
        let native = crate::daemon::placeholder_native(agent, &launch);
        let update = styr_core::ipc::SessionUpdate {
            cwd: Some(cwd.clone()),
            launch_id: Some(launch.clone()),
            ..styr_core::ipc::SessionUpdate::for_native(native.clone())
        };
        let (session, _) = self.ingest(
            &update,
            EventSource::Daemon,
            vec![EventKind::SessionStarted {
                agent,
                native: native.clone(),
                cwd: Some(cwd.clone()),
                workspace_roots: vec![],
                model: size.as_ref().and_then(|c| c.model.clone()),
                title: None,
                start: styr_core::event::StartKind::New,
            }],
        )?;
        if let Err(e) = self.record_launch_owner(&session, started_by) {
            let _ = self.forget_session(&session);
            return Err(e);
        }
        if is_lead && let Err(error) = self.mark_lead(&session, lead_name) {
            let _ = self.forget_session(&session);
            return Err(error.context("saving Lead before launch"));
        }
        if let Some(run) = &form {
            let saved = self.save_form_submission(&session, run);
            if let Err(error) = saved {
                let _ = self.forget_session(&session);
                return Err(error.context("saving form run before launch"));
            }
        }
        if let Err(error) = self.set_sharing(&native, true) {
            if form.is_some() {
                self.remove_form_submission(&session)?;
            }
            if is_lead {
                let _ = self.forget_session(&session);
            }
            return Err(error);
        }
        self.terminals.link(&session, &launch);
        if let Some(c) = &size {
            // Shown as the session's model and effort until the agent reports its own.
            self.terminals
                .set_chosen(&launch, c.model.clone(), c.effort.clone());
            let asker = device
                .as_str()
                .strip_prefix(crate::peers::AGENT_DEVICE_PREFIX)
                .map(SessionId::from);
            self.record_size(&session, agent, c, &cwd, asker.as_ref());
        }
        self.notify_session_changed(&session);
        let prompt = if include_handoffs || area.is_some() {
            match self.launch_context(&session, &cwd, area, include_handoffs) {
                Err(error) => {
                    self.end_unstarted(&session, &format!("{error:#}"));
                    if form.is_some() {
                        self.remove_form_submission(&session)?;
                    }
                    return Err(error);
                }
                Ok(Some(context)) => Some(crate::daemon::notes::with_background(
                    &context,
                    prompt.as_deref(),
                )),
                Ok(None) => prompt,
            }
        } else {
            prompt
        };
        let prompt = if is_lead {
            prompt
        } else {
            checks_prompt(&cwd, prompt)
        };
        if let Some(text) = prompt
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
        {
            // `styr ask` starts with a peer prompt and omits launch handoffs.
            if !include_handoffs
                && let Some(sender) = device
                    .as_str()
                    .strip_prefix(crate::peers::AGENT_DEVICE_PREFIX)
                && sender != "mac"
            {
                self.peer_state
                    .runaway
                    .initial_message(&SessionId::from(sender), &session);
            }
            let id = device
                .as_str()
                .starts_with(crate::peers::AGENT_DEVICE_PREFIX)
                .then(|| crate::peers::peer_start_prompt_id(&session));
            let prompt = crate::prompts::QueuedPrompt::new(&text, device, id);
            if let Err(error) = self.enqueue_terminal_prompt(&session, prompt) {
                if form.is_some() {
                    self.remove_form_submission(&session)?;
                }
                self.end_unstarted(&session, &format!("{error:#}"));
                return Err(error);
            }
        }
        let folder = cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "~".into());
        let title = if is_lead {
            lead_name.into()
        } else {
            format!("{} · {folder}", agent_label(agent))
        };
        // Only fixed text, a hex id and checked model names go into the command;
        // the folder is passed separately (or quoted).
        let command = agent_command(agent, name, &launch, size.as_ref());
        // A night attempt may only write in its worktree, so it builds there.
        let command = if unattended {
            command
        } else {
            self.with_build_folder(&session, &cwd, &launch, command)
        };
        let opened = match open(&title, &cwd, &command, &launch, workspace) {
            Ok(w) => w,
            Err(e) => {
                let removed = if form.is_some() {
                    self.remove_form_submission(&session)
                } else {
                    Ok(())
                };
                self.end_unstarted(&session, &format!("{e:#}"));
                removed.context("removing form run after launch failed")?;
                return Err(e);
            }
        };
        tracing::info!(%session, %agent, cwd = %cwd.display(), %opened, why = size.as_ref().map(|c| c.why.as_str()), "started from the phone");
        // Opened with the note in its first prompt: told once it arrives.
        if recovery_note.is_some() {
            self.recovery_offered(&session);
        }
        // If the agent never comes up (cmux closed, agent missing), say so.
        let d = self.clone();
        let s = session.clone();
        tokio::spawn(async move {
            tokio::time::sleep(START_GRACE).await;
            if !d.terminals.is_live(&s) {
                d.end_unstarted(&s, &format!("The agent didn't start in the new {opened}."));
            }
        });
        if let Some(slot) = slot {
            slot.commit(&session);
        }
        Ok(session)
    }

    fn end_unstarted(&self, session: &SessionId, why: &str) {
        let Ok(Some(s)) = self.summary(session) else {
            return;
        };
        if s.status == styr_core::SessionStatus::Done {
            return;
        }
        let native = styr_core::ids::NativeSessionRef::new(s.agent, s.native_id);
        let _ = self.ingest(
            &styr_core::ipc::SessionUpdate::for_native(native),
            EventSource::Daemon,
            vec![
                EventKind::Error {
                    message: why.to_owned(),
                    fatal: true,
                },
                EventKind::SessionEnded {
                    reason: Some(why.to_owned()),
                },
            ],
        );
        self.terminals.forget(session);
    }
}

/// A dedicated helper must never open a cmux tab or Terminal window.
pub(crate) fn open_detached(
    _title: &str,
    cwd: &Path,
    command: &str,
    launch: &str,
    _workspace: Option<&str>,
) -> Result<&'static str> {
    if launches_off() {
        bail!("this daemon starts nothing on the Mac (STYR_NO_LAUNCH)");
    }
    let tmux = tmux_bin().context("detached Styrman helpers require tmux")?;
    let out = std::process::Command::new(tmux)
        .args(tmux_args(cwd, command, launch, &login_shell()))
        .output()
        .context("couldn't run tmux")?;
    anyhow::ensure!(
        out.status.success(),
        "tmux: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok("detached tmux session")
}

/// Where a session from the phone runs: a new cmux tab if cmux is there (its own
/// shell, so its and Styrman's routing apply as when you type the command), else a
/// tmux session (`tmux attach` to see it), else a Terminal window. Returns what was
/// opened, for messages.
pub(crate) fn open_terminal(
    title: &str,
    cwd: &Path,
    command: &str,
    launch: &str,
    workspace: Option<&str>,
) -> Result<&'static str> {
    // A regression in a routing/queue unit test must not open a real agent.
    if cfg!(test) {
        bail!("unit tests must use a fake terminal opener");
    }
    if launches_off() {
        bail!("this daemon starts nothing on the Mac (STYR_NO_LAUNCH)");
    }
    let mut why = vec![];
    if let Some(cmux) = cmux_bin() {
        let cmux_cmd = || {
            let mut cmd = std::process::Command::new(&cmux);
            cmd.env("CMUX_QUIET", "1");
            // styrd isn't a cmux process: cmux lets it in with the password `styr
            // setup` set up (password mode).
            if let Some(pw) = home()
                .ok()
                .and_then(|h| std::fs::read_to_string(h.join(".styrman/cmux-password")).ok())
            {
                cmd.env("CMUX_SOCKET_PASSWORD", pw.trim());
            }
            cmd
        };
        if let Some(ws) = workspace.filter(|w| valid_cmux_id(w)) {
            // A tab in that workspace runs a shell in no particular folder: cd first.
            let out = cmux_cmd()
                .args(["new-surface", "--workspace", ws])
                .args([
                    "--command",
                    &format!("cd {} && {command}", shell_quote(&cwd.to_string_lossy())),
                ])
                .args(["--focus", "false"])
                .output()
                .context("couldn't run cmux")?;
            if out.status.success() {
                if let Some(surface) = surface_ref(&String::from_utf8_lossy(&out.stdout)) {
                    let _ = cmux_cmd()
                        .args(["rename-tab", "--workspace", ws, "--surface", surface, title])
                        .output();
                }
                return Ok("cmux tab");
            }
            // The workspace closed, most likely: open one of its own instead.
            tracing::info!(
                "cmux couldn't open a tab in workspace {ws} ({}); opening a workspace",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let out = cmux_cmd()
            .args(["new-workspace", "--name", title])
            .arg("--cwd")
            .arg(cwd)
            .args(["--command", command])
            .args(["--focus", "false"])
            .output()
            .context("couldn't run cmux")?;
        if out.status.success() {
            return Ok("cmux tab");
        }
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if err.contains("Access denied") {
            bail!(
                "cmux couldn't open a tab: cmux only lets its own programs open tabs. Run `styr setup` on the Mac to allow Styrman."
            );
        }
        // Not running, most likely: try the others.
        tracing::info!("cmux couldn't open a tab ({err}); trying tmux or Terminal");
        why.push(format!("cmux: {err}"));
    }
    if let Some(tmux) = tmux_bin() {
        let out = std::process::Command::new(tmux)
            .args(tmux_args(cwd, command, launch, &login_shell()))
            .output()
            .context("couldn't run tmux")?;
        if out.status.success() {
            return Ok("tmux session");
        }
        why.push(format!(
            "tmux: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    if !cfg!(target_os = "macos") {
        // A server has no Terminal app: tmux is the way.
        if why.is_empty() {
            bail!(
                "Couldn't start the agent: install tmux on this machine (sessions from the phone run in tmux)"
            );
        }
        bail!("Couldn't start the agent in tmux ({})", why.join("; "));
    }
    let out = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", &terminal_script(cwd, command)])
        .output()
        .context("couldn't run osascript")?;
    if out.status.success() {
        return Ok("Terminal window");
    }
    why.push(format!(
        "Terminal: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    ));
    bail!(
        "Couldn't open a terminal on the machine ({})",
        why.join("; ")
    )
}

/// A cmux workspace id or ref as cmux gives them (UUID, `workspace:3`): nothing else
/// goes on its command line.
fn valid_cmux_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('-')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == ':')
}

/// The `surface:N` in cmux's `OK surface:N pane:M workspace:K`.
fn surface_ref(out: &str) -> Option<&str> {
    out.split_whitespace().find(|w| w.starts_with("surface:"))
}

fn tmux_bin() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend([
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
        "/usr/bin".into(),
        "/home/linuxbrew/.linuxbrew/bin".into(),
    ]);
    dirs.into_iter()
        .map(|d| d.join("tmux"))
        .find(|p| p.is_file())
}

/// `$SHELL`, else the account's shell (a systemd user service has no `$SHELL`),
/// else zsh on macOS and bash elsewhere.
pub(crate) fn login_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| s.starts_with('/'))
        .or_else(passwd_shell)
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "/bin/zsh".into()
            } else {
                "/bin/bash".into()
            }
        })
}

fn passwd_shell() -> Option<String> {
    // SAFETY: getpwuid returns a pointer into static storage or null; we copy out at once.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_shell.is_null() {
            return None;
        }
        let s = std::ffi::CStr::from_ptr((*pw).pw_shell)
            .to_string_lossy()
            .into_owned();
        (s.starts_with('/') && std::path::Path::new(&s).is_file()).then_some(s)
    }
}

/// A detached tmux session in `cwd` running `command` in the user's login shell (for
/// their PATH, as in a terminal); it closes when the agent quits.
fn tmux_args(cwd: &Path, command: &str, launch: &str, shell: &str) -> Vec<std::ffi::OsString> {
    vec![
        "new-session".into(),
        "-d".into(),
        "-s".into(),
        format!("styr-{}", &launch[..launch.len().min(8)]).into(),
        "-c".into(),
        cwd.into(),
        shell.into(),
        "-lic".into(),
        command.into(),
    ]
}

/// The shell command that starts `agent` in a new terminal: its preset terminal
/// id, and the model and effort chosen for it as the agent's own launch flags
/// (never a typed `/model`, which would change the user's saved default).
pub(crate) fn agent_command(
    agent: AgentKind,
    name: &str,
    launch: &str,
    size: Option<&SizeChoice>,
) -> String {
    let mut command = format!("STYR_PRESET_LAUNCH_ID={launch} {name}");
    if let Some(c) = size {
        for arg in styr_core::size::launch_args(agent, c.model.as_deref(), c.effort.as_deref()) {
            command.push(' ');
            command.push_str(&shell_quote(&arg));
        }
    }
    command
}

/// A dedicated review has no write tools. Codex uses its native read-only
/// sandbox; Claude receives the patch in the prompt and only needs read tools.
pub(crate) fn read_only_command(agent: AgentKind, command: &str) -> Result<String> {
    let flags = match agent {
        AgentKind::Claude => " --permission-mode plan --strict-mcp-config --tools Read,Grep,Glob",
        AgentKind::Codex => " --sandbox read-only --ask-for-approval never",
        _ => bail!("read-only reviews require Claude or Codex"),
    };
    Ok(format!("{command}{flags}"))
}

/// `'it''s'` for the shell: single quotes, with any inside closed and escaped.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// AppleScript that opens a Terminal window running `command` in `cwd`.
fn terminal_script(cwd: &Path, command: &str) -> String {
    let line = format!("cd {} && {command}", shell_quote(&cwd.to_string_lossy()));
    let escaped = line.replace('\\', "\\\\").replace('"', "\\\"");
    format!("tell application \"Terminal\" to do script \"{escaped}\"")
}

pub(crate) fn agent_label(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Claude => "Claude",
        AgentKind::Codex => "Codex",
        AgentKind::Antigravity => "agy",
        AgentKind::Pty => "Shell",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_reopen_uses_each_agents_resume_arguments() {
        let id = "conversation_id.v2:abc-123";
        assert_eq!(
            resume_command(AgentKind::Claude, id, Some("plan")).unwrap(),
            format!("styr claude --resume {id} --permission-mode plan")
        );
        assert_eq!(
            resume_command(AgentKind::Claude, id, Some("plan;echo no")).unwrap(),
            format!("styr claude --resume {id}")
        );
        assert_eq!(
            resume_command(AgentKind::Codex, id, Some("plan")).unwrap(),
            format!("styr codex resume {id}")
        );
        assert_eq!(
            resume_command(AgentKind::Antigravity, id, None).unwrap(),
            format!("styr agy --conversation={id}")
        );
        for bad in [
            "",
            "-example",
            "abc def",
            "abc;def",
            "launch:old",
            &"x".repeat(129),
        ] {
            assert!(
                resume_command(AgentKind::Codex, bad, None).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn only_a_cmux_id_reaches_its_command_line() {
        assert!(valid_cmux_id("DA99B0BC-CB8F-4895-89A7-962CC9FADC31"));
        assert!(valid_cmux_id("workspace:3"));
        for bad in ["", "--focus", "a b", "x;rm", "$(id)", &"a".repeat(65)] {
            assert!(!valid_cmux_id(bad), "{bad}");
        }
    }

    #[test]
    fn the_new_tab_is_found_in_cmuxs_answer() {
        assert_eq!(
            surface_ref("OK surface:1000040119 pane:1000040052 workspace:1000040020\n"),
            Some("surface:1000040119")
        );
        assert_eq!(surface_ref("OK"), None);
    }

    #[test]
    fn tmux_and_terminal_commands_quote_the_folder() {
        let cwd = Path::new("/Users/me/it's \"odd\" \\ dir");
        let cmd = "STYR_PRESET_LAUNCH_ID=0123456789abcdef claude";
        let args: Vec<String> = tmux_args(cwd, cmd, "0123456789abcdef", "/bin/zsh")
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "new-session",
                "-d",
                "-s",
                "styr-01234567",
                "-c",
                "/Users/me/it's \"odd\" \\ dir",
                "/bin/zsh",
                "-lic",
                cmd
            ]
        );
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(
            terminal_script(cwd, cmd),
            r#"tell application "Terminal" to do script "cd '/Users/me/it'\\''s \"odd\" \\ dir' && STYR_PRESET_LAUNCH_ID=0123456789abcdef claude""#
        );
    }

    #[test]
    fn sized_starts_pass_the_model_as_launch_flags() {
        let t = styr_core::size::SizeTable::default();
        let pick = |agent, size| styr_core::size::resolve(&t, agent, size, None, None, None, None);
        use styr_core::size::TaskSize::*;
        let l = "0123456789abcdef";
        assert_eq!(
            agent_command(AgentKind::Claude, "claude", l, None),
            "STYR_PRESET_LAUNCH_ID=0123456789abcdef claude"
        );
        assert_eq!(
            agent_command(
                AgentKind::Claude,
                "claude",
                l,
                Some(&pick(AgentKind::Claude, Small))
            ),
            "STYR_PRESET_LAUNCH_ID=0123456789abcdef claude '--model' 'haiku' '--effort' 'low'"
        );
        assert_eq!(
            agent_command(
                AgentKind::Codex,
                "codex",
                l,
                Some(&pick(AgentKind::Codex, Large))
            ),
            "STYR_PRESET_LAUNCH_ID=0123456789abcdef codex '-c' 'model_reasoning_effort=high'"
        );
        assert_eq!(
            agent_command(
                AgentKind::Antigravity,
                "agy",
                l,
                Some(&pick(AgentKind::Antigravity, Medium))
            ),
            "STYR_PRESET_LAUNCH_ID=0123456789abcdef agy '--effort=medium'"
        );
        let opus =
            styr_core::size::SizeChoice::explicit(AgentKind::Codex, Some("gpt-6.2-sol"), None);
        assert_eq!(
            agent_command(AgentKind::Codex, "codex", l, Some(&opus)),
            "STYR_PRESET_LAUNCH_ID=0123456789abcdef codex '-m' 'gpt-6.2-sol'"
        );
        for agent in styr_core::size::SIZED_AGENTS {
            for size in styr_core::size::TaskSize::ALL {
                assert!(!agent_command(agent, "x", l, Some(&pick(agent, size))).contains("/model"));
            }
        }
    }

    #[test]
    fn folder_names_are_one_plain_component() {
        for ok in ["app", "my project", "v2.0"] {
            assert!(valid_folder_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "a/b", "../x", ".hidden", "..", &"x".repeat(101)] {
            assert!(valid_folder_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn folders_outside_home_are_refused() {
        assert!(inside_home(Path::new("/etc")).is_err());
        assert!(inside_home(Path::new("/")).is_err());
        let home = home().unwrap();
        assert_eq!(inside_home(&home).unwrap(), home);
        // `..` can't climb out either.
        assert!(inside_home(&home.join("..")).is_err());
    }

    #[tokio::test]
    async fn a_sized_start_launches_with_flags_and_says_why() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let cwd = home().unwrap().to_string_lossy().into_owned();
        let req = crate::daemon::sizes::SizeRequest::sized(Some(styr_core::size::SizeAsk::Small));
        let (agent, size) = d
            .choose_size(AgentKind::Claude, &req, Some("rename x"))
            .unwrap();
        let command = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen = command.clone();
        let session = d
            .start_session_with(
                agent,
                &cwd,
                Some("rename x".into()),
                "agent:asker".into(),
                None,
                None,
                size,
                move |_, _, cmd, _, _| {
                    *seen.lock().unwrap() = cmd.to_owned();
                    Ok("fake")
                },
            )
            .unwrap();
        let cmd = command.lock().unwrap().clone();
        assert!(
            cmd.ends_with(" claude '--model' 'haiku' '--effort' 'low'"),
            "{cmd}"
        );
        let s = d.summary(&session).unwrap().unwrap();
        assert_eq!(s.model.as_deref(), Some("haiku"));
        let c = s.size.unwrap();
        assert_eq!(c.why, "small task → haiku (low effort)");
    }

    #[tokio::test]
    async fn start_session_records_owner_before_launch_and_fails_closed_in_team_mode() {
        let mut store = crate::store::Store::open_in_memory().unwrap();
        store
            .add_person("alice", "Alice", crate::policy::Role::Owner, 1)
            .unwrap();
        store.set_team_mode(crate::policy::Mode::Team).unwrap();
        let d = Daemon::open(store, vec![]).unwrap();
        let cwd = home().unwrap().to_string_lossy().into_owned();

        // Missing owner in team mode fails closed before sharing or launching.
        let launched = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let launched_ref = launched.clone();
        let err = d.start_session_with(
            AgentKind::Claude,
            &cwd,
            None,
            "dev1".into(),
            None,
            None,
            None,
            move |_, _, _, _, _| {
                launched_ref.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok("fake")
            },
        );
        assert!(err.is_err());
        assert!(
            !launched.load(std::sync::atomic::Ordering::SeqCst),
            "launcher must not run when owner cannot be recorded"
        );
        assert!(d.summaries(true).unwrap().is_empty());

        // With an owner, sessions.started_by is persisted before the launcher runs.
        let d_check = d.clone();
        let owner_at_launch = std::sync::Arc::new(std::sync::Mutex::new(None));
        let owner_slot = owner_at_launch.clone();
        let session = d
            .start_session_with(
                AgentKind::Claude,
                &cwd,
                None,
                "dev1".into(),
                None,
                Some("alice"),
                None,
                move |_, _, _, launch, _| {
                    let native = crate::daemon::placeholder_native(AgentKind::Claude, launch);
                    let rec = d_check.session_by_native(&native).unwrap().unwrap();
                    *owner_slot.lock().unwrap() = d_check.session_owner(&rec.id);
                    Ok("fake")
                },
            )
            .unwrap();
        assert_eq!(
            owner_at_launch.lock().unwrap().as_deref(),
            Some("alice"),
            "owner must be recorded before launcher runs"
        );
        assert_eq!(d.session_owner(&session).as_deref(), Some("alice"));
    }
}

pub(super) const CHECKS_NOTE: &str = "[Styrman note: This repository has configured checks. Run `styr check` to see failures and summaries; full logs are saved to disk.]";

/// Include the repo's quiet check interface in the initial message only.
fn checks_prompt(cwd: &Path, prompt: Option<String>) -> Option<String> {
    let Some(root) = crate::daemon::checks::repo_root(cwd) else {
        return prompt;
    };
    let Ok(text) = std::fs::read_to_string(root.join(styr_core::checks::CONFIG_PATH)) else {
        return prompt;
    };
    let Ok(cfg) = styr_core::checks::parse_config(&text) else {
        return prompt;
    };
    if cfg.enabled == Some(false) || cfg.checks.is_empty() {
        return prompt;
    }
    let hint = CHECKS_NOTE;
    Some(match prompt {
        Some(p) if !p.trim().is_empty() => format!("{p}\n\n{hint}"),
        _ => hint.to_owned(),
    })
}

/// Preserve the actual prompt as a user message and show the appended system
/// guidance independently using the existing notice event (compatible with old apps).
pub(super) fn split_checks_note(kind: EventKind) -> Vec<EventKind> {
    let EventKind::UserMessage {
        text,
        origin,
        prompt_id,
    } = kind
    else {
        return vec![kind];
    };
    let user = if text.trim() == CHECKS_NOTE {
        Some("")
    } else {
        text.trim_end()
            .strip_suffix(CHECKS_NOTE)
            .and_then(|prefix| prefix.strip_suffix("\n\n"))
    };
    let Some(user) = user else {
        return vec![EventKind::UserMessage {
            text,
            origin,
            prompt_id,
        }];
    };
    let mut events = Vec::new();
    if user.trim().is_empty() {
        events.push(EventKind::TurnStarted { turn: None });
    } else {
        events.push(EventKind::UserMessage {
            text: user.trim_end().to_owned(),
            origin,
            prompt_id,
        });
    }
    events.push(EventKind::Notice {
        level: styr_core::event::Level::Info,
        text: CHECKS_NOTE.to_owned(),
    });
    events
}

#[cfg(test)]
mod checks_note_tests {
    use super::*;
    use styr_core::event::Origin;

    #[test]
    fn checks_note_is_not_part_of_the_stored_user_message() {
        let events = split_checks_note(EventKind::UserMessage {
            text: format!("Fix the bug\n\n{CHECKS_NOTE}"),
            origin: Origin::Remote("phone".into()),
            prompt_id: Some("prompt-1".into()),
        });
        assert!(
            matches!(&events[0], EventKind::UserMessage { text, origin: Origin::Remote(device), prompt_id: Some(id) }
            if text == "Fix the bug" && device.as_str() == "phone" && id == "prompt-1")
        );
        assert!(matches!(&events[1], EventKind::Notice { text, .. } if text == CHECKS_NOTE));
        let events = split_checks_note(EventKind::UserMessage {
            text: CHECKS_NOTE.into(),
            origin: Origin::Terminal,
            prompt_id: None,
        });
        assert!(matches!(&events[0], EventKind::TurnStarted { .. }));
        assert!(matches!(&events[1], EventKind::Notice { .. }));
    }
    #[test]
    fn ingest_persists_checks_hint_as_a_notice() {
        use crate::store::Store;
        use styr_core::ids::NativeSessionRef;
        use styr_core::ipc::SessionUpdate;
        let mut store = Store::open_in_memory().unwrap();
        let update =
            SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, "check-note"));
        let rec = store.upsert_session(&update, 1).unwrap().0;
        store.set_shared(&rec.id, true, 1).unwrap();
        let d = Daemon::open(store, vec![]).unwrap();
        d.ingest(
            &update,
            EventSource::Hook,
            vec![EventKind::UserMessage {
                text: format!("My actual prompt\n\n{CHECKS_NOTE}"),
                origin: Origin::Remote("phone".into()),
                prompt_id: None,
            }],
        )
        .unwrap();
        let events = d.events(&rec.id, 0, 10).unwrap();
        assert!(events.iter().any(
            |e| matches!(&e.kind, EventKind::UserMessage { text, .. } if text == "My actual prompt")
        ));
        assert!(
            events
                .iter()
                .any(|e| matches!(&e.kind, EventKind::Notice { text, .. } if text == CHECKS_NOTE))
        );
        assert!(!events.iter().any(
            |e| matches!(&e.kind, EventKind::UserMessage { text, .. } if text.contains(CHECKS_NOTE))
        ));
    }

    #[test]
    fn ingest_persists_background_and_checks_hint_as_separate_notices() {
        use crate::store::Store;
        use styr_core::ids::NativeSessionRef;
        use styr_core::ipc::SessionUpdate;
        let mut store = Store::open_in_memory().unwrap();
        let update = SessionUpdate::for_native(NativeSessionRef::new(
            AgentKind::Claude,
            "background-and-checks",
        ));
        let rec = store.upsert_session(&update, 1).unwrap().0;
        store.set_shared(&rec.id, true, 1).unwrap();
        let d = Daemon::open(store, vec![]).unwrap();
        let prompt = crate::daemon::notes::with_background(
            "Previous task context",
            Some("My actual prompt"),
        );
        d.ingest(
            &update,
            EventSource::Hook,
            vec![EventKind::UserMessage {
                text: format!("{prompt}\n\n{CHECKS_NOTE}"),
                origin: Origin::Remote("phone".into()),
                prompt_id: Some("prompt-1".into()),
            }],
        )
        .unwrap();
        let events = d.events(&rec.id, 0, 10).unwrap();
        assert_eq!(events.len(), 3);
        assert!(events.iter().any(|e| e.source == EventSource::Daemon
            && matches!(&e.kind, EventKind::Notice { text, .. } if text == "Styrman background:\nPrevious task context")));
        assert!(
            events
                .iter()
                .any(|e| matches!(&e.kind, EventKind::Notice { text, .. } if text == CHECKS_NOTE))
        );
        assert!(events.iter().any(|e| e.source == EventSource::Hook
            && matches!(&e.kind, EventKind::UserMessage { text, origin: Origin::Remote(device), prompt_id: Some(id) }
                if text == "My actual prompt" && device.as_str() == "phone" && id == "prompt-1")));
    }
}
