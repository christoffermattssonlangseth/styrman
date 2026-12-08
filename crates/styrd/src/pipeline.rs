use super::{BusMsg, Daemon};
use crate::policy::{Mode, Person, Role};
use anyhow::{Context, Result, bail, ensure};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::event::{EventKind, EventSource, Level, TextMode, TurnEndReason, now_ms};
use styr_core::ids::{AgentKind, SessionId};
use styr_core::ipc::SessionUpdate;
use styr_core::phone::{Rule, ServerMsg, Task, TaskState, UsageProvider, UsageWindow};

const RULE_HEADING: &str = "Rules from Styrman (the user's standing instructions):";
/// Told to every session the phone shows: the phone turns these lines into buttons.
pub(crate) const NEXT_STEPS: &str = "Styrman (the user's phone app): when you finish a turn and there is a real choice of what to do next, end your answer with a line `Next:` followed by 1 to 3 short bullets, each an instruction the user could give you (for example `- Have Codex review the change`). The phone shows them as buttons. Leave it out when there's no real choice; never invent options.";
const PAUSED: &str = "pipeline_paused";
const DEFAULT_SHORT_LIMIT: f64 = 0.90;
const DEFAULT_WEEKLY_LIMIT: f64 = 0.85;
const RESULT_CHARS: usize = 8_000;
pub(crate) const DEVICE: &str = "pipeline";

/// Resolve symlinks for real folders; normalize absolute paths even when a
/// folder is currently unavailable.
pub(super) fn folder(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "folder must be an absolute path");
    if let Ok(canonical) = path.canonicalize() {
        return Ok(canonical);
    }
    let mut normalized = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                normalized.pop();
                if normalized.as_os_str().is_empty() {
                    normalized.push("/");
                }
            }
            _ => {}
        }
    }
    // Resolve symlinks in the part that still exists (`/tmp` → `/private/tmp`).
    for ancestor in normalized.ancestors().skip(1) {
        if let Ok(canonical) = ancestor.canonicalize() {
            let rest = normalized.strip_prefix(ancestor).unwrap_or(Path::new(""));
            return Ok(canonical.join(rest));
        }
    }
    Ok(normalized)
}

fn task_text(text: &str) -> Result<&str> {
    let text = text.trim();
    ensure!(!text.is_empty(), "task text is empty");
    ensure!(
        text.chars().count() <= crate::prompts::MAX_PROMPT_CHARS - 128,
        "task text is too long"
    );
    Ok(text)
}

fn result_text(text: &str) -> String {
    text.trim().chars().take(RESULT_CHARS).collect()
}

pub(crate) struct Assignment {
    pub id: String,
    pub prompt_id: String,
    pub delivery_seq: Option<i64>,
    pub reply_id: Option<String>,
    pub reply: Option<String>,
}

fn check_task_actor(
    store: &crate::store::Store,
    task_id: &str,
    actor: Option<&Person>,
) -> Result<()> {
    if store.team_mode()? == Mode::Personal {
        return Ok(());
    }
    let Some(actor) = actor else {
        bail!("this device isn't linked to a person");
    };
    match actor.role {
        Role::Owner | Role::Approver => Ok(()),
        Role::Member => {
            if store.task_submitter(task_id)?.as_deref() == Some(actor.id.as_str()) {
                Ok(())
            } else {
                bail!("members can only modify tasks they submitted")
            }
        }
        Role::Viewer => bail!("viewers have read-only access"),
    }
}

impl Daemon {
    pub(crate) fn rules(&self) -> Result<Vec<Rule>> {
        self.lock().store.rules()
    }

    pub(crate) fn set_rule(&self, scope: &str, text: &str) -> Result<()> {
        ensure!(
            text.chars().count() <= crate::prompts::MAX_PROMPT_CHARS,
            "rule text is too long"
        );
        let scope = if scope.is_empty() {
            String::new()
        } else {
            folder(Path::new(scope))?.to_string_lossy().into_owned()
        };
        self.lock().store.set_rule(&scope, text, now_ms())
    }

    fn applicable_rules(&self, cwd: Option<&Path>) -> Result<Option<String>> {
        let cwd = cwd.map(folder).transpose()?;
        let mut rules = self.rules()?;
        rules.retain(|rule| {
            rule.scope.is_empty() || cwd.as_ref().is_some_and(|p| p.starts_with(&rule.scope))
        });
        rules.sort_by_key(|r| Path::new(&r.scope).components().count());
        if rules.is_empty() {
            return Ok(None);
        }
        let text = rules
            .iter()
            .map(|r| r.text.trim())
            .collect::<Vec<_>>()
            .join("\n\n");
        Ok(Some(format!("{RULE_HEADING}\n\n{text}")))
    }

    pub(super) fn applicable_context(&self, cwd: Option<&Path>) -> Result<Option<String>> {
        let rules = self.applicable_rules(cwd)?;
        let ideas = cwd
            .map(|path| self.idea_context(path))
            .transpose()?
            .flatten();
        Ok(match (rules, ideas) {
            (Some(rules), Some(ideas)) => Some(format!("{rules}\n\n{ideas}")),
            (rules, ideas) => rules.or(ideas),
        })
    }

    pub(crate) fn task_snapshot(&self) -> Result<(Vec<Task>, bool)> {
        let g = self.lock();
        Ok((
            g.store.tasks()?,
            g.store.meta(PAUSED)?.as_deref() != Some("false"),
        ))
    }

    pub(crate) fn tasks_message(&self) -> Result<ServerMsg> {
        let (tasks, paused) = self.task_snapshot()?;
        Ok(ServerMsg::Tasks { tasks, paused })
    }

    pub(crate) fn add_task(
        &self,
        path: &str,
        text: &str,
        by: &str,
        submitted_by: Option<&str>,
    ) -> Result<String> {
        let path = folder(Path::new(path))?;
        let id = SessionId::generate().0;
        self.lock().store.add_task(
            &id,
            &path.to_string_lossy(),
            task_text(text)?,
            by,
            submitted_by,
            now_ms(),
        )?;
        self.pipeline_changed();
        Ok(id)
    }

    pub(crate) fn update_task(
        &self,
        id: &str,
        text: Option<&str>,
        position: Option<i64>,
        actor: Option<&Person>,
    ) -> Result<()> {
        let position = position
            .map(usize::try_from)
            .transpose()
            .context("position must be non-negative")?;
        let mut g = self.lock();
        check_task_actor(&g.store, id, actor)?;
        g.store
            .update_task(id, text.map(task_text).transpose()?, position)?;
        drop(g);
        self.pipeline_changed();
        Ok(())
    }

    pub(crate) fn requeue_task(&self, id: &str, actor: Option<&Person>) -> Result<()> {
        let mut g = self.lock();
        check_task_actor(&g.store, id, actor)?;
        g.store.requeue_task(id)?;
        drop(g);
        self.pipeline_changed();
        Ok(())
    }

    pub(crate) fn set_pipeline_paused(&self, paused: bool) -> Result<()> {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        self.lock()
            .store
            .set_meta(PAUSED, if paused { "true" } else { "false" })?;
        self.pipeline_changed();
        Ok(())
    }

    pub(crate) fn set_worker(&self, id: &SessionId, on: bool) -> Result<()> {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        let mut g = self.lock();
        ensure!(
            g.store.session(id)?.is_some_and(|s| s.shared),
            "unknown shared session"
        );
        g.store.set_worker(id, on)?;
        drop(g);
        self.notify_session_changed(id);
        self.pipeline_changed();
        Ok(())
    }

    pub(crate) fn finish_pipeline_task(
        &self,
        id: &str,
        state: TaskState,
        result: Option<&str>,
        worker: Option<&SessionId>,
        actor: Option<&Person>,
    ) -> Result<()> {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
        let mut g = self.lock();
        if let Some(worker) = worker {
            ensure!(
                g.store.task_assignee(id)?.as_ref() == Some(worker),
                "task is assigned to another session"
            );
        } else {
            check_task_actor(&g.store, id, actor)?;
        }
        let result = result.map(result_text);
        let discard = g
            .store
            .finish_task(id, state, result.as_deref(), now_ms())?;
        drop(g);
        if let Some((worker, prompt)) = discard {
            self.discard_task_prompt(&worker, &prompt);
        }
        self.pipeline_changed();
        Ok(())
    }

    pub(super) fn discard_task_prompt(&self, worker: &SessionId, prompt: &str) {
        self.prompts.remove_prompt(worker, prompt);
        self.terminals.remove_prompt(worker, prompt);
    }

    pub(super) fn pipeline_changed(&self) {
        let _ = self.bus.send(BusMsg::TasksChanged);
    }

    pub(crate) fn wake_pipeline(&self) {
        let _ = self.bus.send(BusMsg::PipelineWake);
    }

    fn dispatch_tasks(&self, providers: &[UsageProvider]) -> Result<()> {
        let (short_limit, weekly_limit) = {
            let g = self.lock();
            if g.store.meta(PAUSED)?.as_deref() != Some("false") {
                return Ok(());
            }
            let limit = |key, default| -> Result<f64> {
                Ok(g.store
                    .meta(key)?
                    .and_then(|v| v.parse::<f64>().ok())
                    .filter(|v| (0.0..=1.0).contains(v))
                    .unwrap_or(default))
            };
            (
                limit("pipeline_limit_5h", DEFAULT_SHORT_LIMIT)?,
                limit("pipeline_limit_weekly", DEFAULT_WEEKLY_LIMIT)?,
            )
        };

        for summary in self.summaries(false)? {
            if !summary.worker || summary.status != SessionStatus::Waiting {
                continue;
            }
            let Some(cwd) = summary.cwd.as_deref() else {
                continue;
            };
            let Ok(cwd) = folder(cwd) else { continue };
            let provider = match summary.agent {
                AgentKind::Claude => "claude",
                AgentKind::Codex => "codex",
                AgentKind::Antigravity => "gemini",
                AgentKind::Pty => continue,
            };
            let usage = providers.iter().find(|p| p.id == provider);
            if usage.is_some_and(|p| {
                p.windows
                    .iter()
                    .any(|w| !under_limit(w, short_limit, weekly_limit))
            }) {
                continue;
            }

            let session = &summary.id;
            let gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
            let terminal = self.terminals.is_live(session);
            if (!terminal
                && !(summary.agent == AgentKind::Claude && self.prompts.is_waiting(session)))
                || self.prompts.queued(session) != 0
                || self.terminals.has_pending_prompt(session)
            {
                continue;
            }
            let assigned = {
                let mut g = self.lock();
                if g.store.meta(PAUSED)?.as_deref() != Some("false")
                    || g.trackers.get(session).map(|t| t.status()) != Some(SessionStatus::Waiting)
                    || !g
                        .store
                        .session(session)?
                        .is_some_and(|s| s.shared && s.worker && s.cwd == summary.cwd)
                {
                    continue;
                }
                let Some((id, text, prompt)) = g.store.claim_task(session, &cwd, now_ms())? else {
                    continue;
                };
                let prompt = crate::prompts::QueuedPrompt {
                    text: format!("Task from Styrman's pipeline (id {id}):\n\n{text}"),
                    device: DEVICE.into(),
                    id: Some(prompt),
                };
                if terminal {
                    self.terminals.enqueue(session, prompt);
                    true
                } else {
                    self.prompts.submit(session, prompt);
                    false
                }
            };
            drop(gate);
            self.pipeline_changed();
            if assigned {
                self.pump_terminal(session);
            }
            if usage.is_none() {
                let native =
                    styr_core::ids::NativeSessionRef::new(summary.agent, summary.native_id);
                self.ingest(
                    &SessionUpdate::for_native(native),
                    EventSource::Daemon,
                    vec![EventKind::Notice {
                        level: Level::Warning,
                        text: format!(
                            "Pipeline assigned a task without a Karv usage snapshot for {}.",
                            summary.agent
                        ),
                    }],
                )?;
            }
        }
        Ok(())
    }
}

fn under_limit(window: &UsageWindow, short: f64, weekly: f64) -> bool {
    let title = window.title.to_ascii_lowercase();
    let limit = if window.window_seconds == Some(604_800.0)
        || title.contains("week")
        || title.contains("7 day")
    {
        weekly
    } else if window.window_seconds == Some(18_000.0)
        || title.contains("5h")
        || title.contains("5 hour")
        || title.contains("5-hour")
    {
        short
    } else {
        return true;
    };
    window.used_fraction < limit
}

/// Track delivery by the generated prompt ID, never by a matching task title.
pub(super) fn on_event(
    store: &mut crate::store::Store,
    session: &SessionId,
    seq: Option<u64>,
    kind: &EventKind,
) -> Result<Option<String>> {
    if !matches!(
        kind,
        EventKind::SessionEnded { .. }
            | EventKind::SharingChanged { shared: false }
            | EventKind::Error { .. }
            | EventKind::UserMessage { .. }
            | EventKind::AssistantMessage { .. }
            | EventKind::TurnEnded { .. }
    ) {
        return Ok(None);
    }
    let Some(task) = store.assigned_task(session)? else {
        return Ok(None);
    };
    let failed = |message: &str| (TaskState::Failed, Some(result_text(message)));
    let (state, result) = match kind {
        EventKind::SessionEnded { reason } => {
            failed(reason.as_deref().unwrap_or("Worker session ended"))
        }
        EventKind::SharingChanged { shared: false } => failed("Worker session stopped sharing"),
        EventKind::Error { message, .. } => failed(message),
        EventKind::TurnEnded {
            reason: TurnEndReason::Failed,
            last_message,
            ..
        } => failed(last_message.as_deref().unwrap_or("Worker turn failed")),
        EventKind::UserMessage { prompt_id, .. }
            if prompt_id.as_deref() == Some(&task.prompt_id) =>
        {
            if task.delivery_seq.is_none()
                && let Some(seq) = seq
            {
                store.note_task_delivery(&task.id, seq)?;
            }
            return Ok(None);
        }
        _ if task.delivery_seq.is_none() => return Ok(None),
        EventKind::UserMessage { .. } => failed("A different prompt replaced the pipeline task"),
        EventKind::AssistantMessage {
            message,
            text,
            mode,
        } => {
            let mut reply =
                if *mode == TextMode::Delta && task.reply_id.as_deref() == Some(message.as_str()) {
                    task.reply.unwrap_or_default()
                } else {
                    String::new()
                };
            reply.extend(
                text.chars()
                    .take(RESULT_CHARS.saturating_sub(reply.chars().count())),
            );
            store.note_task_reply(&task.id, message.as_str(), &reply)?;
            return Ok(None);
        }
        EventKind::TurnEnded {
            reason: TurnEndReason::EndTurn,
            last_message,
            ..
        } => {
            let reply = last_message
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or(task.reply.as_deref());
            (TaskState::Done, reply.map(result_text))
        }
        EventKind::TurnEnded { reason, .. } => {
            failed(&format!("Worker turn ended with {reason:?}"))
        }
        _ => return Ok(None),
    };
    store.finish_task(&task.id, state, result.as_deref(), now_ms())?;
    Ok(Some(task.prompt_id))
}

pub(crate) async fn run(daemon: Arc<Daemon>, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut bus = daemon.subscribe();
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    loop {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = tick.tick() => {}
            msg = bus.recv() => match msg {
                Ok(BusMsg::PipelineWake | BusMsg::TasksChanged) |
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                _ => continue,
            },
        }
        let d = daemon.clone();
        let _ = tokio::task::spawn_blocking(move || {
            // Avoid reading the usage file for ordinary, paused sessions.
            let result = (|| {
                {
                    let g = d.lock();
                    if g.store.meta(PAUSED)?.as_deref() != Some("false")
                        || !g.store.has_queued_tasks()?
                    {
                        return Ok(());
                    }
                }
                d.dispatch_tasks(&crate::usage::read())
            })();
            if let Err(e) = result {
                tracing::warn!("pipeline dispatch: {e:#}");
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use styr_core::event::{Origin, StartKind};
    use styr_core::ids::{MessageId, NativeSessionRef};

    fn session(d: &Daemon, name: &str, cwd: &str) -> (NativeSessionRef, SessionId) {
        let native = NativeSessionRef::new(AgentKind::Claude, name);
        let mut update = SessionUpdate::for_native(native.clone());
        update.cwd = Some(cwd.into());
        d.set_sharing(&native, true).unwrap();
        let (id, _) = d
            .ingest(
                &update,
                EventSource::Hook,
                vec![EventKind::SessionStarted {
                    agent: AgentKind::Claude,
                    native: native.clone(),
                    cwd: update.cwd.clone(),
                    workspace_roots: vec![],
                    model: None,
                    title: None,
                    start: StartKind::New,
                }],
            )
            .unwrap();
        (native, id)
    }

    fn emit(d: &Daemon, native: &NativeSessionRef, kinds: Vec<EventKind>) {
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Hook,
            kinds,
        )
        .unwrap();
    }

    fn turn_end() -> EventKind {
        EventKind::TurnEnded {
            reason: TurnEndReason::EndTurn,
            last_message: None,
            turn: None,
        }
    }

    async fn waiter(
        d: &Arc<Daemon>,
        id: &SessionId,
    ) -> tokio::task::JoinHandle<Option<crate::prompts::QueuedPrompt>> {
        let id_for_task = id.clone();
        let daemon = d.clone();
        let task = tokio::spawn(async move {
            daemon
                .wait_for_prompt(&id_for_task, Duration::from_secs(2))
                .await
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while !d.prompts.is_waiting(id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        task
    }

    #[test]
    fn rules_are_global_then_ancestors_and_empty_deletes() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.set_rule("/test-rules/repo", "inner").unwrap();
        d.set_rule("/test-rules/repo2", "unrelated").unwrap();
        d.set_rule("", "global").unwrap();
        d.set_rule("/test-rules", "outer").unwrap();
        let cwd = Path::new("/test-rules/repo/src");
        assert_eq!(
            d.applicable_rules(Some(cwd)).unwrap().unwrap(),
            format!("{RULE_HEADING}\n\nglobal\n\nouter\n\ninner")
        );
        d.set_rule("/test-rules/repo", "  ").unwrap();
        assert_eq!(
            d.applicable_rules(Some(cwd)).unwrap().unwrap(),
            format!("{RULE_HEADING}\n\nglobal\n\nouter")
        );
        assert!(d.set_rule("relative", "invalid").is_err());
    }

    #[tokio::test]
    async fn session_start_uses_each_agents_native_context_output() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), crate::default_adapters()).unwrap();
        let cwd = Path::new("/test-rules/repo");
        d.save_idea(styr_core::phone::Idea {
            id: "idea".into(),
            folder: "/test-rules".into(),
            text: "add a fixture".into(),
            created_ms: 1,
        })
        .unwrap();
        let ideas = d.idea_context(cwd).unwrap().unwrap();
        for with_rules in [false, true] {
            let text = if with_rules {
                d.set_rule("", "global").unwrap();
                d.set_rule("/test-rules/repo", "folder").unwrap();
                format!("{RULE_HEADING}\n\nglobal\n\nfolder\n\n{ideas}")
            } else {
                ideas.clone()
            };
            for (agent, payload) in [
                (
                    AgentKind::Claude,
                    serde_json::json!({"session_id":"claude", "cwd":cwd}),
                ),
                (
                    AgentKind::Codex,
                    serde_json::json!({"session_id":"codex", "cwd":cwd}),
                ),
                (
                    AgentKind::Antigravity,
                    serde_json::json!({"conversationId":"agy", "cwd":cwd}),
                ),
            ] {
                let hook = styr_core::adapter::RawHook {
                    agent,
                    payload,
                    event: "SessionStart".into(),
                    launched_by_styr: false,
                    agent_pid: None,
                    launch_id: None,
                    agent_version: None,
                    hook_timeout_secs: None,
                };
                let output = d.handle_hook(hook).await.stdout.unwrap();
                let expected = if agent == AgentKind::Antigravity {
                    serde_json::json!({"injectSteps":[{"systemMessage":{"systemMessage":text}}]})
                } else {
                    serde_json::json!({"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":text}})
                };
                assert_eq!(output, expected);
            }
            assert!(matches!(
                d.handle(styr_core::ipc::Request::RulesFor { cwd: cwd.into() }).await,
                styr_core::ipc::Response::Rules { text: Some(context) } if context == text
            ));
        }
    }

    #[tokio::test]
    async fn paused_and_unmarked_workers_stay_idle_then_only_one_task_is_assigned() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (native, worker) = session(&d, "worker", "/test-pipeline/repo");
        let (_, other) = session(&d, "other", "/test-pipeline/repo");
        let wait = waiter(&d, &worker).await;
        let other_wait = waiter(&d, &other).await;
        let first = d.add_task("/test-pipeline", "first", "mac", None).unwrap();
        let next = d
            .add_task("/test-pipeline", "next", "phone:test", None)
            .unwrap();
        d.dispatch_tasks(&[]).unwrap();
        assert!(d.task_snapshot().unwrap().1);
        assert!(!wait.is_finished());
        d.set_pipeline_paused(false).unwrap();
        d.dispatch_tasks(&[]).unwrap();
        assert!(!wait.is_finished());
        d.set_worker(&worker, true).unwrap();
        d.dispatch_tasks(&[]).unwrap();
        let prompt = wait.await.unwrap().unwrap();
        assert_eq!(
            prompt.text,
            format!("Task from Styrman's pipeline (id {first}):\n\nfirst")
        );
        assert!(!other_wait.is_finished());
        d.dispatch_tasks(&[]).unwrap();
        emit(&d, &native, vec![turn_end()]);
        let (tasks, _) = d.task_snapshot().unwrap();
        assert_eq!(
            tasks[0].state,
            TaskState::Assigned,
            "a prior turn cannot finish an undelivered task"
        );
        assert_eq!(tasks[1].state, TaskState::Queued);
        assert_eq!(tasks[1].id, next);
        emit(
            &d,
            &native,
            vec![
                EventKind::UserMessage {
                    text: prompt.text,
                    origin: Origin::Remote(prompt.device),
                    prompt_id: prompt.id,
                },
                EventKind::AssistantMessage {
                    message: MessageId::from("reply"),
                    text: "  the result  ".into(),
                    mode: TextMode::Final,
                },
                turn_end(),
            ],
        );
        let (tasks, _) = d.task_snapshot().unwrap();
        assert_eq!(tasks[0].state, TaskState::Done);
        assert_eq!(tasks[0].result.as_deref(), Some("the result"));
        assert_eq!(tasks[0].assignee.as_ref(), Some(&worker));
        other_wait.abort();
    }

    #[test]
    fn queue_order_outcomes_and_restart() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("pipeline.db");
        let (worker, interrupted);
        {
            let d = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
            let (native, id) = session(&d, "worker", "/test-pipeline/repo");
            worker = id;
            d.set_worker(&worker, true).unwrap();
            let first = d.add_task("/test-pipeline", "first", "mac", None).unwrap();
            let second = d.add_task("/test-pipeline", "second", "mac", None).unwrap();
            d.update_task(&second, Some("moved"), Some(0), None)
                .unwrap();
            {
                let mut g = d.lock();
                let (id, text, _) = g
                    .store
                    .claim_task(&worker, Path::new("/test-pipeline/repo"), now_ms())
                    .unwrap()
                    .unwrap();
                assert_eq!((id, text), (second.clone(), "moved".to_owned()));
                assert!(
                    g.store
                        .claim_task(&worker, Path::new("/test-pipeline/repo"), now_ms())
                        .unwrap()
                        .is_none()
                );
            }
            emit(
                &d,
                &native,
                vec![EventKind::SessionEnded {
                    reason: Some("wrapper closed".into()),
                }],
            );
            let (tasks, _) = d.task_snapshot().unwrap();
            assert_eq!(tasks[0].result.as_deref(), Some("wrapper closed"));
            d.requeue_task(&second, None).unwrap();
            d.finish_pipeline_task(&first, TaskState::Cancelled, None, None, None)
                .unwrap();
            interrupted = d
                .lock()
                .store
                .claim_task(&worker, Path::new("/test-pipeline/repo"), now_ms())
                .unwrap()
                .unwrap()
                .0;
            assert_eq!(interrupted, second);
        }
        let d = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        assert!(d.summary(&worker).unwrap().unwrap().worker);
        let task = d
            .task_snapshot()
            .unwrap()
            .0
            .into_iter()
            .find(|t| t.id == interrupted)
            .unwrap();
        assert_eq!(task.state, TaskState::Failed);
        assert!(task.result.unwrap().contains("restarted"));
    }

    #[test]
    fn usage_limits_are_strict_and_use_the_window_duration() {
        let window: UsageWindow = serde_json::from_value(serde_json::json!({
            "title": "Rolling", "window_seconds": 18000, "used_fraction": 0.9,
            "resets_at_ms": 0, "rolling": true
        }))
        .unwrap();
        assert!(!under_limit(
            &window,
            DEFAULT_SHORT_LIMIT,
            DEFAULT_WEEKLY_LIMIT
        ));
        let weekly = UsageWindow {
            title: "Weekly".into(),
            window_seconds: None,
            used_fraction: 0.84,
            ..window
        };
        assert!(under_limit(
            &weekly,
            DEFAULT_SHORT_LIMIT,
            DEFAULT_WEEKLY_LIMIT
        ));
    }

    #[test]
    fn team_mode_task_ownership_rules() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (owner, approver, alice, bob, viewer) = {
            let mut g = d.lock();
            let owner = g.store.add_person("o", "Owner", Role::Owner, 1).unwrap();
            let approver = g
                .store
                .add_person("ap", "Approver", Role::Approver, 2)
                .unwrap();
            let alice = g.store.add_person("a", "Alice", Role::Member, 3).unwrap();
            let bob = g.store.add_person("b", "Bob", Role::Member, 4).unwrap();
            let viewer = g.store.add_person("v", "Viewer", Role::Viewer, 5).unwrap();
            g.store.set_team_mode(Mode::Team).unwrap();
            (owner, approver, alice, bob, viewer)
        };

        let t = d
            .add_task("/test-pipeline", "alice task", "phone:d1", Some(&alice.id))
            .unwrap();

        // Another member, viewer, or unlinked device cannot update or cancel Alice's task.
        assert!(d.update_task(&t, Some("hijack"), None, Some(&bob)).is_err());
        assert!(
            d.update_task(&t, Some("hijack"), None, Some(&viewer))
                .is_err()
        );
        assert!(d.update_task(&t, Some("hijack"), None, None).is_err());
        assert!(
            d.finish_pipeline_task(&t, TaskState::Cancelled, None, None, Some(&bob))
                .is_err()
        );

        // Alice can update, cancel, and requeue her own task.
        d.update_task(&t, Some("alice updated"), None, Some(&alice))
            .unwrap();
        d.finish_pipeline_task(&t, TaskState::Cancelled, None, None, Some(&alice))
            .unwrap();
        assert!(d.requeue_task(&t, Some(&bob)).is_err());
        d.requeue_task(&t, Some(&alice)).unwrap();

        // Approver and owner can modify any task.
        d.update_task(&t, Some("approver edit"), None, Some(&approver))
            .unwrap();
        d.finish_pipeline_task(&t, TaskState::Cancelled, None, None, Some(&approver))
            .unwrap();
        d.requeue_task(&t, Some(&owner)).unwrap();
    }

    #[test]
    fn team_mode_dispatch_filters_by_submitter_and_worker_owner() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, w_alice) = session(&d, "w_alice", "/test-pipeline/repo");
        let (_, w_bob) = session(&d, "w_bob", "/test-pipeline/repo");
        let (_, w_unowned) = session(&d, "w_unowned", "/test-pipeline/repo");
        let (approver, alice) = {
            let mut g = d.lock();
            g.store.add_person("o", "Owner", Role::Owner, 1).unwrap();
            let approver = g
                .store
                .add_person("ap", "Approver", Role::Approver, 2)
                .unwrap();
            let alice = g.store.add_person("a", "Alice", Role::Member, 3).unwrap();
            let bob = g.store.add_person("b", "Bob", Role::Member, 4).unwrap();
            g.store
                .set_session_started_by(&w_alice, Some(&alice.id))
                .unwrap();
            g.store
                .set_session_started_by(&w_bob, Some(&bob.id))
                .unwrap();
            // Steering needs workspace membership; the approver approves here.
            g.store
                .add_workspace("ws", "repo", Path::new("/test-pipeline"), 1)
                .unwrap();
            for (person, approves) in [(&alice.id, false), (&bob.id, false), (&approver.id, true)] {
                g.store
                    .set_workspace_person("ws", person, approves, false)
                    .unwrap();
            }
            g.store.set_team_mode(Mode::Team).unwrap();
            (approver, alice)
        };

        // 1. Task with no submitter is never dispatched in team mode, and notes why.
        let orphan = d
            .add_task("/test-pipeline", "no submitter", "mac", None)
            .unwrap();
        assert!(
            d.lock()
                .store
                .claim_task(&w_alice, Path::new("/test-pipeline/repo"), now_ms())
                .unwrap()
                .is_none()
        );
        let (tasks, _) = d.task_snapshot().unwrap();
        let orphan_row = tasks.iter().find(|t| t.id == orphan).unwrap();
        assert_eq!(orphan_row.state, TaskState::Queued);
        assert!(
            orphan_row
                .result
                .as_deref()
                .is_some_and(|r| r.contains("no submitter")),
            "{:?}",
            orphan_row.result
        );

        // 2. Member's task cannot go to another member's or unowned worker, only their own.
        let alice_task = d
            .add_task("/test-pipeline", "alice work", "phone:a", Some(&alice.id))
            .unwrap();
        assert!(
            d.lock()
                .store
                .claim_task(&w_bob, Path::new("/test-pipeline/repo"), now_ms())
                .unwrap()
                .is_none()
        );
        assert!(
            d.lock()
                .store
                .claim_task(&w_unowned, Path::new("/test-pipeline/repo"), now_ms())
                .unwrap()
                .is_none()
        );
        let claimed = d
            .lock()
            .store
            .claim_task(&w_alice, Path::new("/test-pipeline/repo"), now_ms())
            .unwrap()
            .unwrap();
        assert_eq!(claimed.0, alice_task);

        // 3. Approver's task can go to any worker (including Bob's).
        let approver_task = d
            .add_task(
                "/test-pipeline",
                "approver work",
                "phone:ap",
                Some(&approver.id),
            )
            .unwrap();
        let claimed = d
            .lock()
            .store
            .claim_task(&w_bob, Path::new("/test-pipeline/repo"), now_ms())
            .unwrap()
            .unwrap();
        assert_eq!(claimed.0, approver_task);
    }
}
