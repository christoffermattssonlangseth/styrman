//! The Mac-local repo digest and the terminal session that reads it.

use super::{Daemon, sizes::SizeRequest};
use anyhow::{Result, ensure};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::checks::ChecksState;
use styr_core::event::EventKind;
use styr_core::ids::{AgentKind, SessionId};
use styr_core::ipc::{RepoApprovals, RepoDigest, RepoSession, Response};

const GIT_TIMEOUT: Duration = Duration::from_secs(2);

impl Daemon {
    pub(super) async fn start_lead_request(
        self: &Arc<Self>,
        agent: AgentKind,
        cwd: PathBuf,
        prompt: String,
        workspace: Option<String>,
        force: bool,
    ) -> Result<Response> {
        ensure!(
            matches!(
                agent,
                AgentKind::Claude | AgentKind::Codex | AgentKind::Antigravity
            ),
            "Lead supports claude, codex or agy"
        );
        self.start_cli_request(
            agent,
            cwd,
            Some(prompt),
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
            Some(force),
        )
        .await
    }

    pub(crate) fn mark_lead(&self, id: &SessionId) -> Result<()> {
        self.lock().store.mark_lead(id)
    }

    pub(crate) fn live_lead(&self) -> Result<Option<SessionId>> {
        let g = self.lock();
        Ok(g.store.lead_sessions()?.into_iter().find(|id| {
            g.trackers
                .get(id)
                .is_some_and(|tracker| tracker.status() != SessionStatus::Done)
        }))
    }

    pub(super) fn repo_digest(&self, since_ms: i64) -> Result<Vec<RepoDigest>> {
        let (summaries, _) = self.summary_list(false, false, false)?;
        let mut sessions = Vec::new();
        {
            let g = self.lock();
            for s in summaries {
                if s.status == SessionStatus::Done
                    && g.store
                        .session_ended_at(&s.id)?
                        .is_none_or(|at| at < since_ms)
                {
                    continue;
                }
                let pending = Self::open_request_refs(&g, &s.id)?;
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
                sessions.push(RepoSession {
                    id: s.id,
                    agent: s.agent,
                    name: s.name.or(s.title),
                    role: s.role,
                    status: s.status,
                    updated_ms: s.updated_ms,
                    cwd: s.cwd,
                    worktree: None,
                    branch: None,
                    helper_of: s.helper_of,
                    approvals: RepoApprovals {
                        count: pending.len(),
                        newest_title,
                    },
                    last_reply,
                    checks,
                });
            }
        }

        let mut groups = HashMap::<_, RepoDigest>::new();
        let mut folders = HashMap::new();
        let mut common_roots = HashMap::new();
        for mut session in sessions {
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
                }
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
            group.needs_you |= session.status == SessionStatus::NeedsApproval;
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
        Ok(repos)
    }
}

struct Checkout {
    root: PathBuf,
    worktree: PathBuf,
    branch: Option<String>,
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

fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}
