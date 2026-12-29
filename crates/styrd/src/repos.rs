//! The Mac-local repo digest and the terminal session that reads it.

use super::{
    Daemon,
    caller::Origin,
    policy::{Mode, Person},
    sizes::SizeRequest,
};
use anyhow::{Context, Result, ensure};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::audit::{AuditEntry, AuditKind};
use styr_core::checks::ChecksState;
use styr_core::event::EventKind;
use styr_core::ids::{AgentKind, DeviceId, SessionId};
use styr_core::ipc::{RepoApprovals, RepoDigest, RepoSession, Response, SessionRole};

const GIT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_EXCERPT_CHARS: usize = 300;
const MAX_DIGEST_BYTES: usize = 1024 * 1024;
const PLAYBOOK: &str = include_str!("../../../docs/lead.md");
static FORMAT_CHARACTERS: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\p{Cf}").expect("Unicode format category"));

impl Daemon {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn start_lead_request(
        self: &Arc<Self>,
        agent: AgentKind,
        cwd: PathBuf,
        peer_pid: Option<u32>,
        workspace: Option<String>,
        force: bool,
        replace: Option<Option<SessionId>>,
        name: Option<String>,
    ) -> Result<Response> {
        ensure!(
            self.caller_is_owner(peer_pid),
            "only the machine owner may start a Lead; run styr lead from your own terminal"
        );
        self.start_lead(agent, cwd, workspace, force, replace, "cli".into(), name)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn start_lead(
        self: &Arc<Self>,
        agent: AgentKind,
        cwd: PathBuf,
        workspace: Option<String>,
        force: bool,
        // `Some(None)`: replace whichever Lead is live; `Some(Some(id))`: only `id`.
        replace: Option<Option<SessionId>>,
        device: DeviceId,
        name: Option<String>,
    ) -> Result<Response> {
        ensure!(
            self.lock().store.team_mode()? == Mode::Personal,
            "styr lead is personal-mode only for now"
        );
        ensure!(
            matches!(
                agent,
                AgentKind::Claude | AgentKind::Codex | AgentKind::Antigravity
            ),
            "Lead supports claude, codex or agy"
        );
        let name = name
            .as_deref()
            .map(normalize_lead_name)
            .filter(|name| !name.is_empty());
        if let Some(expected) = replace {
            // One replacement at a time: the second sees the first one's successor.
            let _one = self.lead_replace.lock().await;
            if let Some(old) = self.live_lead()? {
                ensure!(
                    expected.as_ref().is_none_or(|expected| expected == &old),
                    "The Lead changed while you were deciding. Look at the Lead again before replacing it."
                );
                return self
                    .replace_lead(old, agent, cwd, workspace, device, name)
                    .await;
            }
            ensure!(
                expected.is_none(),
                "The Lead you meant to replace is no longer running."
            );
        }
        self.launch_lead(agent, cwd, workspace, force, device, name, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn launch_lead(
        self: &Arc<Self>,
        agent: AgentKind,
        cwd: PathBuf,
        workspace: Option<String>,
        force: bool,
        device: DeviceId,
        name: Option<String>,
        continuation: Option<String>,
    ) -> Result<Response> {
        self.start_cli_request(
            agent,
            cwd,
            continuation,
            None,
            workspace,
            false,
            None,
            None,
            SizeRequest::default(),
            false,
            false,
            None,
            None,
            None,
            Some((force, device, name)),
            false,
            false,
        )
        .await
    }

    /// Start a fresh Lead while `old` runs: `old` is asked for a handoff note, the new
    /// Lead is told where the note will be, and `old` is stopped (not ended: it stays
    /// shared and readable) once it has written the note and ended its turn.
    async fn replace_lead(
        self: &Arc<Self>,
        old: SessionId,
        agent: AgentKind,
        cwd: PathBuf,
        workspace: Option<String>,
        device: DeviceId,
        name: Option<String>,
    ) -> Result<Response> {
        let dir = self
            .data_dir()
            .context("no Styrman data folder")?
            .join("lead");
        std::fs::create_dir_all(&dir)?;
        let note = dir.join(format!("handoff-{old}.md"));
        // A stale note must not pass for the new one.
        match std::fs::remove_file(&note) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("couldn't clear the old handoff note"),
        }
        ensure!(
            !self.lead_prompt_would_be_held(&old),
            "The Lead has a context choice waiting (or is collecting a note). Answer it first, then replace the Lead."
        );
        let name = name.or_else(|| {
            self.summary(&old)
                .ok()
                .flatten()
                .and_then(|s| s.name)
                .map(|n| normalize_lead_name(&n))
                .filter(|n| !n.is_empty())
        });
        // Start the successor first: when that fails the old Lead was never told
        // anything. Only then ask the old Lead for its note.
        let reply = self
            .launch_lead(
                agent,
                cwd,
                workspace,
                true,
                device.clone(),
                name,
                Some(lead_successor_brief(&old, &note)),
            )
            .await?;
        let Response::SessionStarting { session: new, .. } = &reply else {
            return Ok(reply); // queued: the old Lead goes on until the owner starts it again
        };
        if let Err(error) = self.move_fresh_crew(&old, new, agent, None) {
            tracing::warn!(%old, %error, "couldn't move the old Lead's helpers to its successor");
        }
        if let Err(error) = self.send_prompt(&old, &lead_handoff_ask(&note), device, None) {
            tracing::warn!(%old, %error, "couldn't ask the replaced Lead for its handoff note");
            return Ok(reply);
        }
        let daemon = self.clone();
        tokio::spawn(async move { daemon.stop_lead_after_note(old, note).await });
        Ok(reply)
    }

    async fn stop_lead_after_note(self: Arc<Self>, old: SessionId, note: PathBuf) {
        let deadline = tokio::time::Instant::now() + LEAD_REPLACE_WAIT;
        loop {
            let Ok(Some(summary)) = self.summary(&old) else {
                return;
            };
            if summary.status == SessionStatus::Done {
                return;
            }
            let written = std::fs::metadata(&note).is_ok_and(|m| m.len() > 0);
            if lead_stop_ready(written, summary.status) {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(%old, "the replaced Lead wrote no handoff note in time; left running");
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        match self
            .terminals
            .launch_of(&old)
            .filter(|_| self.terminals.is_live(&old))
        {
            Some(launch) => {
                self.terminals.end(&launch);
                tracing::info!(%old, "replaced Lead stopped after its handoff note");
            }
            None => tracing::warn!(%old, "the replaced Lead isn't running in `styr`; couldn't stop it"),
        }
    }

    pub(super) fn require_lead_owner(&self, id: &SessionId, peer_pid: Option<u32>) -> Result<()> {
        if self
            .lock()
            .store
            .session(id)?
            .is_some_and(|s| s.role == Some(SessionRole::Lead))
        {
            ensure!(
                self.caller_is_owner(peer_pid),
                "only the machine owner may replace a Lead"
            );
        }
        Ok(())
    }

    #[cfg(feature = "testkit")]
    #[doc(hidden)]
    pub fn use_lead_test_terminal(&self, opener: crate::launcher::TerminalOpener) {
        assert!(self.lead_test_terminal.set(opener).is_ok());
    }

    pub(super) fn lead_start_folder(&self, cwd: &Path) -> Result<PathBuf> {
        #[cfg(feature = "testkit")]
        if self.lead_test_terminal.get().is_some() {
            return Ok(cwd.canonicalize()?);
        }
        crate::launcher::inside_home(cwd)
    }

    pub(crate) fn lead_prompt(
        &self,
        name: Option<&str>,
        continuation: Option<&str>,
    ) -> Result<String> {
        let notes = self
            .data_dir()
            .context("no Styrman data folder")?
            .join("lead/notes.md");
        let mut playbook = format!(
            "{}\n\nFor this Styrman instance, your notes file is `{}`.",
            PLAYBOOK.trim_end(),
            notes.display()
        );
        if let Some(name) = name.filter(|name| *name != "Lead") {
            let name = prompt_name(name);
            playbook.push_str(&format!(
                "\nYour name is {name}. Refer to yourself as {name} in replies and digests."
            ));
        }
        Ok(match continuation {
            Some(text) => super::notes::with_background(&playbook, Some(text)),
            None => playbook,
        })
    }

    pub(super) fn authorize_repo_digest(&self, peer_pid: Option<u32>) -> Result<()> {
        let allowed = match self.local_origin(peer_pid)? {
            Origin::Human => true,
            Origin::Agent(Some(binding)) => self.calling_lead(peer_pid, &binding)?.is_some(),
            Origin::Agent(None) => false,
        };
        ensure!(
            allowed,
            "only the machine owner and a live owner-started Lead may read the repo digest"
        );
        Ok(())
    }

    pub(super) fn lead_fresh_is_self(&self, id: &SessionId, peer_pid: Option<u32>) -> Result<bool> {
        if !self
            .lock()
            .store
            .session(id)?
            .is_some_and(|s| s.role == Some(SessionRole::Lead))
        {
            return Ok(false);
        }
        match self.local_origin(peer_pid)? {
            Origin::Human => Ok(false),
            Origin::Agent(Some(binding))
                if self.calling_lead(peer_pid, &binding)?.as_ref() == Some(id) =>
            {
                Ok(true)
            }
            _ => anyhow::bail!("only the machine owner or the Lead itself may replace a Lead"),
        }
    }

    fn calling_lead(
        &self,
        peer_pid: Option<u32>,
        binding: &super::caller::Binding,
    ) -> Result<Option<SessionId>> {
        let sessions = self.terminals.sessions_of(&binding.launch);
        let (id, pid) = {
            let g = self.lock();
            let mut live = sessions.into_iter().filter(|id| {
                g.trackers
                    .get(id)
                    .is_some_and(|t| t.status() != SessionStatus::Done)
            });
            let (Some(id), None) = (live.next(), live.next()) else {
                return Ok(None);
            };
            let Some(pid) = g
                .store
                .session(&id)?
                .filter(|s| {
                    s.shared
                        && s.role == Some(SessionRole::Lead)
                        && s.launch_id.as_deref() == Some(binding.launch.as_str())
                })
                .and_then(|s| s.agent_pid)
            else {
                return Ok(None);
            };
            (id, pid)
        };
        Ok(self
            .callers
            .is_session_process(peer_pid, binding, pid, &self.agent_pids()?)
            .then_some(id))
    }

    pub(crate) fn mark_lead(&self, id: &SessionId, name: &str) -> Result<()> {
        self.lock().store.mark_lead(id, name)
    }

    pub(crate) fn notify_lead_of_rename(
        &self,
        id: &SessionId,
        name: &str,
        device: DeviceId,
        actor: Option<&Person>,
    ) {
        let name = prompt_name(name);
        let text = format!("Your name is now {name}.");
        let mut entry = AuditEntry::new(AuditKind::Prompt, &text)
            .session(id.to_string())
            .device(device.as_str());
        if let Some(person) = actor {
            entry = entry.person(person.id.as_str());
        }
        self.audit(entry);
        if let Err(error) = self.send_prompt(id, &text, device, None) {
            tracing::warn!(%id, %error, "couldn't tell the Lead about its rename");
        }
    }

    pub(crate) fn live_lead(&self) -> Result<Option<SessionId>> {
        let g = self.lock();
        Ok(g.store.lead_sessions()?.into_iter().find(|id| {
            g.shared_sessions.contains_key(id)
                && g.trackers
                    .get(id)
                    .is_some_and(|tracker| tracker.status() != SessionStatus::Done)
        }))
    }

    pub(super) fn repo_digest(&self, since_ms: i64) -> Result<Response> {
        let (summaries, _) = self.summary_list(false, false, false)?;
        let mut sessions = Vec::new();
        {
            let g = self.lock();
            let records = g.store.sessions()?;
            let folders: HashMap<_, _> = records
                .into_iter()
                .filter(|r| r.shared)
                .map(|r| (r.id, r.current_cwd.or(r.cwd)))
                .collect();
            for s in summaries {
                let Some(cwd) = folders.get(&s.id) else {
                    continue;
                };
                if s.status == SessionStatus::Done
                    && g.store
                        .session_ended_at(&s.id)?
                        .is_none_or(|at| at < since_ms)
                {
                    continue;
                }
                let pending = Self::open_request_refs(&g, &s.id)?;
                let needs_you = s.status != SessionStatus::Done
                    && (!pending.is_empty()
                        || s.terminal_menu_open
                        || g.trackers
                            .get(&s.id)
                            .and_then(|tracker| tracker.terminal_request())
                            .is_some());
                let newest_title = if let Some(newest) = pending.last() {
                    g.store
                        .events_between(&s.id, newest.seq, newest.seq)?
                        .into_iter()
                        .find_map(|event| match event.kind {
                            EventKind::PermissionRequested { tool, .. } => first_line(&tool.title),
                            _ => None,
                        })
                } else {
                    None
                };
                let last_reply = g
                    .store
                    .last_repo_reply(&s.id)?
                    .as_deref()
                    .and_then(first_line);
                let checks = match s.checks {
                    Some(brief) if brief.state == ChecksState::Running => {
                        g.store.latest_finished_checks_of_session(&s.id)?
                    }
                    completed => completed,
                };
                let session = RepoSession {
                    id: s.id,
                    agent: s.agent,
                    name: if s.role == Some(SessionRole::Lead) {
                        s.name
                    } else {
                        s.name.or(s.title)
                    },
                    role: s.role,
                    status: s.status,
                    updated_ms: s.updated_ms,
                    cwd: cwd.clone(),
                    worktree: None,
                    branch: None,
                    helper_of: s.helper_of,
                    approvals: RepoApprovals {
                        count: pending.len(),
                        newest_title,
                    },
                    last_reply,
                    checks,
                };
                sessions.push((session, needs_you));
            }
        }

        let mut groups = HashMap::<_, RepoDigest>::new();
        let mut folders = HashMap::new();
        let mut common_roots = HashMap::new();
        for (mut session, needs_you) in sessions {
            let mut root = None;
            let mut git = false;
            if let Some(cwd) = &session.cwd {
                let (folder, checkout) = folders.entry(cwd.clone()).or_insert_with(|| {
                    let folder = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
                    let checkout = checkout(&folder, &mut common_roots);
                    (folder, checkout)
                });
                root = Some(folder.clone());
                if let Some(checkout) = checkout {
                    git = true;
                    root = Some(checkout.root.clone());
                    session.worktree = Some(checkout.worktree.clone());
                    session.branch = checkout.branch.clone();
                } else if !folder.is_dir()
                    && let Some(saved) = self.session_branch_record(&session.id)?
                {
                    git = true;
                    let repo = PathBuf::from(saved.info.repo);
                    root = Some(repo.canonicalize().unwrap_or(repo));
                    session.worktree = Some(saved.tree);
                    session.branch = Some(saved.info.branch);
                } else if let Some(repo) = containing_repo(cwd).or_else(|| containing_repo(folder))
                {
                    // The linked checkout may already have been deleted.
                    git = true;
                    root = Some(repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf()));
                }
            }
            if let Some(repo) = root.as_deref().and_then(containing_repo) {
                root = Some(repo.to_path_buf());
            }
            let group = groups
                .entry((root.clone(), git))
                .or_insert_with(|| RepoDigest {
                    root,
                    git,
                    needs_you: false,
                    updated_ms: session.updated_ms,
                    sessions: Vec::new(),
                });
            group.needs_you |= needs_you;
            group.updated_ms = group.updated_ms.max(session.updated_ms);
            group.sessions.push(session);
        }
        let mut repos: Vec<_> = groups.into_values().collect();
        for repo in &mut repos {
            repo.sessions
                .sort_by_key(|s| (Reverse(s.updated_ms), s.id.clone()));
        }
        repos.sort_by(|a, b| {
            (Reverse(a.needs_you), Reverse(a.updated_ms), &a.root, a.git).cmp(&(
                Reverse(b.needs_you),
                Reverse(b.updated_ms),
                &b.root,
                b.git,
            ))
        });
        let truncated = cap_digest(&mut repos)?;
        Ok(Response::Repos { repos, truncated })
    }
}

/// How long a replaced Lead has to write its note and end its turn.
const LEAD_REPLACE_WAIT: Duration = Duration::from_secs(15 * 60);

/// The old Lead may be stopped once its note exists and it is idle again.
pub(crate) fn lead_stop_ready(note_written: bool, status: SessionStatus) -> bool {
    note_written && status == SessionStatus::Waiting
}

pub(crate) fn lead_handoff_ask(note: &Path) -> String {
    format!(
        "Styrman: the owner is replacing you with a fresh Lead. Write your handoff note to `{}`: what you are doing, helpers and waits still open, decisions pending and next steps; point to lead/notes.md for the rest. Do not start new work and do not run `styr fresh`. End your turn when the note is written; Styrman then stops this session (it stays readable).",
        note.display()
    )
}

pub(crate) fn lead_successor_brief(old: &SessionId, note: &Path) -> String {
    format!(
        "You replace the previous Lead (Styrman session {old}), which is writing its handoff note to `{}` and will then be stopped. Read that note as soon as it exists (check again every minute or two; it should appear within a few minutes), then lead/notes.md, and carry on its work. Do not start duplicate work before you have read the note.",
        note.display()
    )
}

pub(super) fn normalize_lead_name(name: &str) -> String {
    let clean: String = FORMAT_CHARACTERS
        .replace_all(name, "")
        .chars()
        .map(|ch| if ch.is_whitespace() { ' ' } else { ch })
        .filter(|ch| !ch.is_control())
        .collect();
    let mut name: String = clean
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(40)
        .collect();
    name.truncate(name.trim_end().len());
    name
}

pub(super) fn lead_display_name(name: &str) -> &str {
    if name.is_empty() { "Lead" } else { name }
}

fn prompt_name(name: &str) -> String {
    let clean = normalize_lead_name(name);
    // Quote the name as a data value so it cannot change the structure of the line.
    serde_json::Value::from(lead_display_name(&clean)).to_string()
}

struct Checkout {
    root: PathBuf,
    worktree: PathBuf,
    branch: Option<String>,
}

fn containing_repo(path: &Path) -> Option<&Path> {
    path.ancestors()
        .skip(1)
        .filter(|ancestor| ancestor.file_name().is_some_and(|name| name == ".git"))
        .last()
        .and_then(Path::parent)
}

fn checkout(cwd: &Path, common_roots: &mut HashMap<PathBuf, PathBuf>) -> Option<Checkout> {
    let git = |args: &[&str]| crate::changes::git_for(cwd, args, GIT_TIMEOUT).ok();
    let paths = git(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
        "--show-toplevel",
    ])?;
    let (common, worktree) = paths.trim_end_matches('\n').split_once('\n')?;
    let common = PathBuf::from(common);
    let common = common.canonicalize().unwrap_or(common);
    let worktree = PathBuf::from(worktree);
    let worktree = worktree.canonicalize().unwrap_or(worktree);
    let root = if let Some(root) = common_roots.get(&common) {
        root.clone()
    } else {
        // Git lists its main checkout first, including when queried from an
        // external linked worktree or from a worktree stored under .git.
        let listing = git(&["worktree", "list", "--porcelain", "-z"])?;
        let main = listing.split('\0').next()?.strip_prefix("worktree ")?;
        let main = PathBuf::from(main);
        let root = main.canonicalize().unwrap_or(main);
        common_roots.insert(common, root.clone());
        root
    };
    let branch = git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
        .map(|branch| branch.trim_end_matches('\n').to_owned());
    Some(Checkout {
        root,
        worktree,
        branch,
    })
}

/// The main checkout of the repository `cwd` is in, from any of its worktrees.
pub(super) fn main_checkout(
    cwd: &Path,
    common_roots: &mut HashMap<PathBuf, PathBuf>,
) -> Option<PathBuf> {
    checkout(cwd, common_roots).map(|c| c.root)
}

fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(MAX_EXCERPT_CHARS).collect())
}

// Budget for the response envelope, then count each group's metadata and each
// row as JSON, including separators. Keep the highest-priority prefix.
fn cap_digest(repos: &mut Vec<RepoDigest>) -> Result<bool> {
    let mut remaining = MAX_DIGEST_BYTES - 128;
    let mut truncated = false;
    let mut kept = 0;
    for repo in repos.iter_mut() {
        let mut sessions = std::mem::take(&mut repo.sessions);
        let overhead = serde_json::to_vec(repo)?.len() + 1;
        if overhead > remaining {
            truncated = true;
            break;
        }
        remaining -= overhead;
        let mut rows = 0;
        for session in &sessions {
            let bytes = serde_json::to_vec(session)?.len() + 1;
            if bytes > remaining {
                truncated = true;
                break;
            }
            remaining -= bytes;
            rows += 1;
        }
        if rows > 0 {
            sessions.truncate(rows);
            repo.sessions = sessions;
            kept += 1;
        }
        if truncated {
            break;
        }
    }
    repos.truncate(kept);
    Ok(truncated)
}

#[cfg(test)]
mod replace_tests {
    use super::*;

    #[test]
    fn the_old_lead_stops_only_after_its_note_and_an_idle_turn() {
        assert!(!lead_stop_ready(false, SessionStatus::Waiting));
        assert!(!lead_stop_ready(true, SessionStatus::Working));
        assert!(!lead_stop_ready(true, SessionStatus::NeedsApproval));
        assert!(lead_stop_ready(true, SessionStatus::Waiting));
    }

    #[test]
    fn the_prompts_name_the_note() {
        let note = Path::new("/data/lead/handoff-abc.md");
        let ask = lead_handoff_ask(note);
        assert!(ask.contains("/data/lead/handoff-abc.md") && ask.contains("replacing you"));
        let brief = lead_successor_brief(&SessionId::from("abc"), note);
        assert!(brief.contains("/data/lead/handoff-abc.md") && brief.contains("abc"));
    }
}
