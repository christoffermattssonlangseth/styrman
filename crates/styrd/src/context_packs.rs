//! Bounded, repo/area-scoped context for Styrman launches.
use super::{Daemon, worktrees::git};
use crate::peers::{AskOutcome, wait_for_reply};
use anyhow::{Context, Result, bail, ensure};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use styr_core::{
    ids::{AgentKind, SessionId},
    size::SizeAsk,
    usage::{QueuedStart, StartChoice, StartState},
};

const PACK_CAP: usize = 8000;

pub(super) fn cap(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].trim().to_owned()
}

/// The common Git directory identifies linked worktrees. The default area is
/// the relative folder, or '.' at the root. Explicit names match exactly.
pub(crate) fn scope(cwd: &Path, area: Option<&str>) -> Result<(String, String, PathBuf)> {
    let root = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?).canonicalize()?;
    let repo = git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let repo = PathBuf::from(repo)
        .canonicalize()?
        .to_string_lossy()
        .into_owned();
    let cwd = cwd.canonicalize()?;
    let default = cwd
        .strip_prefix(&root)
        .unwrap_or(Path::new(""))
        .to_string_lossy();
    let area = area
        .unwrap_or(if default.is_empty() { "." } else { &default })
        .trim();
    ensure!(
        !area.is_empty() && area.len() <= 256 && !area.contains(['\n', '\r']),
        "invalid area"
    );
    Ok((repo, area.to_owned(), root))
}

struct PackInFlight<'a> {
    daemon: &'a Daemon,
    key: (String, String),
}

impl Drop for PackInFlight<'_> {
    fn drop(&mut self) {
        self.daemon
            .pack_in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.key);
    }
}

pub(super) fn pack_launch(
    agent: AgentKind,
    root: &Path,
    message: &str,
) -> super::usage_queue::SessionLaunch {
    super::usage_queue::SessionLaunch {
        agent,
        cwd: root.to_string_lossy().into_owned(),
        prompt: Some(message.to_owned()),
        parent: None,
        workspace: None,
        worktree: false,
        base: None,
        size: super::sizes::SizeRequest::sized(Some(SizeAsk::Large)),
        size_prompt: None,
        device: "cli".into(),
        owner: None,
        goal: false,
        compare: None,
        area: None,
        include_handoffs: false,
        background: None,
        detached: true,
    }
}

impl Daemon {
    /// Single entry point for later routing consumers. Generate using a normal
    /// strong-model launcher, listen for the first completed reply, and cache
    /// only a clean snapshot. A changed file anywhere in the area invalidates
    /// a path pack; named areas conservatively cover the entire repo.
    pub(crate) async fn context_pack(
        self: &Arc<Self>,
        cwd: &Path,
        area: Option<&str>,
    ) -> Result<String> {
        let daemon = self.clone();
        let cwd = cwd.to_owned();
        let area = area.map(str::to_owned);
        tokio::spawn(async move {
            let launcher = daemon.clone();
            daemon
                .context_pack_async(&cwd, area.as_deref(), move |root, message| async move {
                    tokio::task::spawn_blocking(move || {
                        let agent = [AgentKind::Claude, AgentKind::Codex]
                            .into_iter()
                            .find(|a| crate::launcher::launchable_agents().contains(a))
                            .context("no strong agent installed")?;
                        launcher.submit_usage_session(
                            pack_launch(agent, &root, &message),
                            false,
                            false,
                        )
                    })
                    .await?
                })
                .await
        })
        .await?
    }

    /// Keep the usage decision in the ordinary queue. Cancel if it won't be
    /// launched within this synchronous request's budget, rather than leaving
    /// an orphaned helper that nobody is collecting.
    async fn await_pack_start(
        &self,
        mut start: QueuedStart,
        deadline: tokio::time::Instant,
    ) -> Result<SessionId> {
        loop {
            match start.state {
                StartState::Started => return start.session.context("pack helper has no session"),
                StartState::Canceled | StartState::Failed => bail!(
                    "context pack start did not complete: {}",
                    start.note.unwrap_or(start.reason)
                ),
                _ => {}
            }
            if tokio::time::Instant::now() >= deadline && start.state.pending() {
                if self
                    .decide_start(
                        &start.id,
                        None,
                        StartChoice::Cancel,
                        styr_core::event::now_ms(),
                    )
                    .is_ok()
                {
                    bail!(
                        "context pack start timed out waiting for usage: {}",
                        start.reason
                    );
                }
                // If a launch raced the cancel, collect its session and close it.
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            start = self.usage_start(&start.id, None)?;
        }
    }

    #[cfg(test)]
    async fn context_pack_with(
        self: &Arc<Self>,
        cwd: &Path,
        area: Option<&str>,
        launch: impl FnOnce(&Path, &str) -> Result<std::result::Result<SessionId, QueuedStart>>,
    ) -> Result<String> {
        self.context_pack_async(cwd, area, |root, message| {
            std::future::ready(launch(&root, &message))
        })
        .await
    }

    async fn context_pack_async<F, Fut>(
        self: &Arc<Self>,
        cwd: &Path,
        area: Option<&str>,
        launch: F,
    ) -> Result<String>
    where
        F: FnOnce(PathBuf, String) -> Fut,
        Fut: std::future::Future<Output = Result<std::result::Result<SessionId, QueuedStart>>>,
    {
        let (repo, area, root) = scope(cwd, area)?;
        let key = (repo.clone(), area.clone());
        ensure!(
            self.pack_in_flight
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(key.clone()),
            "a context pack is already being prepared for this repo and area"
        );
        let _in_flight = PackInFlight { daemon: self, key };
        let commit = git(&root, &["rev-parse", "HEAD"])?;
        let literal = format!(":(literal){area}");
        let path = if Path::new(&area).components().all(|c| {
            matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        }) && git(&root, &["ls-files", "--", &literal])
            .is_ok_and(|paths| !paths.is_empty())
        {
            literal
        } else {
            ".".into()
        };
        let clean = || {
            git(
                &root,
                &["status", "--porcelain", "--untracked-files=no", "--", "."],
            )
            .map(|s| s.is_empty())
            .unwrap_or(false)
        };
        let initially_clean = clean();
        let cached = self.lock().store.pack(&repo, &area)?;
        if let Some((old, text)) = cached {
            if initially_clean
                && git(
                    &root,
                    &[
                        "diff",
                        "--name-only",
                        &old,
                        &commit,
                        "--",
                        &path,
                        ":(glob)**/AGENTS.md",
                        ".styrman/checks.toml",
                        "scripts/check",
                    ],
                )
                .is_ok_and(|s| s.is_empty())
                // The pack may name dependencies outside its area. Also
                // invalidate when any explicitly mentioned repo path changed.
                && git(&root, &["diff", "--name-only", "-z", "--no-renames", &old, &commit, "--", "."])
                    .is_ok_and(|s| !s.split_terminator('\0').any(|path| text.contains(path)))
            {
                return Ok(cap(&text, PACK_CAP));
            }
        }
        let message = format!(
            "Prepare a concise context pack for repository area {area:?}. Identify exact files (write their full repository-relative paths) and functions, one line each, how they fit, AGENTS.md rules, the repository test command (styr check if available), and pitfalls. Read only; do not modify any files. Reply with only the pack, under 1500 words."
        );
        let mut bus = self.subscribe();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
        let session = match launch(root.clone(), message.clone()).await? {
            Ok(session) => session,
            Err(start) => self.await_pack_start(start, deadline).await?,
        };
        let outcome = wait_for_reply(
            &mut bus,
            &session,
            &message,
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            None,
        )
        .await;
        // This was a dedicated, one-shot helper. Reuse its output rather than
        // leaving a strong-model session waiting indefinitely.
        if let Err(error) = self.end_session(&session) {
            tracing::debug!(%session, %error, "could not close context pack helper");
        }
        let text = match outcome {
            AskOutcome::Reply(text)
                if !text.trim().is_empty() && text != "(no text in the reply)" =>
            {
                cap(&text, PACK_CAP)
            }
            _ => bail!("agent did not return a context pack"),
        };
        if initially_clean && clean() && git(&root, &["rev-parse", "HEAD"])? == commit {
            self.lock().store.save_pack(&repo, &area, &commit, &text)?;
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use styr_core::size::{TaskSize, resolve};
    use styr_core::{
        event::{EventKind, EventSource, TurnEndReason},
        ipc::SessionUpdate,
    };

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init"]).unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "first").unwrap();
        git(dir.path(), &["add", "."]).unwrap();
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        dir
    }

    #[tokio::test]
    async fn pack_start_obeys_usage_limit_and_is_detached() {
        use styr_core::budget::{AgentBudget, Budget, BudgetOut};
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let now = styr_core::event::now_ms();
        let mut agent = AgentBudget::new("claude");
        agent.out = Some(BudgetOut {
            until_ms: Some(now + 60_000),
            seen_at_ms: now,
            message: "usage limit reached".into(),
            source: "test".into(),
        });
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: now,
            agents: vec![agent],
        });
        let launch = pack_launch(
            AgentKind::Claude,
            Path::new(env!("CARGO_MANIFEST_DIR")),
            "make a pack",
        );
        assert!(launch.detached);
        assert!(!launch.include_handoffs);
        assert_eq!(launch.size.size, Some(SizeAsk::Large));
        let start = d
            .submit_usage_session(launch.clone(), false, false)
            .unwrap()
            .unwrap_err();
        assert_eq!(start.agent, AgentKind::Claude);
        assert!(start.state.pending());
        assert!(d.summaries(true).unwrap().is_empty());
        let err = d
            .await_pack_start(start.clone(), tokio::time::Instant::now())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert_eq!(
            d.usage_start(&start.id, None).unwrap().state,
            StartState::Canceled
        );
        let restart = d
            .submit_usage_session(launch, false, false)
            .unwrap()
            .unwrap_err();
        d.recover_usage_queue().unwrap();
        assert_eq!(
            d.usage_start(&restart.id, None).unwrap().state,
            StartState::Canceled
        );
    }

    #[tokio::test]
    async fn named_area_invalidates_against_the_whole_repo() {
        let dir = repo();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (repo, area, root) = scope(dir.path(), Some("daemon")).unwrap();
        let commit = git(&root, &["rev-parse", "HEAD"]).unwrap();
        d.lock()
            .store
            .save_pack(&repo, &area, &commit, "old pack")
            .unwrap();
        std::fs::create_dir(root.join("daemon")).unwrap();
        std::fs::write(root.join("daemon/scratch"), "untracked").unwrap();
        assert_eq!(
            d.context_pack_with(&root, Some("daemon"), |_, _| panic!("untracked file"))
                .await
                .unwrap(),
            "old pack"
        );
        std::fs::write(root.join("src/lib.rs"), "changed elsewhere").unwrap();
        git(&root, &["add", "src/lib.rs"]).unwrap();
        git(
            &root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "changed",
            ],
        )
        .unwrap();
        let result = d
            .context_pack_with(&root, Some("daemon"), |_, _| bail!("regeneration required"))
            .await;
        assert_eq!(result.unwrap_err().to_string(), "regeneration required");
    }

    #[tokio::test]
    async fn concurrent_packs_for_an_area_start_only_one_helper() {
        let dir = repo();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<(SessionId, String)>();
        let d2 = d.clone();
        let path = dir.path().to_owned();
        let first = tokio::spawn(async move {
            d2.context_pack_with(&path, Some("src"), |root, message| {
                let launch = crate::launcher::random_hex();
                let session = d2.launch_at_with_id(
                    AgentKind::Claude,
                    root.to_owned(),
                    Some(message.to_owned()),
                    "cli".into(),
                    None,
                    None,
                    launch,
                    None,
                    None,
                    None,
                    false,
                    |_, _, _, _, _| Ok("fake"),
                )?;
                tx.send((session.clone(), message.to_owned())).unwrap();
                Ok(Ok(session))
            })
            .await
        });
        let (session, message) = rx.await.unwrap();
        let err = d
            .context_pack_with(dir.path(), Some("src"), |_, _| panic!("duplicate launch"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already being prepared"), "{err}");
        let summary = d.summary(&session).unwrap().unwrap();
        let native = styr_core::ids::NativeSessionRef::new(summary.agent, summary.native_id);
        d.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Daemon,
            vec![
                EventKind::UserMessage {
                    text: message,
                    origin: styr_core::event::Origin::Terminal,
                    prompt_id: None,
                },
                EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::EndTurn,
                    last_message: Some("pack result".into()),
                },
            ],
        )
        .unwrap();
        assert_eq!(first.await.unwrap().unwrap(), "pack result");
        assert_eq!(
            d.context_pack_with(dir.path(), Some("src"), |_, _| panic!("cached"))
                .await
                .unwrap(),
            "pack result"
        );
    }

    #[tokio::test]
    async fn pack_uses_strong_launcher_caps_reuses_and_invalidates() {
        let dir = repo();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let make = |root: &Path, message: &str| -> Result<_> {
            let launch = crate::launcher::random_hex();
            let size = resolve(
                &d.size_table(),
                AgentKind::Claude,
                TaskSize::Large,
                None,
                None,
                None,
                Some("context pack"),
            );
            let id = d.launch_at_with_id(
                AgentKind::Claude,
                root.to_path_buf(),
                Some(message.to_owned()),
                "cli".into(),
                None,
                None,
                launch.clone(),
                Some(size),
                None,
                None,
                false,
                |_, _, command, _, _| {
                    assert!(command.contains("opus"), "{command}");
                    Ok("fake")
                },
            )?;
            assert_eq!(d.terminals.take_queued(&id).unwrap().text, message);
            let native = super::super::placeholder_native(AgentKind::Claude, &launch);
            d.ingest(
                &SessionUpdate::for_native(native),
                EventSource::Daemon,
                vec![
                    EventKind::UserMessage {
                        text: message.to_owned(),
                        origin: styr_core::event::Origin::Terminal,
                        prompt_id: None,
                    },
                    EventKind::TurnEnded {
                        turn: None,
                        reason: TurnEndReason::EndTurn,
                        last_message: Some(format!(
                            "support.txt: shared dependency\n{}",
                            "x".repeat(PACK_CAP + 100)
                        )),
                    },
                ],
            )?;
            Ok(Ok(id))
        };
        let first = d
            .context_pack_with(dir.path(), Some("src"), make)
            .await
            .unwrap();
        assert_eq!(first.len(), PACK_CAP);
        std::fs::write(dir.path().join("untracked.txt"), "scratch").unwrap();
        let again = d
            .context_pack_with(dir.path(), Some("src"), |_, _| {
                panic!("cache should be reused")
            })
            .await
            .unwrap();
        assert_eq!(first, again);
        std::fs::remove_file(dir.path().join("untracked.txt")).unwrap();
        std::fs::write(dir.path().join("unrelated.txt"), "unrelated").unwrap();
        git(dir.path(), &["add", "."]).unwrap();
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "unrelated",
            ],
        )
        .unwrap();
        assert_eq!(
            first,
            d.context_pack_with(dir.path(), Some("src"), |_, _| panic!(
                "unrelated commit should not invalidate"
            ))
            .await
            .unwrap()
        );
        std::fs::write(dir.path().join("support.txt"), "dependency").unwrap();
        git(dir.path(), &["add", "."]).unwrap();
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "dependency",
            ],
        )
        .unwrap();
        d.context_pack_with(dir.path(), Some("src"), make)
            .await
            .unwrap();
        assert_eq!(d.summaries(true).unwrap().len(), 2);
        std::fs::write(dir.path().join("src/lib.rs"), "changed").unwrap();
        git(dir.path(), &["add", "."]).unwrap();
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "changed",
            ],
        )
        .unwrap();
        let regenerated = d
            .context_pack_with(dir.path(), Some("src"), make)
            .await
            .unwrap();
        assert_eq!(regenerated.len(), PACK_CAP);
        assert_eq!(d.summaries(true).unwrap().len(), 3);
        std::fs::write(dir.path().join("AGENTS.md"), "new rules").unwrap();
        git(dir.path(), &["add", "."]).unwrap();
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "rules",
            ],
        )
        .unwrap();
        d.context_pack_with(dir.path(), Some("src"), make)
            .await
            .unwrap();
        assert_eq!(d.summaries(true).unwrap().len(), 4);
        // A dirty checkout never uses or replaces a clean cached pack.
        std::fs::write(dir.path().join("src/lib.rs"), "dirty").unwrap();
        d.context_pack_with(dir.path(), Some("src"), make)
            .await
            .unwrap();
        assert_eq!(d.summaries(true).unwrap().len(), 5);
        std::fs::write(dir.path().join("src/lib.rs"), "changed").unwrap();
        d.context_pack_with(dir.path(), Some("src"), |_, _| {
            panic!("clean cache should survive dirty generation")
        })
        .await
        .unwrap();
    }
}
