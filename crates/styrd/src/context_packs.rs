//! Bounded, repo/area-scoped context for Styrman launches.
use super::{Daemon, worktrees::git};
use crate::peers::{AskOutcome, ReplyPrompt, wait_for_reply};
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
use tokio::sync::watch;

const PACK_CAP: usize = 8000;
const PACK_TIMEOUT: Duration = Duration::from_secs(300);

pub(super) fn cap(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].trim().to_owned()
}

/// The common Git directory identifies linked worktrees. The default area is
/// the relative folder, or '.' at the root. Explicit names match exactly.
/// Blocking: async pack callers resolve this on the blocking pool.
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

fn clean(root: &Path) -> bool {
    git(
        root,
        &["status", "--porcelain", "--untracked-files=no", "--", "."],
    )
    .map(|s| s.is_empty())
    .unwrap_or(false)
}

// Keep the failure separate from the agent's prompt. The caller can continue
// with the original task and record the reason in the new session.
pub(super) fn pack_background(result: Result<String>) -> (Option<String>, Option<String>) {
    match result {
        Ok(context) => (Some(format!("Context pack (background):\n{context}")), None),
        Err(error) => (
            None,
            Some(format!(
                "Context pack could not be made: {error:#}. Starting without it."
            )),
        ),
    }
}

// A watch channel retains the result even if a waiter has not started polling yet.
pub(super) type PackResult = Option<std::result::Result<String, String>>;

struct PackInFlight<'a> {
    daemon: &'a Daemon,
    key: (String, String),
    result: watch::Sender<PackResult>,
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
        ladder_minutes: None,
        ladder_commit: None,
        size: super::sizes::SizeRequest::sized(Some(SizeAsk::Large)),
        size_prompt: None,
        routed: None,
        device: "cli".into(),
        owner: None,
        goal: false,
        compare: None,
        area: None,
        include_handoffs: false,
        background: None,
        pack_notice: None,
        detached: true,
        read_only: false,
        role: None,
        lead_name: None,
        agent_origin: false,
        allow_api_billing: false,
    }
}

impl Daemon {
    pub(super) fn record_launch_notice(&self, session: &SessionId, text: String) {
        self.record_notice(session, styr_core::event::Level::Warning, text);
    }

    pub(super) fn record_notice(
        &self,
        session: &SessionId,
        level: styr_core::event::Level,
        text: String,
    ) {
        use styr_core::event::{EventKind, EventSource, now_ms};
        // Address the event by session ID: the launched agent may already have
        // replaced its placeholder native ID with its real one.
        let event = (|| -> Result<_> {
            let mut g = self.lock();
            if !g.store.session(session)?.is_some_and(|s| s.shared) {
                return Ok(None);
            }
            Ok(Some(g.store.append(
                session,
                EventSource::Daemon,
                EventKind::Notice { level, text },
                now_ms(),
            )?))
        })();
        match event {
            Ok(Some(event)) => {
                let _ = self.bus.send(super::BusMsg::Event(event));
                self.notify_session_changed(session);
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(%session, %error, "could not record launch notice"),
        }
    }

    /// Single entry point for later routing consumers. Generate using a normal
    /// strong-model launcher, listen for the first completed reply, and cache
    /// only a clean snapshot. A changed file anywhere in the area invalidates
    /// a path pack; named areas conservatively cover the entire repo.
    pub(crate) async fn context_pack(
        self: &Arc<Self>,
        cwd: &Path,
        area: Option<&str>,
        source: Option<SessionId>,
    ) -> Result<String> {
        // A pack requested from an agent session is that agent's launch.
        let agent_caller = source.is_some();
        let parent = match source {
            Some(source) => self.goal_lead_for(&source)?,
            None => None,
        };
        let daemon = self.clone();
        let cwd = cwd.to_owned();
        let area = area.map(str::to_owned);
        tokio::spawn(async move {
            let launcher = daemon.clone();
            daemon
                .context_pack_async(
                    &cwd,
                    area.as_deref(),
                    PACK_TIMEOUT,
                    move |root, message| async move {
                        tokio::task::spawn_blocking(move || {
                            let agent = [AgentKind::Claude, AgentKind::Codex]
                                .into_iter()
                                .find(|a| crate::launcher::launchable_agents().contains(a))
                                .context("no strong agent installed")?;
                            let mut launch = pack_launch(agent, &root, &message);
                            launch.parent = parent;
                            launch.agent_origin = agent_caller;
                            launcher.submit_usage_session(launch, false, false)
                        })
                        .await?
                    },
                )
                .await
        })
        .await?
    }

    /// Keep the usage decision in the ordinary queue. Cancel if it won't be
    /// launched within this synchronous request's budget, rather than leaving
    /// an orphaned helper that nobody is collecting.
    async fn await_pack_start(
        &self,
        start: QueuedStart,
        deadline: tokio::time::Instant,
    ) -> Result<SessionId> {
        self.await_detached_start(start, deadline, "context pack")
            .await
    }

    pub(super) async fn await_detached_start(
        &self,
        mut start: QueuedStart,
        deadline: tokio::time::Instant,
        purpose: &str,
    ) -> Result<SessionId> {
        loop {
            match start.state {
                StartState::Started => {
                    return start
                        .session
                        .with_context(|| format!("{purpose} helper has no session"));
                }
                StartState::Canceled | StartState::Failed => bail!(
                    "{purpose} start did not complete: {}",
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
                        "{purpose} start timed out waiting for usage: {}",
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
        self.context_pack_async(cwd, area, PACK_TIMEOUT, |root, message| {
            std::future::ready(launch(&root, &message))
        })
        .await
    }

    async fn context_pack_async<F, Fut>(
        self: &Arc<Self>,
        cwd: &Path,
        area: Option<&str>,
        timeout: Duration,
        launch: F,
    ) -> Result<String>
    where
        F: FnOnce(PathBuf, String) -> Fut,
        Fut: std::future::Future<Output = Result<std::result::Result<SessionId, QueuedStart>>>,
    {
        let cwd = cwd.to_owned();
        let area = area.map(str::to_owned);
        let (repo, area, root) =
            tokio::task::spawn_blocking(move || scope(&cwd, area.as_deref())).await??;
        let key = (repo.clone(), area.clone());
        let flight = {
            let mut flights = self
                .pack_in_flight
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(result) = flights.get(&key) {
                Err(result.subscribe())
            } else {
                let (result, _) = watch::channel(None);
                flights.insert(key.clone(), result.clone());
                Ok(PackInFlight {
                    daemon: self,
                    key,
                    result,
                })
            }
        };
        let flight = match flight {
            Ok(flight) => flight,
            Err(mut result) => {
                return result
                    .wait_for(|r| r.is_some())
                    .await
                    .context("context pack preparation stopped")?
                    .as_ref()
                    .expect("wait_for returned a completed pack")
                    .clone()
                    .map_err(anyhow::Error::msg);
            }
        };
        let result = self.prepare_pack(&repo, &area, root, timeout, launch).await;
        flight.result.send_replace(Some(
            result
                .as_ref()
                .map(Clone::clone)
                .map_err(|error| format!("{error:#}")),
        ));
        result
    }

    async fn prepare_pack<F, Fut>(
        self: &Arc<Self>,
        repo: &str,
        area: &str,
        root: PathBuf,
        timeout: Duration,
        launch: F,
    ) -> Result<String>
    where
        F: FnOnce(PathBuf, String) -> Fut,
        Fut: std::future::Future<Output = Result<std::result::Result<SessionId, QueuedStart>>>,
    {
        let cached = self.lock().store.pack(repo, area)?;
        let (commit, initially_clean, reusable) = {
            let root = root.clone();
            let area = area.to_owned();
            tokio::task::spawn_blocking(move || {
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
                let initially_clean = clean(&root);
                let reusable = cached.and_then(|(old, text)| {
                    (initially_clean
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
                            .is_ok_and(|s| !s.split_terminator('\0').any(|path| text.contains(path))))
                    .then(|| cap(&text, PACK_CAP))
                });
                Ok::<_, anyhow::Error>((commit, initially_clean, reusable))
            })
            .await??
        };
        if let Some(text) = reusable {
            return Ok(text);
        }
        let message = format!(
            "Prepare a concise context pack for repository area {area:?}. Identify exact files (write their full repository-relative paths) and functions, one line each, how they fit, AGENTS.md rules, the repository test command (styr check if available), and pitfalls. Read only; do not modify any files. Reply with only the pack, under 1500 words."
        );
        let mut bus = self.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        let session = match launch(root.clone(), message.clone()).await? {
            Ok(session) => session,
            Err(start) => self.await_pack_start(start, deadline).await?,
        };
        let outcome = wait_for_reply(
            self,
            &mut bus,
            &session,
            (0, ReplyPrompt::StartupText(message)),
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            None,
        )
        .await;
        let deadline_elapsed = tokio::time::Instant::now() >= deadline;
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
            AskOutcome::TimedOut if deadline_elapsed => {
                bail!("context pack timed out waiting for the helper's reply")
            }
            AskOutcome::TimedOut => bail!("context pack helper stopped before replying"),
            AskOutcome::Failed(error) => bail!(
                "context pack helper failed{}",
                error.map(|e| format!(": {e}")).unwrap_or_default()
            ),
            _ => bail!("agent did not return a context pack"),
        };
        if initially_clean {
            let unchanged = tokio::task::spawn_blocking({
                let commit = commit.clone();
                move || {
                    Ok::<_, anyhow::Error>(
                        clean(&root) && git(&root, &["rev-parse", "HEAD"])? == commit,
                    )
                }
            })
            .await??;
            if unchanged {
                self.lock().store.save_pack(repo, area, &commit, &text)?;
            }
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

    fn fake_helper(d: &Arc<Daemon>, root: &Path, message: &str) -> Result<SessionId> {
        d.launch_at_with_id(
            AgentKind::Claude,
            root.to_owned(),
            Some(message.to_owned()),
            "cli".into(),
            None,
            None,
            crate::launcher::random_hex(),
            None,
            None,
            None,
            false,
            |_, _, _, _, _| Ok("fake"),
        )
    }

    fn fake_reply(d: &Daemon, session: &SessionId, message: String, fail: bool) {
        let summary = d.summary(session).unwrap().unwrap();
        let native = styr_core::ids::NativeSessionRef::new(summary.agent, summary.native_id);
        let mut events = vec![EventKind::UserMessage {
            text: message,
            origin: styr_core::event::Origin::Terminal,
            prompt_id: None,
        }];
        if fail {
            events.push(EventKind::Error {
                message: "fake agent failed".into(),
                fatal: false,
            });
        }
        events.push(EventKind::TurnEnded {
            turn: None,
            reason: if fail {
                TurnEndReason::Failed
            } else {
                TurnEndReason::EndTurn
            },
            last_message: Some("pack result".into()),
        });
        d.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Daemon,
            events,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn concurrent_packs_for_an_area_share_success_and_failure() {
        use styr_core::ipc::{Request, Response};
        for fail in [false, true] {
            let dir = repo();
            let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
            // No cache: sharing must work even for a dirty checkout.
            std::fs::write(dir.path().join("src/lib.rs"), "dirty").unwrap();
            let (tx, rx) = tokio::sync::oneshot::channel::<(SessionId, String)>();
            let d2 = d.clone();
            let path = dir.path().to_owned();
            let first = tokio::spawn(async move {
                d2.context_pack_with(&path, Some("src"), |root, message| {
                    let session = fake_helper(&d2, root, message)?;
                    tx.send((session.clone(), message.to_owned())).unwrap();
                    Ok(Ok(session))
                })
                .await
            });
            let (session, message) = rx.await.unwrap();
            // A real IPC request with the default area (src) joins the same flight.
            let path = dir.path().join("src");
            let d2 = d.clone();
            let second = tokio::spawn(async move {
                d2.handle(Request::ContextPack {
                    cwd: path,
                    area: None,
                    launch_id: None,
                })
                .await
            });
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if d.pack_in_flight
                        .lock()
                        .unwrap()
                        .values()
                        .any(|flight| flight.receiver_count() > 0)
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("second request never joined the flight");

            fake_reply(&d, &session, message, fail);
            let first = first.await.unwrap();
            let second = second.await.unwrap();
            if fail {
                let expected = first.unwrap_err().to_string();
                assert!(expected.contains("fake agent failed"), "{expected}");
                assert!(matches!(second, Response::Error { message } if message == expected));
            } else {
                assert_eq!(first.unwrap(), "pack result");
                assert!(matches!(second, Response::ContextText { text } if text == "pack result"));
            }
            assert_eq!(d.summaries(true).unwrap().len(), 1);
            assert!(d.pack_in_flight.lock().unwrap().is_empty());
            // No stale in-flight result or cached dirty/failed pack.
            assert_eq!(
                d.context_pack_with(dir.path(), Some("src"), |_, _| bail!("retry"))
                    .await
                    .unwrap_err()
                    .to_string(),
                "retry"
            );
        }
    }

    // Keep the sole blocking worker occupied. The async caller must yield,
    // rather than perform the Git operations itself on the runtime thread.
    async fn hold_blocking_worker() -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
        let (release, wait) = std::sync::mpsc::channel();
        let (entered, ready) = tokio::sync::oneshot::channel();
        let worker = tokio::task::spawn_blocking(move || {
            entered.send(()).unwrap();
            let _ = wait.recv();
        });
        ready.await.unwrap();
        (release, worker)
    }

    #[test]
    fn pack_scope_and_cache_checks_use_blocking_workers() {
        let dir = repo();
        let (repo, area, root) = scope(dir.path(), Some("src")).unwrap();
        let commit = git(&root, &["rev-parse", "HEAD"]).unwrap();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.lock()
            .store
            .save_pack(&repo, &area, &commit, "cached pack")
            .unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                let (release, worker) = hold_blocking_worker().await;
                let mut request = Box::pin(
                    d.context_pack_with(&root, Some(&area), |_, _| panic!("unexpected launch")),
                );
                assert!(
                    tokio::time::timeout(Duration::from_millis(30), &mut request)
                        .await
                        .is_err()
                );
                release.send(()).unwrap();
                worker.await.unwrap();
                assert_eq!(request.await.unwrap(), "cached pack");

                // Test the cache checks separately from scope resolution.
                let (release, worker) = hold_blocking_worker().await;
                let mut pack =
                    Box::pin(d.prepare_pack(&repo, &area, root, PACK_TIMEOUT, |_, _| {
                        std::future::ready(Err(anyhow::anyhow!("unexpected launch")))
                    }));
                assert!(
                    tokio::time::timeout(Duration::from_millis(30), &mut pack)
                        .await
                        .is_err()
                );
                release.send(()).unwrap();
                worker.await.unwrap();
                assert_eq!(pack.await.unwrap(), "cached pack");
            });
    }

    #[tokio::test]
    async fn failed_or_timed_out_pack_starts_worker_with_notice_and_original_task() {
        use styr_core::budget::Budget;
        use styr_core::event::Level;
        for time_out in [false, true] {
            let dir = repo();
            let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
            d.budget.lock().unwrap().fixture = Some(Budget {
                at_ms: styr_core::event::now_ms(),
                agents: vec![],
            });
            let failed_pack = d
                .context_pack_async(
                    dir.path(),
                    Some("src"),
                    if time_out {
                        Duration::ZERO
                    } else {
                        PACK_TIMEOUT
                    },
                    |root, message| {
                        let result = (|| {
                            let session = fake_helper(&d, &root, &message)?;
                            if !time_out {
                                fake_reply(&d, &session, message, true);
                            }
                            Ok(Ok(session))
                        })();
                        std::future::ready(result)
                    },
                )
                .await;
            let reason = if time_out {
                "timed out"
            } else {
                "fake agent failed"
            };
            let (background, pack_notice) = pack_background(failed_pack);
            assert!(background.is_none());
            let mut launch = pack_launch(AgentKind::Claude, dir.path(), "real task");
            launch.detached = false;
            launch.include_handoffs = true;
            launch.area = Some("src".into());
            launch.size = super::super::sizes::SizeRequest::sized(Some(SizeAsk::Small));
            launch.background = background;
            launch.pack_notice = pack_notice;
            let mut bus = d.subscribe();
            // Exercise the ordinary usage launcher; substitute only opening a real terminal.
            let id = d
                .launch_usage_session_with(
                    launch,
                    None,
                    |agent, launch, prompt, size, include_handoffs| {
                        assert_eq!(prompt.as_deref(), Some("real task"));
                        d.launch_at_with_id(
                            agent,
                            PathBuf::from(&launch.cwd),
                            prompt,
                            launch.device.clone(),
                            None,
                            None,
                            crate::launcher::random_hex(),
                            size,
                            None,
                            launch.area.as_deref(),
                            include_handoffs,
                            |_, _, _, _, _| Ok("fake"),
                        )
                    },
                )
                .unwrap();
            assert_eq!(d.terminals.take_queued(&id).unwrap().text, "real task");
            let matches_notice = |ev: &styr_core::event::Event| {
                ev.session == id
                    && ev.source == EventSource::Daemon
                    && matches!(&ev.kind, EventKind::Notice { level: Level::Warning, text }
                        if text.contains("Context pack could not be made") && text.contains(reason))
            };
            assert_eq!(
                d.events(&id, 0, 100)
                    .unwrap()
                    .iter()
                    .filter(|ev| matches_notice(ev))
                    .count(),
                1
            );
            assert!(std::iter::from_fn(|| bus.try_recv().ok()).any(|msg| {
                matches!(msg, super::super::BusMsg::Event(ev) if matches_notice(&ev))
            }));
        }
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
