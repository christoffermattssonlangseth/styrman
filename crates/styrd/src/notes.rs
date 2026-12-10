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
    ) -> Result<()> {
        let text = text
            .map(|t| note_text(t, crate::prompts::MAX_PROMPT_CHARS))
            .transpose()?;
        ensure!(
            self.lock().store.edit_note(id, text, pinned, now_ms())?,
            "no note {id}"
        );
        self.notes_changed();
        Ok(())
    }

    pub(crate) fn delete_note(&self, id: i64) -> Result<()> {
        ensure!(self.lock().store.delete_note(id)?, "no note {id}");
        self.notes_changed();
        Ok(())
    }

    /// Add a proposal (as it is, or with the user's `text`).
    pub(crate) fn accept_note(&self, id: i64, text: Option<&str>) -> Result<()> {
        let text = text
            .map(|t| note_text(t, crate::prompts::MAX_PROMPT_CHARS))
            .transpose()?;
        ensure!(
            self.lock().store.accept_note(id, text, now_ms())?,
            "no proposal {id} (added or dismissed already?)"
        );
        self.notes_changed();
        Ok(())
    }

    pub(crate) fn dismiss_note(&self, id: i64) -> Result<()> {
        ensure!(
            self.lock().store.dismiss_note(id, now_ms())?,
            "no proposal {id} (added or dismissed already?)"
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
            self.dismiss_note(id)
        } else {
            self.delete_note(id)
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

    /// The notes as one rule per scope (their texts joined), for older apps.
    pub(crate) fn rules(&self) -> Result<Vec<Rule>> {
        let mut notes = self.lock().store.notes()?;
        notes.retain(|n| !n.proposed);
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
                    scope: n.scope,
                    text: n.text.trim().to_owned(),
                    updated_ms: n.updated_ms,
                }),
            }
        }
        rules.sort_by(|a, b| a.scope.cmp(&b.scope));
        Ok(rules)
    }

    /// Setting a rule (older apps, `styr rules set`): the folder's notes become
    /// this one text; empty deletes them. The folder is kept as given.
    pub(crate) fn set_rule(&self, scope: &str, text: &str) -> Result<()> {
        ensure!(
            text.chars().count() <= crate::prompts::MAX_PROMPT_CHARS,
            "rule text is too long"
        );
        let scope = if scope.is_empty() {
            String::new()
        } else {
            pipeline::folder(Path::new(scope))?
                .to_string_lossy()
                .into_owned()
        };
        self.lock()
            .store
            .replace_scope_notes(&scope, text.trim(), now_ms())?;
        self.notes_changed();
        Ok(())
    }
}

// Unlike standing rules, handoffs are historical context from a specific task.
const NOTE_CAP: usize = 6000;
pub(super) const HANDOFF_ASK: &str = "Write a short handoff note for the next agent: what was done, what is still open, and key files. Reply with only the note; do not edit anything. Keep it under 1000 words.";

use super::context_packs::{cap, scope};
use crate::peers::{AskOutcome, wait_for_reply};
use std::{sync::Arc, time::Duration};

impl Daemon {
    pub(crate) fn launch_context(
        &self,
        session: &SessionId,
        cwd: &Path,
        area: Option<&str>,
    ) -> Result<Option<String>> {
        let (repo, area, _) = match scope(cwd, area) {
            Ok(scope) => scope,
            Err(error) if area.is_some() => return Err(error),
            Err(_) => return Ok(None),
        };
        self.lock().store.set_session_area(session, &repo, &area)?;
        self.handoff_context(&repo, &area)
    }

    fn handoff_context(&self, repo: &str, area: &str) -> Result<Option<String>> {
        let rows = self.lock().store.handoffs(repo, area)?;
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
        let (repo, area) = self
            .lock()
            .store
            .session_area(session)?
            .context("not a Styrman-started repository session")?;
        let summary = self.summary(session)?.context("unknown session")?;
        ensure!(
            summary.shared && summary.accepts_prompts,
            "session is not accepting prompts"
        );
        let mut bus = self.subscribe();
        let prompt_id = crate::launcher::random_hex();
        self.send_prompt(session, HANDOFF_ASK, "cli".into(), Some(prompt_id.clone()))?;
        let outcome = wait_for_reply(&mut bus, session, HANDOFF_ASK, timeout, None).await;
        // A timed-out request must not surprise the user much later.
        self.terminals.remove_prompt(session, &prompt_id);
        self.prompts.remove_prompt(session, &prompt_id);
        let text = match outcome {
            AskOutcome::Reply(text)
                if !text.trim().is_empty() && text != "(no text in the reply)" =>
            {
                cap(&text, NOTE_CAP)
            }
            _ => bail!("agent did not return a handoff note"),
        };
        self.lock().store.save_handoff(
            session,
            &repo,
            &area,
            summary.agent.as_str(),
            &text,
            now_ms(),
        )?;
        Ok(text)
    }

    /// Best effort on a deliberate End or Handoff. Never hold up quitting a
    /// busy or unreachable agent or change the behavior of other shutdown paths.
    pub(crate) async fn try_handoff(self: &Arc<Self>, session: &SessionId) {
        if self
            .summary(session)
            .ok()
            .flatten()
            .is_some_and(|s| s.status == styr_core::SessionStatus::Waiting && s.accepts_prompts)
            && self.terminals.is_live(session)
            && !self.terminals.has_pending_prompt(session)
            && self
                .lock()
                .store
                .session_area(session)
                .ok()
                .flatten()
                .is_some()
        {
            if let Err(error) = self
                .request_handoff_with_timeout(session, Duration::from_secs(25))
                .await
            {
                tracing::warn!(%session, %error, "could not collect handoff note");
            }
        }
    }

    /// A process that has already exited cannot answer. Preserve its latest
    /// completed reply as explicitly labelled fallback context, if no note was
    /// collected. Never turn an agent's output into standing rules.
    pub(crate) fn handoff_after_exit(&self, session: &SessionId, agent: AgentKind) -> Result<()> {
        let g = self.lock();
        let Some((repo, area)) = g.store.session_area(session)? else {
            return Ok(());
        };
        if g.store.has_handoff(session)? {
            return Ok(());
        }
        let events = g.store.event_kinds(session)?;
        let Some(text) = events.iter().rev().find_map(|event| match event {
            styr_core::event::EventKind::TurnEnded {
                reason: styr_core::event::TurnEndReason::EndTurn,
                last_message: Some(text),
                ..
            } if !text.trim().is_empty() => Some(text),
            _ => None,
        }) else {
            return Ok(());
        };
        g.store.save_handoff(
            session,
            &repo,
            &area,
            &format!("{} (last reply, not a handoff note)", agent.as_str()),
            &cap(text, NOTE_CAP),
            now_ms(),
        )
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
        let reply = async {
            tokio::task::yield_now().await;
            assert_eq!(d.terminals.take_queued(&session).unwrap().text, HANDOFF_ASK);
            d.ingest(
                &SessionUpdate::for_native(native),
                EventSource::Daemon,
                vec![
                    EventKind::UserMessage {
                        text: HANDOFF_ASK.into(),
                        origin: Origin::Terminal,
                        prompt_id: None,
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
        assert!(prompt.ends_with("\n\nnext task"));
        let context = prompt.strip_suffix("\n\nnext task").unwrap();
        assert!(context.contains("claude, session"));
        assert!(context.contains("done, open, files"));
        assert!(context.len() <= NOTE_CAP);
        assert!(
            d.launch_context(&SessionId::from("unrelated"), dir.path(), Some("daemon"))
                .unwrap()
                .is_none()
        );
        assert!(d.notes_context(Some(dir.path())).unwrap().is_none());
    }

    #[tokio::test]
    async fn ending_a_waiting_session_requests_handoff() {
        use styr_core::event::{EventKind, EventSource, Origin, TurnEndReason};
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
        let native = super::super::placeholder_native(AgentKind::Claude, &launch);
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::EndTurn,
                last_message: Some("initial work".into()),
            }],
        )
        .unwrap();
        let fake = async {
            tokio::task::yield_now().await;
            assert_eq!(d.terminals.take_queued(&id).unwrap().text, HANDOFF_ASK);
            d.ingest(
                &SessionUpdate::for_native(native),
                EventSource::Daemon,
                vec![
                    EventKind::UserMessage {
                        text: HANDOFF_ASK.into(),
                        origin: Origin::Terminal,
                        prompt_id: None,
                    },
                    EventKind::TurnEnded {
                        turn: None,
                        reason: TurnEndReason::EndTurn,
                        last_message: Some("automatic handoff".into()),
                    },
                ],
            )
            .unwrap();
        };
        let (response, ()) = tokio::join!(
            d.handle(Request::EndSessions {
                ids: vec![id.clone()]
            }),
            fake
        );
        assert!(matches!(response, Response::Ok), "{response:?}");
        assert!(
            d.list_handoffs(dir.path(), None)
                .unwrap()
                .contains("automatic handoff")
        );
    }

    #[tokio::test]
    async fn exited_session_keeps_labelled_fallback_without_overwriting_note() {
        use styr_core::event::{EventKind, EventSource, TurnEndReason};
        use styr_core::ipc::SessionUpdate;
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
                None,
                true,
                |_, _, _, _, _| Ok("fake"),
            )
            .unwrap();
        let native = super::super::placeholder_native(AgentKind::Claude, &launch);
        d.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Daemon,
            vec![
                EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::EndTurn,
                    last_message: Some("completed work".into()),
                },
                EventKind::SessionEnded { reason: None },
            ],
        )
        .unwrap();
        let list = d.list_handoffs(dir.path(), None).unwrap();
        assert!(list.contains("last reply, not a handoff note"));
        assert!(list.contains("completed work"));
        let (repo, area, _) = scope(dir.path(), None).unwrap();
        d.lock()
            .store
            .save_handoff(&session, &repo, &area, "claude", "explicit note", now_ms())
            .unwrap();
        d.handoff_after_exit(&session, AgentKind::Claude).unwrap();
        let list = d.list_handoffs(dir.path(), None).unwrap();
        assert!(list.contains("explicit note"));
        assert!(!list.contains("completed work"));
        let other = tempfile::tempdir().unwrap();
        super::super::worktrees::git(other.path(), &["init"]).unwrap();
        assert!(
            d.list_handoffs(other.path(), None)
                .unwrap()
                .contains("No handoff notes")
        );
    }

    #[test]
    fn background_is_scoped_global_first_pinned_then_newest() {
        let d = daemon();
        let root = "/test-notes/repo";
        d.add_note("", "global", false, None).unwrap();
        let old = d.add_note(root, "older", false, None).unwrap();
        d.lock().store.edit_note(old, None, None, 0).unwrap();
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
        let rules = d.rules().unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].scope, "");
        assert_eq!(rules[1].text, "b\n\na");
        // Setting a rule replaces the folder's notes with it; empty removes them.
        d.set_rule("/test-notes/repo", "only this").unwrap();
        assert_eq!(d.rules().unwrap()[1].text, "only this");
        d.set_rule("/test-notes/repo", "  ").unwrap();
        assert_eq!(d.rules().unwrap().len(), 1);
        assert!(d.set_rule("relative", "x").is_err());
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
        d.dismiss_note(third.id).unwrap();
        let err = d.propose_note(&session, "fourth").unwrap_err();
        assert!(err.to_string().contains("last hour"), "{err}");

        // Accepted (edited): now every agent in the repo gets it.
        d.accept_note(note.id, Some("Never run hook_e2e: it hangs"))
            .unwrap();
        let context = d.notes_context(Some(&base)).unwrap().unwrap();
        assert!(
            context.ends_with("- Never run hook_e2e: it hangs"),
            "{context}"
        );
        assert!(!context.contains("second"));
        // A dismissed or accepted proposal can't be decided again.
        assert!(d.accept_note(third.id, None).is_err());
        assert!(d.dismiss_note(note.id).is_err());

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
