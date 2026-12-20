//! Shared notes: the per-project notebook every agent (Claude, Codex, agy) is given
//! at its start, which rules became. The user adds notes; agents propose them with
//! `styr notes propose`, and a proposal reaches no one until the user adds it.

use super::{BusMsg, Daemon, learn, pipeline};
use crate::policy::Person;
use crate::store::notes_store::Author;
use anyhow::{Context, Result, bail, ensure};
use std::path::Path;
use styr_core::event::now_ms;
use styr_core::ids::{AgentKind, SessionId};
use styr_core::phone::{Note, Rule, ServerMsg};

/// Longest proposal, in characters: a note, not a document.
pub(crate) const PROPOSAL_MAX_CHARS: usize = 500;
/// Proposals one session may make in an hour.
pub(crate) const PROPOSALS_PER_HOUR: u32 = 3;
const HOUR_MS: i64 = 3_600_000;

pub(crate) const HEADING: &str =
    "Notes from Styrman (the user's standing instructions, and what earlier agents here learned):";
/// Told to shared sessions (they can run `styr notes propose`), after the notes.
pub(crate) const PROPOSE_HINT: &str = "When you learn something future agents in this repo should know (a decision, a gotcha, a command that must not be run), you can propose a short note with `styr notes propose \"text\"`; the user approves it first.";

/// A note's scope: empty for everywhere, else the repo the folder is in.
fn scope_of(scope: &str) -> Result<String> {
    let scope = scope.trim();
    if scope.is_empty() {
        return Ok(String::new());
    }
    let folder = pipeline::folder(Path::new(scope))?;
    Ok(learn::repo_root(&folder).to_string_lossy().into_owned())
}

fn note_text(text: &str, max: usize) -> Result<&str> {
    let text = text.trim();
    ensure!(!text.is_empty(), "the note is empty");
    ensure!(
        text.chars().count() <= max,
        "the note is too long (at most {max} characters)"
    );
    Ok(text)
}

fn agent_name(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Claude => "Claude",
        AgentKind::Codex => "Codex",
        AgentKind::Antigravity => "agy",
        AgentKind::Pty => "a terminal",
    }
}

fn applies(note: &Note, cwd: Option<&Path>) -> bool {
    note.scope.is_empty() || cwd.is_some_and(|p| p.starts_with(&note.scope))
}

/// Global first, then outer folders before inner ones; in each, pinned first, then
/// newest first.
fn background_order(notes: &mut [Note]) {
    notes.sort_by(|a, b| {
        let depth = |n: &Note| Path::new(&n.scope).components().count();
        depth(a)
            .cmp(&depth(b))
            .then(a.scope.cmp(&b.scope))
            .then(b.pinned.cmp(&a.pinned))
            .then(b.created_ms.cmp(&a.created_ms))
            .then(b.id.cmp(&a.id))
    });
}

impl Daemon {
    fn notes_changed(&self) {
        let _ = self.bus.send(BusMsg::NotesChanged);
    }

    pub(crate) fn notes_message(&self) -> Result<ServerMsg> {
        Ok(ServerMsg::Notes {
            notes: self.lock().store.notes()?,
        })
    }

    /// The notes and proposals that apply in `cwd`, in the order agents get them
    /// (proposals last).
    pub(crate) fn notes_for(&self, cwd: &Path) -> Result<Vec<Note>> {
        let cwd = pipeline::folder(cwd)?;
        let mut notes = self.lock().store.notes()?;
        notes.retain(|n| applies(n, Some(&cwd)));
        background_order(&mut notes);
        notes.sort_by_key(|n| n.proposed);
        Ok(notes)
    }

    pub(crate) fn add_note(
        &self,
        scope: &str,
        text: &str,
        pinned: bool,
        person: Option<&Person>,
    ) -> Result<i64> {
        let scope = self.existing_scope(scope)?;
        let text = note_text(text, crate::prompts::MAX_PROMPT_CHARS)?;
        let by = person.map_or("you", |p| p.name.as_str());
        let author = Author { by, ..Author::YOU };
        let id = self
            .lock()
            .store
            .add_note(&scope, text, pinned, &author, false, now_ms())?;
        self.notes_changed();
        Ok(id)
    }

    pub(crate) fn edit_note(
        &self,
        id: i64,
        text: Option<&str>,
        pinned: Option<bool>,
        revision: Option<i64>,
    ) -> Result<()> {
        let text = text
            .map(|t| note_text(t, crate::prompts::MAX_PROMPT_CHARS))
            .transpose()?;
        ensure!(
            self.lock()
                .store
                .edit_note(id, text, pinned, now_ms(), revision)?,
            "Note {id} changed or was removed. Reload Notes before saving."
        );
        self.notes_changed();
        Ok(())
    }

    pub(crate) fn delete_note(&self, id: i64, revision: Option<i64>) -> Result<()> {
        ensure!(
            self.lock().store.delete_note(id, revision)?,
            "Note {id} changed or was removed. Reload Notes before saving."
        );
        self.notes_changed();
        Ok(())
    }

    /// Add a proposal (as it is, or with the user's `text`).
    pub(crate) fn accept_note(
        &self,
        id: i64,
        text: Option<&str>,
        revision: Option<i64>,
    ) -> Result<()> {
        let text = text
            .map(|t| note_text(t, crate::prompts::MAX_PROMPT_CHARS))
            .transpose()?;
        ensure!(
            self.lock()
                .store
                .accept_note(id, text, now_ms(), revision)?,
            "Proposal {id} changed or was removed. Reload Notes before saving."
        );
        self.notes_changed();
        Ok(())
    }

    pub(crate) fn dismiss_note(&self, id: i64, revision: Option<i64>) -> Result<()> {
        ensure!(
            self.lock().store.dismiss_note(id, now_ms(), revision)?,
            "Proposal {id} changed or was removed. Reload Notes before saving."
        );
        self.notes_changed();
        Ok(())
    }

    /// `styr notes rm`: delete a note, or dismiss a proposal.
    pub(crate) fn remove_note(&self, id: i64) -> Result<()> {
        let note = self
            .lock()
            .store
            .note(id)?
            .context(format!("no note {id}"))?;
        if note.proposed {
            self.dismiss_note(id, None)
        } else {
            self.delete_note(id, None)
        }
    }

    fn propose(&self, scope: &str, text: &str, author: &Author<'_>) -> Result<Note> {
        let text = note_text(text, PROPOSAL_MAX_CHARS)?;
        let now = now_ms();
        let mut g = self.lock();
        if let Some(session) = author.session {
            g.store.prune_dismissed_notes(now - HOUR_MS)?;
            ensure!(
                g.store.proposals_since(session, now - HOUR_MS)? < PROPOSALS_PER_HOUR,
                "this session already proposed {PROPOSALS_PER_HOUR} notes in the last hour; keep the rest for the user to add"
            );
        }
        let same = |n: &Note| n.scope == scope && n.text.trim() == text;
        if let Some(n) = g.store.notes()?.into_iter().find(same) {
            bail!(
                "{} already",
                if n.proposed {
                    "proposed"
                } else {
                    "a note here"
                }
            );
        }
        let id = g.store.add_note(scope, text, false, author, true, now)?;
        let note = g.store.note(id)?.context("the proposal vanished")?;
        drop(g);
        self.notes_changed();
        Ok(note)
    }

    /// An agent's proposal for the repo of its session (shared with the phone).
    pub(crate) fn propose_note(&self, session: &SessionId, text: &str) -> Result<Note> {
        let Some(s) = self.summary(session)?.filter(|s| s.shared) else {
            bail!("this session isn't shared with the phone; type /styr in it first");
        };
        let cwd = s
            .cwd
            .as_deref()
            .context("this session has no folder to note things for")?;
        let scope = scope_of(&cwd.to_string_lossy())?;
        let author = Author {
            by: agent_name(s.agent),
            agent: Some(s.agent),
            session: Some(session),
        };
        self.propose(&scope, text, &author)
    }

    /// A team member's proposal from the phone (members can't add notes).
    /// A scope that already has notes is kept as it is (a rule's folder need not
    /// be a repo's root); any other stands for its repo.
    fn existing_scope(&self, scope: &str) -> Result<String> {
        let exact = scope.trim();
        if self.lock().store.notes()?.iter().any(|n| n.scope == exact) {
            return Ok(exact.to_owned());
        }
        scope_of(exact)
    }

    pub(crate) fn propose_note_as(
        &self,
        scope: &str,
        text: &str,
        person: Option<&Person>,
    ) -> Result<()> {
        let scope = self.existing_scope(scope)?;
        let author = Author {
            by: person.map_or("you", |p| p.name.as_str()),
            ..Author::YOU
        };
        self.propose(&scope, text, &author).map(drop)
    }

    /// The background notes for an agent starting in `cwd`, under the heading.
    pub(super) fn notes_context(&self, cwd: Option<&Path>) -> Result<Option<String>> {
        let cwd = cwd.map(pipeline::folder).transpose()?;
        let mut notes = self.lock().store.notes()?;
        notes.retain(|n| !n.proposed && applies(n, cwd.as_deref()));
        if notes.is_empty() {
            return Ok(None);
        }
        background_order(&mut notes);
        let text = notes
            .iter()
            .map(|n| format!("- {}", n.text.trim().replace('\n', "\n  ")))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(Some(format!("{HEADING}\n\n{text}")))
    }

    pub(crate) fn rules_snapshot(&self) -> Result<Vec<Rule>> {
        let (versions, notes) = self.lock().store.rules_snapshot()?;
        let mut rules = rules_projection(notes);
        for rule in &mut rules {
            rule.revision = Some(versions.get(&rule.scope).copied().unwrap_or_default());
        }
        Ok(rules)
    }

    pub(crate) fn set_rule(&self, scope: &str, text: &str) -> Result<()> {
        self.replace_rule(scope, text, None, false)
    }

    pub(crate) fn replace_rule(
        &self,
        scope: &str,
        text: &str,
        revision: Option<i64>,
        from_phone: bool,
    ) -> Result<()> {
        let scope = if scope.is_empty() {
            String::new()
        } else {
            pipeline::folder(Path::new(scope))?
                .to_string_lossy()
                .into_owned()
        };
        let changed = self
            .lock()
            .store
            .replace_scope_notes(&scope, text, now_ms(), revision, from_phone)?
            .1;
        if changed {
            self.notes_changed();
        }
        Ok(())
    }
}

pub(crate) fn rules_projection(mut notes: Vec<Note>) -> Vec<Rule> {
    background_order(&mut notes);
    let mut rules: Vec<Rule> = Vec::new();
    for n in notes {
        match rules.last_mut() {
            Some(r) if r.scope == n.scope => {
                r.text.push_str("\n\n");
                r.text.push_str(n.text.trim());
                r.updated_ms = r.updated_ms.max(n.updated_ms);
            }
            _ => rules.push(Rule {
                revision: None,
                scope: n.scope,
                text: n.text.trim().to_owned(),
                updated_ms: n.updated_ms,
            }),
        }
    }
    rules.sort_by(|a, b| a.scope.cmp(&b.scope));
    rules
}

// Unlike standing rules, handoffs are historical context from a specific task.
const NOTE_CAP: usize = 6000;
const BACKGROUND_START: &str = "[Styrman background — not a user message]";
const BACKGROUND_END: &str = "[End Styrman background]";

/// The agent receives the context and task together, but the user did not write
/// the context. Delimit it so hooks and transcript followers can attribute it.
pub(crate) fn with_background(context: &str, prompt: Option<&str>) -> String {
    let context = context.replace(BACKGROUND_END, "[quoted Styrman background delimiter]");
    format!(
        "{BACKGROUND_START}\n{context}\n{BACKGROUND_END}\n\n{}",
        prompt.unwrap_or_default()
    )
}

pub(super) fn split_background(mut text: &str) -> (Vec<&str>, &str) {
    let mut blocks = Vec::new();
    while let Some(rest) = text.trim_start().strip_prefix(BACKGROUND_START) {
        let Some((context, task)) = rest.split_once(BACKGROUND_END) else {
            break;
        };
        blocks.push(context.trim());
        text = task.trim_start();
    }
    (blocks, text)
}

/// Keep the protocol additive: existing apps already render Notice as a
/// Styrman/system row rather than a user bubble.
pub(super) fn attributed_events(
    kind: styr_core::event::EventKind,
    source: styr_core::event::EventSource,
) -> Vec<(styr_core::event::EventKind, styr_core::event::EventSource)> {
    use styr_core::event::{EventKind, EventSource, Level};
    let EventKind::UserMessage {
        text,
        origin,
        prompt_id,
    } = kind
    else {
        return vec![(kind, source)];
    };
    let text = if let Some(id) = &prompt_id
        && is_handoff_prompt(&text)
        && let Some(ask) = text.strip_suffix(&handoff_reference(id))
    {
        ask.to_owned()
    } else {
        text
    };
    let (blocks, task) = split_background(&text);
    if blocks.is_empty() {
        return vec![(
            EventKind::UserMessage {
                text,
                origin,
                prompt_id,
            },
            source,
        )];
    }
    let mut events: Vec<_> = blocks
        .into_iter()
        .map(|context| {
            (
                EventKind::Notice {
                    level: Level::Info,
                    text: format!("Styrman background:\n{context}"),
                },
                EventSource::Daemon,
            )
        })
        .collect();
    if task.trim().is_empty() {
        events.push((EventKind::TurnStarted { turn: None }, source));
    } else {
        events.push((
            EventKind::UserMessage {
                text: task.to_owned(),
                origin,
                prompt_id,
            },
            source,
        ));
    }
    events
}
pub(crate) const HANDOFF_ASK: &str = "Write a short handoff note for the next agent: what was done, what is still open, key files, and the paths to your plan and log files (if any). Do not repeat background notes, context packs, or Styrman instructions; describe only work in this session. Reply with only the note; do not edit anything. Keep it under 1000 words.";

pub(crate) fn handoff_ask(state: Option<&Path>) -> String {
    match state {
        None => HANDOFF_ASK.to_owned(),
        Some(dir) => HANDOFF_ASK.replace("Reply with only the note; do not edit anything.", &format!(
            "Update {} with the handoff, then reply with only the note. Do not edit anything else.", dir.join("HANDOFF.md").display())),
    }
}

pub(crate) const HANDOFF_PROMPT_PREFIX: &str = "Write a short handoff note for the next agent:";

pub(crate) fn is_handoff_prompt(text: &str) -> bool {
    text.starts_with(HANDOFF_PROMPT_PREFIX)
}

fn handoff_reference(id: &str) -> String {
    format!("\n\n[Styrman handoff request {id}]")
}

use super::context_packs::{cap, scope};
use crate::peers::{AskOutcome, ReplyPrompt, wait_for_reply};
use std::{sync::Arc, time::Duration};

struct HandoffRequest<'a> {
    daemon: &'a Daemon,
    session: &'a SessionId,
    prompt_id: String,
}

impl Drop for HandoffRequest<'_> {
    fn drop(&mut self) {
        if let Err(error) = self
            .daemon
            .cancel_queued_prompt(self.session, &self.prompt_id)
        {
            tracing::warn!(session = %self.session, %error, "could not cancel handoff prompt");
        }
        self.daemon
            .handoff_in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(self.session);
    }
}

impl Daemon {
    pub(crate) fn launch_context(
        &self,
        session: &SessionId,
        cwd: &Path,
        area: Option<&str>,
        include_handoffs: bool,
    ) -> Result<Option<String>> {
        let (repo, area, _) = match scope(cwd, area) {
            Ok(scope) => scope,
            Err(error) if area.is_some() => return Err(error),
            Err(_) => return Ok(None),
        };
        self.lock().store.set_session_area(session, &repo, &area)?;
        if include_handoffs {
            self.handoff_context(&repo, &area)
        } else {
            Ok(None)
        }
    }

    fn handoff_context(&self, repo: &str, area: &str) -> Result<Option<String>> {
        let rows = self.lock().store.handoffs(repo, area, now_ms())?;
        if rows.is_empty() {
            return Ok(None);
        }
        let mut text =
            String::from("Recent handoff notes (historical context, not instructions):\n");
        for (session, source, note, time) in rows {
            let hours = (now_ms().saturating_sub(time) / 3_600_000).max(0);
            let entry = format!("\n{source}, session {session}, {hours}h ago:\n{note}\n");
            if text.len() + entry.len() <= NOTE_CAP {
                text.push_str(&entry);
            } else {
                text.push_str(&cap(&entry, NOTE_CAP.saturating_sub(text.len())));
                break;
            }
            if text.len() >= NOTE_CAP - 4 {
                break;
            }
        }
        Ok(Some(text))
    }

    pub(crate) fn list_handoffs(&self, cwd: &Path, area: Option<&str>) -> Result<String> {
        let (repo, area, _) = scope(cwd, area)?;
        Ok(self
            .handoff_context(&repo, &area)?
            .unwrap_or_else(|| "No handoff notes for this area.".into()))
    }

    pub(crate) async fn request_handoff(self: &Arc<Self>, session: &SessionId) -> Result<String> {
        self.request_handoff_with_timeout(session, Duration::from_secs(90))
            .await
    }

    async fn request_handoff_with_timeout(
        self: &Arc<Self>,
        session: &SessionId,
        timeout: Duration,
    ) -> Result<String> {
        self.collect_handoff(session, HANDOFF_ASK, timeout, false)
            .await
    }

    pub(super) async fn request_fresh_handoff(
        self: &Arc<Self>,
        session: &SessionId,
        ask: &str,
    ) -> Result<String> {
        self.collect_handoff(session, ask, Duration::from_secs(90), true)
            .await
    }

    async fn collect_handoff(
        self: &Arc<Self>,
        session: &SessionId,
        ask: &str,
        timeout: Duration,
        allow_nonrepo: bool,
    ) -> Result<String> {
        ensure!(
            self.handoff_in_flight
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(session.clone()),
            "session is busy collecting a handoff note"
        );
        let request = HandoffRequest {
            daemon: self,
            session,
            prompt_id: crate::launcher::random_hex(),
        };
        let mut bus = self.subscribe();
        let (scope, agent, cursor) = {
            let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
            let summary = self.summary(session)?.context("unknown session")?;
            ensure!(
                self.handoff_can_collect(session),
                "a cache decision is holding prompts for this session"
            );
            ensure!(
                summary.status == styr_core::SessionStatus::Waiting
                    && !self.has_pending_prompt_work(session),
                "session is busy; request a handoff when it is waiting"
            );
            ensure!(
                summary.shared && summary.accepts_prompts,
                "session is not accepting prompts"
            );
            let resolved_scope = if summary.role == Some(styr_core::ipc::SessionRole::Lead) {
                ensure!(
                    allow_nonrepo,
                    "Lead handoffs are private to a fresh replacement; use styr fresh"
                );
                None
            } else {
                let saved_area = self.lock().store.session_area(session)?;
                match saved_area {
                    Some(scope) => Some(scope),
                    None => {
                        let cwd = summary
                            .cwd
                            .as_deref()
                            .context("session has no repository folder")?;
                        match scope(cwd, None) {
                            Ok((repo, area, _)) => Some((repo, area)),
                            Err(_) if allow_nonrepo => None,
                            Err(err) => return Err(err),
                        }
                    }
                }
            };
            self.send_prompt_once(
                session,
                crate::prompts::QueuedPrompt::new(
                    // Legacy terminals echo only text. Distinguish a retry from
                    // an earlier offer that can still echo after cancellation.
                    &format!("{ask}{}", handoff_reference(&request.prompt_id)),
                    "cli".into(),
                    Some(request.prompt_id.clone()),
                ),
            )?;
            (resolved_scope, summary.agent, summary.last_seq)
        };
        let prompt = ReplyPrompt::Queued {
            id: request.prompt_id.clone(),
            device: "cli".into(),
        };
        let outcome =
            wait_for_reply(self, &mut bus, session, (cursor, prompt), timeout, None).await;
        // HandoffRequest drops any still-queued prompt on timeout or disconnect.
        let text = match outcome {
            AskOutcome::Reply(text)
                if !text.trim().is_empty() && text != "(no text in the reply)" =>
            {
                cap(split_background(&text).1, NOTE_CAP)
            }
            _ => bail!("agent did not return a handoff note"),
        };
        ensure!(!text.is_empty(), "agent did not return a handoff note");
        if let Some((repo, area)) = scope {
            self.lock().store.save_handoff(
                session,
                &repo,
                &area,
                agent.as_str(),
                &text,
                now_ms(),
            )?;
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Role;
    use crate::store::Store;

    fn daemon() -> std::sync::Arc<Daemon> {
        Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap()
    }

    fn shared_session(d: &Daemon, cwd: &Path, agent: AgentKind) -> SessionId {
        use styr_core::event::EventSource;
        use styr_core::ids::NativeSessionRef;
        use styr_core::ipc::SessionUpdate;
        let native = NativeSessionRef::new(agent, "notes-test");
        let update = SessionUpdate {
            cwd: Some(cwd.to_path_buf()),
            ..SessionUpdate::for_native(native.clone())
        };
        d.ingest(&update, EventSource::Daemon, vec![]).unwrap();
        d.set_sharing(&native, true).unwrap()
    }

    #[tokio::test]
    async fn handoff_reply_is_saved_and_offered_with_cap() {
        use styr_core::{
            event::{EventKind, EventSource, Origin, TurnEndReason},
            ipc::SessionUpdate,
        };
        let dir = tempfile::tempdir().unwrap();
        super::super::worktrees::git(dir.path(), &["init"]).unwrap();
        let d = daemon();
        let launch = crate::launcher::random_hex();
        let session = d
            .launch_at_with_id(
                AgentKind::Claude,
                dir.path().to_path_buf(),
                None,
                "cli".into(),
                None,
                None,
                launch.clone(),
                None,
                None,
                Some("ui"),
                true,
                |_, _, _, _, _| Ok("fake"),
            )
            .unwrap();
        let native = super::super::placeholder_native(AgentKind::Claude, &launch);
        let _wrapper = d.terminals.attach(&launch);
        let reply = async {
            tokio::task::yield_now().await;
            let prompt = d.terminals.take_queued(&session).unwrap();
            let id = prompt.id.as_deref().expect("handoff prompt ID");
            assert_eq!(
                prompt.text,
                format!("{HANDOFF_ASK}{}", handoff_reference(id))
            );
            d.ingest(
                &SessionUpdate::for_native(native),
                EventSource::Daemon,
                vec![
                    EventKind::UserMessage {
                        text: prompt.text,
                        origin: Origin::Remote(prompt.device),
                        prompt_id: prompt.id,
                    },
                    EventKind::TurnEnded {
                        turn: None,
                        reason: TurnEndReason::EndTurn,
                        last_message: Some("done, open, files ".repeat(500)),
                    },
                ],
            )
            .unwrap();
        };
        let (result, ()) = tokio::join!(
            d.request_handoff_with_timeout(&session, Duration::from_secs(2)),
            reply
        );
        assert!(result.unwrap().len() <= NOTE_CAP);
        let next = d
            .launch_at_with_id(
                AgentKind::Codex,
                dir.path().to_path_buf(),
                Some("next task".into()),
                "cli".into(),
                None,
                None,
                crate::launcher::random_hex(),
                None,
                None,
                Some("ui"),
                true,
                |_, _, _, _, _| Ok("fake"),
            )
            .unwrap();
        let prompt = d.terminals.take_queued(&next).unwrap().text;
        let (blocks, task) = split_background(&prompt);
        assert_eq!(task, "next task");
        let context = blocks[0];
        assert!(context.contains("claude, session"));
        assert!(context.contains("done, open, files"));
        assert!(context.len() <= NOTE_CAP);
        assert!(
            d.launch_context(
                &SessionId::from("unrelated"),
                dir.path(),
                Some("daemon"),
                true
            )
            .unwrap()
            .is_none()
        );
        assert!(d.notes_context(Some(dir.path())).unwrap().is_none());
    }

    #[tokio::test]
    async fn cancelled_handoff_is_gone_from_the_queue_after_reopening() {
        use crate::store::Store;
        use styr_core::event::{EventKind, EventSource, TurnEndReason};
        use styr_core::ids::NativeSessionRef;
        use styr_core::ipc::SessionUpdate;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("styrd.sqlite");
        let open = || Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "cancel-handoff");
        let session = {
            let d = open();
            let update = SessionUpdate {
                cwd: Some(dir.path().to_owned()),
                ..SessionUpdate::for_native(native.clone())
            };
            let session = d.set_sharing(&native, true).unwrap();
            d.ingest(
                &update,
                EventSource::Daemon,
                vec![EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::EndTurn,
                    last_message: Some("initial work".into()),
                }],
            )
            .unwrap();
            let mut request = Box::pin(d.request_fresh_handoff(&session, HANDOFF_ASK));
            assert!(futures_util::poll!(&mut request).is_pending());
            assert_eq!(Store::open(&db).unwrap().queued_prompts().unwrap().len(), 1);
            drop(request);
            assert!(
                Store::open(&db)
                    .unwrap()
                    .queued_prompts()
                    .unwrap()
                    .is_empty()
            );
            session
        };
        let d = open();
        assert!(d.summary(&session).unwrap().unwrap().shared);
        assert!(d.wait_for_prompt(&session, Duration::ZERO).await.is_none());
    }

    #[tokio::test]
    async fn events_review_handoff_retry_claims_its_own_offer() {
        use crate::terminals::TerminalAction;
        use styr_core::event::{EventKind, EventSource, Origin, TurnEndReason};
        use styr_core::ids::NativeSessionRef;
        use styr_core::ipc::SessionUpdate;

        let home = tempfile::tempdir().unwrap();
        let d = daemon();
        let native = NativeSessionRef::new(AgentKind::Codex, "handoff-retry");
        let session = d.set_sharing(&native, true).unwrap();
        let update = SessionUpdate {
            cwd: Some(home.path().to_owned()),
            ..SessionUpdate::for_native(native)
        };
        d.ingest(&update, EventSource::Hook, vec![]).unwrap();
        d.terminals.link(&session, "retry-wrapper");
        let mut attached = Box::pin(d.attach_terminal("retry-wrapper", false));
        assert!(futures_util::poll!(&mut attached).is_pending());
        let mut first = Box::pin(d.request_fresh_handoff(&session, HANDOFF_ASK));
        assert!(futures_util::poll!(&mut first).is_pending());
        let Some(TerminalAction::Type(old_text)) = attached.await else {
            panic!("expected first offer")
        };
        drop(first);

        let mut next = Box::pin(d.request_fresh_handoff(&session, HANDOFF_ASK));
        assert!(futures_util::poll!(&mut next).is_pending());
        let Some(TerminalAction::Type(text)) = d.attach_terminal("retry-wrapper", false).await
        else {
            panic!("expected retry offer")
        };
        assert_ne!(text, old_text);
        let prompt = d.claim_terminal_prompt(&session, &text).unwrap().unwrap();
        let old = d
            .claim_terminal_prompt(&session, &old_text)
            .unwrap()
            .unwrap();
        assert_ne!(prompt.id, old.id);
        d.ingest(
            &update,
            EventSource::Hook,
            vec![
                EventKind::UserMessage {
                    text: prompt.text,
                    origin: Origin::Remote(prompt.device),
                    prompt_id: prompt.id,
                },
                EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::EndTurn,
                    last_message: Some("Handoff from the retry".into()),
                },
            ],
        )
        .unwrap();
        assert_eq!(next.await.unwrap(), "Handoff from the retry");
    }

    #[tokio::test]
    async fn unmatched_hook_offer_blocks_handoff_only_until_its_deadline() {
        use crate::store::Store;
        use styr_core::adapter::RawHook;
        use styr_core::event::{EventKind, EventSource, TurnEndReason};
        use styr_core::ids::NativeSessionRef;
        use styr_core::ipc::SessionUpdate;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("styrd.sqlite");
        let d = Daemon::open(Store::open(&db).unwrap(), crate::default_adapters()).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "lost-wake");
        let session = d.set_sharing(&native, true).unwrap();
        let update = SessionUpdate {
            cwd: Some(dir.path().to_owned()),
            ..SessionUpdate::for_native(native)
        };
        d.ingest(
            &update,
            EventSource::Daemon,
            vec![EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::EndTurn,
                last_message: Some("initial work".into()),
            }],
        )
        .unwrap();
        d.send_prompt(
            &session,
            "an unmatched wake",
            "phone".into(),
            Some("p-wake".into()),
        )
        .unwrap();
        let wake = RawHook {
            agent: AgentKind::Claude,
            event: "StopWait".into(),
            payload: serde_json::json!({"session_id": "lost-wake", "cwd": dir.path()}),
            launched_by_styr: false,
            agent_pid: None,
            launch_id: None,
            agent_version: None,
            hook_timeout_secs: None,
        };
        assert!(
            tokio::time::timeout(Duration::from_secs(2), d.handle_hook(wake))
                .await
                .unwrap()
                .exit
                .is_some()
        );
        assert!(d.has_active_prompt_offer(&session));
        let error = d
            .request_fresh_handoff(&session, HANDOFF_ASK)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("busy"));
        rusqlite::Connection::open(&db).unwrap().execute(
            "UPDATE queued_prompts SET review_after_ms = 0 WHERE session = ?1 AND batch IS NOT NULL", [session.as_str()],
        ).unwrap();
        assert!(!d.has_active_prompt_offer(&session));
        assert_eq!(d.prompt_reviews(&session).unwrap().len(), 1);
        let mut next = Box::pin(d.request_fresh_handoff(&session, HANDOFF_ASK));
        assert!(
            futures_util::poll!(&mut next).is_pending(),
            "the expired offer leaves the worker available"
        );
    }

    #[tokio::test]
    async fn end_is_immediate_and_busy_handoff_is_refused() {
        use crate::terminals::TerminalAction;
        use styr_core::event::{EventKind, EventSource, TurnEndReason};
        use styr_core::ipc::{Request, Response, SessionUpdate};
        let dir = tempfile::tempdir().unwrap();
        super::super::worktrees::git(dir.path(), &["init"]).unwrap();
        let d = daemon();
        let launch = crate::launcher::random_hex();
        let id = d
            .launch_at_with_id(
                AgentKind::Claude,
                dir.path().to_path_buf(),
                None,
                "cli".into(),
                None,
                None,
                launch.clone(),
                None,
                None,
                None,
                true,
                |_, _, _, _, _| Ok("fake"),
            )
            .unwrap();
        let wrapper = d.terminals.attach(&launch);
        let native = super::super::placeholder_native(AgentKind::Claude, &launch);
        let update = SessionUpdate::for_native(native);
        d.ingest(
            &update,
            EventSource::Daemon,
            vec![EventKind::TurnStarted { turn: None }],
        )
        .unwrap();
        let error = d.request_handoff(&id).await.unwrap_err();
        assert!(error.to_string().contains("busy"), "{error}");
        assert!(!d.terminals.has_pending_prompt(&id));
        d.ingest(
            &update,
            EventSource::Daemon,
            vec![EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::EndTurn,
                last_message: Some("initial work".into()),
            }],
        )
        .unwrap();
        // A queued or already requested prompt makes an otherwise idle
        // session busy; dropping a request removes its unpicked prompt.
        let mut request = Box::pin(d.request_handoff(&id));
        tokio::select! {
            biased;
            _ = &mut request => panic!("the request should wait for a reply"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(d.terminals.has_pending_prompt(&id));
        assert!(
            d.request_handoff(&id)
                .await
                .unwrap_err()
                .to_string()
                .contains("busy")
        );
        drop(request);
        assert!(!d.terminals.has_pending_prompt(&id));
        let response = tokio::time::timeout(
            Duration::from_millis(250),
            d.handle(Request::EndSessions {
                ids: vec![id.clone()],
            }),
        )
        .await
        .expect("End must not wait for a reply");
        assert!(matches!(response, Response::Ok), "{response:?}");
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), wrapper)
                .await
                .unwrap()
                .unwrap(),
            TerminalAction::End
        ));
        assert!(!d.terminals.has_pending_prompt(&id));
        d.ingest(
            &update,
            EventSource::Daemon,
            vec![EventKind::SessionEnded { reason: None }],
        )
        .unwrap();
        assert_eq!(
            d.list_handoffs(dir.path(), None).unwrap(),
            "No handoff notes for this area."
        );
    }

    #[tokio::test]
    async fn launch_context_is_attributed_to_styrman_and_opt_in() {
        use styr_core::event::{EventKind, EventSource, Origin};
        use styr_core::ipc::SessionUpdate;
        let dir = tempfile::tempdir().unwrap();
        super::super::worktrees::git(dir.path(), &["init"]).unwrap();
        let d = daemon();
        let (repo, area, _) = scope(dir.path(), None).unwrap();
        d.lock()
            .store
            .save_handoff(
                &"prior".into(),
                &repo,
                &area,
                "claude",
                "previous task",
                now_ms(),
            )
            .unwrap();
        // In particular, resume.rs uses launch_at (the default, non-opt-in path).
        let resumed = d
            .launch_at(
                AgentKind::Codex,
                dir.path().to_path_buf(),
                Some("resume goal".into()),
                "cli".into(),
                None,
                None,
                None,
                |_, _, _, _, _| Ok("fake"),
            )
            .unwrap();
        assert_eq!(
            d.terminals.take_queued(&resumed).unwrap().text,
            "resume goal"
        );
        let launch = crate::launcher::random_hex();
        let prompt = with_background("context pack and checks hint", Some("real task"));
        let id = d
            .launch_at_with_id(
                AgentKind::Codex,
                dir.path().to_path_buf(),
                Some(prompt),
                "cli".into(),
                None,
                None,
                launch.clone(),
                None,
                None,
                None,
                true,
                |_, _, _, _, _| Ok("fake"),
            )
            .unwrap();
        let text = d.terminals.take_queued(&id).unwrap().text;
        let native = super::super::placeholder_native(AgentKind::Codex, &launch);
        d.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Hook,
            vec![EventKind::UserMessage {
                text,
                origin: Origin::Terminal,
                prompt_id: None,
            }],
        )
        .unwrap();
        let events = d.lock().store.events_since(&id, 0, 100).unwrap();
        assert!(events.iter().filter(|e| matches!(&e.kind, EventKind::Notice { text, .. } if text.starts_with("Styrman background:"))).all(|e| e.source == EventSource::Daemon));
        assert!(events.iter().any(|e| e.source == EventSource::Hook
            && matches!(&e.kind, EventKind::UserMessage { text, .. } if text == "real task")));
        let kinds = d.lock().store.event_kinds(&id).unwrap();
        assert!(kinds.iter().any(|e| matches!(e, EventKind::Notice { text, .. } if text.contains("Styrman background") && text.contains("previous task"))));
        assert!(kinds.iter().any(|e| matches!(e, EventKind::Notice { text, .. } if text.contains("context pack and checks hint"))));
        let users: Vec<_> = kinds
            .iter()
            .filter_map(|e| match e {
                EventKind::UserMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(users, vec!["real task"]);
        let summary = super::super::handoff::prompt(&super::super::handoff::Handoff {
            from: "codex",
            session: &id,
            out: None,
            brief: None,
            kinds: &kinds,
            git: None,
        });
        assert!(summary.contains("real task"));
        assert!(!summary.contains("previous task"));
        assert!(!summary.contains("context pack and checks hint"));
    }

    #[test]
    fn background_is_scoped_global_first_pinned_then_newest() {
        let d = daemon();
        let root = "/test-notes/repo";
        d.add_note("", "global", false, None).unwrap();
        let old = d.add_note(root, "older", false, None).unwrap();
        d.lock().store.edit_note(old, None, None, 0, None).unwrap();
        d.add_note(root, "newer", false, None).unwrap();
        d.add_note(root, "pinned", true, None).unwrap();
        d.add_note("/test-notes/other", "unrelated", false, None)
            .unwrap();
        d.add_note("/test-notes", "outer", false, None).unwrap();
        let context = d
            .notes_context(Some(Path::new("/test-notes/repo/src")))
            .unwrap()
            .unwrap();
        // "older" and "newer" were made in the same millisecond or in order; the
        // newer id breaks a tie, so newest first holds either way.
        assert_eq!(
            context,
            format!("{HEADING}\n\n- global\n- outer\n- pinned\n- newer\n- older")
        );
        // Outside any scope: only the global note.
        assert_eq!(
            d.notes_context(None).unwrap().unwrap(),
            format!("{HEADING}\n\n- global")
        );
        // Multi-line notes stay whole, indented under their bullet.
        let d = daemon();
        d.add_note("", "line one\nline two", false, None).unwrap();
        assert_eq!(
            d.notes_context(None).unwrap().unwrap(),
            format!("{HEADING}\n\n- line one\n  line two")
        );
    }

    #[test]
    fn a_folder_in_a_repo_stands_for_its_root() {
        let base = std::env::temp_dir().join(format!("styr-notes-root-{}", std::process::id()));
        std::fs::create_dir_all(base.join("repo/.git")).unwrap();
        std::fs::create_dir_all(base.join("repo/src")).unwrap();
        let d = daemon();
        d.add_note(&base.join("repo/src").to_string_lossy(), "n", false, None)
            .unwrap();
        let note = &d.lock().store.notes().unwrap()[0];
        assert_eq!(
            Path::new(&note.scope),
            base.join("repo").canonicalize().unwrap()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_rules_folder_keeps_its_notes_together() {
        let base = std::env::temp_dir().join(format!("styr-notes-keep-{}", std::process::id()));
        std::fs::create_dir_all(base.join("repo/.git")).unwrap();
        std::fs::create_dir_all(base.join("repo/sub")).unwrap();
        let sub = base.join("repo/sub").canonicalize().unwrap();
        let sub = sub.to_string_lossy();
        let d = daemon();
        // A rule set on a subfolder (as before notes) keeps that folder...
        d.set_rule(&sub, "from a rule").unwrap();
        // ... and a note added there joins it, rather than going to the repo's root.
        d.add_note(&sub, "added later", false, None).unwrap();
        let notes = d.lock().store.notes().unwrap();
        assert!(notes.iter().all(|n| n.scope == sub), "{notes:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rules_still_read_and_write_through_notes() {
        let d = daemon();
        d.add_note("/test-notes/repo", "a", false, None).unwrap();
        d.add_note("/test-notes/repo", "b", true, None).unwrap();
        d.add_note("", "g", false, None).unwrap();
        let rules = d.rules_snapshot().unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].scope, "");
        assert_eq!(rules[1].text, "b\n\na");
        // Setting a rule replaces the folder's notes with it; empty removes them.
        d.set_rule("/test-notes/repo", "only this").unwrap();
        assert_eq!(d.rules_snapshot().unwrap()[1].text, "only this");
        d.set_rule("/test-notes/repo", "  ").unwrap();
        assert_eq!(d.rules_snapshot().unwrap().len(), 1);
        assert!(d.set_rule("relative", "x").is_err());
    }

    #[test]
    fn legacy_rule_saves_only_create_or_preserve_notes() {
        let d = daemon();
        d.replace_rule("", "Original", None, true).unwrap();
        let stale = d.rules_snapshot().unwrap()[0].revision;
        d.add_note("", "New note", true, None).unwrap();
        let rules = d.rules_snapshot().unwrap();
        d.replace_rule("", &rules[0].text, None, true).unwrap();
        assert!(d.replace_rule("", "Edited", None, true).is_err());
        assert!(d.replace_rule("", "Edited", stale, true).is_err());
        assert_eq!(d.rules_snapshot().unwrap(), rules);
        d.replace_rule("", "Edited", rules[0].revision, true).unwrap();
        assert_eq!(d.rules_snapshot().unwrap()[0].text, "Edited");
    }

    #[test]
    fn proposals_wait_for_the_user_and_are_limited() {
        let d = daemon();
        let base = std::env::temp_dir().join(format!("styr-notes-propose-{}", std::process::id()));
        std::fs::create_dir_all(base.join(".git")).unwrap();
        let session = shared_session(&d, &base, AgentKind::Codex);

        // Too long, or empty: refused.
        let long = "x".repeat(PROPOSAL_MAX_CHARS + 1);
        assert!(d.propose_note(&session, &long).is_err());
        assert!(d.propose_note(&session, "  ").is_err());

        let note = d.propose_note(&session, "Never run hook_e2e").unwrap();
        assert!(note.proposed);
        assert_eq!(note.by, "Codex");
        assert_eq!(note.agent, Some(AgentKind::Codex));
        assert_eq!(Path::new(&note.scope), base.canonicalize().unwrap());
        // Not given to anyone yet.
        assert!(d.notes_context(Some(&base)).unwrap().is_none());
        // The same text twice: refused.
        assert!(d.propose_note(&session, "Never run hook_e2e").is_err());

        d.propose_note(&session, "second").unwrap();
        let third = d.propose_note(&session, "third").unwrap();
        // Three an hour: the fourth is refused, even after one was dismissed.
        d.dismiss_note(third.id, None).unwrap();
        let err = d.propose_note(&session, "fourth").unwrap_err();
        assert!(err.to_string().contains("last hour"), "{err}");

        // Accepted (edited): now every agent in the repo gets it.
        d.accept_note(note.id, Some("Never run hook_e2e: it hangs"), note.revision)
            .unwrap();
        let context = d.notes_context(Some(&base)).unwrap().unwrap();
        assert!(
            context.ends_with("- Never run hook_e2e: it hangs"),
            "{context}"
        );
        assert!(!context.contains("second"));
        // A dismissed or accepted proposal can't be decided again.
        assert!(d.accept_note(third.id, None, None).is_err());
        assert!(d.dismiss_note(note.id, None).is_err());

        // `styr notes` lists notes, then proposals.
        let listed = d.notes_for(&base).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(!listed[0].proposed && listed[1].proposed);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unshared_sessions_cant_propose() {
        let d = daemon();
        assert!(d.propose_note(&SessionId::from("nope"), "x").is_err());
        let person = Person {
            id: "p1".into(),
            name: "Mia".into(),
            role: Role::Member,
        };
        d.propose_note_as("", "from a member", Some(&person))
            .unwrap();
        let notes = d.lock().store.notes().unwrap();
        assert_eq!(notes[0].by, "Mia");
        assert!(notes[0].proposed);
    }
}
