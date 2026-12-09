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
