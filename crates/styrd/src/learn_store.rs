//! SQLite persistence for approvals that learn: how often the user allowed or
//! denied each kind of request per repo, and their always-allow rules. The tables
//! are created and upgraded on open, with no schema version of their own.

use super::Store;
use anyhow::Result;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::path::Path;
use styr_core::event::CommandComparison;

const SCHEMA_LEARN: &str = r#"
CREATE TABLE IF NOT EXISTS approval_history (
    repo                TEXT NOT NULL,
    kind                TEXT NOT NULL,
    key                 TEXT NOT NULL,
    allows              INTEGER NOT NULL DEFAULT 0,
    denies              INTEGER NOT NULL DEFAULT 0,
    last_ms             INTEGER NOT NULL,
    snoozed_until_count INTEGER,
    PRIMARY KEY (repo, kind, key)
);
CREATE TABLE IF NOT EXISTS allow_rules (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    repo       TEXT NOT NULL,
    kind       TEXT NOT NULL,
    key        TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    worktrees  INTEGER NOT NULL DEFAULT 0,
    UNIQUE (repo, kind, key)
);
CREATE TABLE IF NOT EXISTS saved_answers (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    repo         TEXT NOT NULL,
    question_key TEXT NOT NULL,
    options_key  TEXT NOT NULL,
    question     TEXT NOT NULL,
    picks        TEXT NOT NULL,
    answer       TEXT NOT NULL,
    created_ms   INTEGER NOT NULL,
    UNIQUE (repo, question_key)
);
CREATE TABLE IF NOT EXISTS saved_answer_uses (
    session   TEXT NOT NULL,
    request   TEXT NOT NULL,
    answer_id INTEGER NOT NULL,
    PRIMARY KEY (session, request, answer_id)
);
"#;

pub(crate) fn init(conn: &rusqlite::Connection) -> Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute_batch(SCHEMA_LEARN)?;
    let has_worktrees = tx
        .prepare("SELECT 1 FROM pragma_table_info('allow_rules') WHERE name = 'worktrees'")?
        .exists([])?;
    if !has_worktrees {
        tx.execute_batch(
            "ALTER TABLE allow_rules ADD COLUMN worktrees INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// The user's answers to one kind of request in one repo.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DecisionCounts {
    pub allows: u32,
    pub denies: u32,
    /// "Not now" (or a removed rule): offer again only from this many allows.
    pub snoozed_until_count: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredAllowRule {
    pub id: i64,
    pub repo: String,
    pub kind: String,
    pub key: String,
    pub created_ms: i64,
    pub worktrees: bool,
}

/// The owner's kept answer to a question in a repo ("Don't ask me this again").
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredAnswer {
    pub id: i64,
    pub repo: String,
    /// The question, normalized: what the next ask is matched on.
    pub question_key: String,
    /// The options it was asked with: other options, no answer.
    pub options_key: String,
    pub question: String,
    /// The chosen options (normalized labels), one per line.
    pub picks: String,
    /// The answer in words, as it was given.
    pub answer: String,
    pub created_ms: i64,
}

const ANSWER_COLUMNS: &str =
    "id, repo, question_key, options_key, question, picks, answer, created_ms";

fn answer_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredAnswer> {
    Ok(StoredAnswer {
        id: r.get(0)?,
        repo: r.get(1)?,
        question_key: r.get(2)?,
        options_key: r.get(3)?,
        question: r.get(4)?,
        picks: r.get(5)?,
        answer: r.get(6)?,
        created_ms: r.get(7)?,
    })
}

pub(super) struct CommandFolder {
    pub cwd: String,
    pub repo: String,
}

pub(super) fn command_folder(path: &str) -> Option<CommandFolder> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return None;
    }
    let cwd = path.canonicalize().ok()?;
    let repo = crate::daemon::tokens::main_checkout(&cwd);
    Some(CommandFolder {
        cwd: cwd.to_str()?.to_owned(),
        repo: repo.to_str()?.to_owned(),
    })
}

impl Store {
    /// Keep an answer; its id. A question already answered in the repo gets the
    /// new answer (and options) under a new id: an id names one saved revision, so
    /// forgetting an old one (Undo on an earlier card) never forgets its replacement.
    pub(crate) fn save_answer(&mut self, answer: &StoredAnswer) -> Result<i64> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM saved_answers WHERE repo = ?1 AND question_key = ?2",
            params![answer.repo, answer.question_key],
        )?;
        tx.execute(
            "INSERT INTO saved_answers
                (repo, question_key, options_key, question, picks, answer, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                answer.repo,
                answer.question_key,
                answer.options_key,
                answer.question,
                answer.picks,
                answer.answer,
                answer.created_ms
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    /// The saved answers (their ids) an automatic answer to `request` used.
    pub(crate) fn record_saved_answer_uses(
        &self,
        session: &str,
        request: &str,
        ids: &[i64],
    ) -> Result<()> {
        for id in ids {
            self.conn.execute(
                "INSERT OR IGNORE INTO saved_answer_uses (session, request, answer_id)
                 VALUES (?1, ?2, ?3)",
                params![session, request, id],
            )?;
        }
        Ok(())
    }

    pub(crate) fn saved_answer_uses(&self, session: &str, request: &str) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT answer_id FROM saved_answer_uses
             WHERE session = ?1 AND request = ?2 ORDER BY answer_id",
        )?;
        Ok(stmt
            .query_map(params![session, request], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// One page for the app, newest first: at most `limit` answers with an id
    /// below `before`.
    pub(crate) fn saved_answers_page(
        &self,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<StoredAnswer>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ANSWER_COLUMNS} FROM saved_answers
             WHERE id < ?1 ORDER BY id DESC LIMIT ?2"
        ))?;
        Ok(stmt
            .query_map(
                params![before.unwrap_or(i64::MAX), limit as i64],
                answer_row,
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn saved_answers(&self) -> Result<Vec<StoredAnswer>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ANSWER_COLUMNS} FROM saved_answers ORDER BY repo, created_ms, id"
        ))?;
        Ok(stmt
            .query_map([], answer_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn saved_answer(
        &self,
        repo: &str,
        question_key: &str,
    ) -> Result<Option<StoredAnswer>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {ANSWER_COLUMNS} FROM saved_answers
                     WHERE repo = ?1 AND question_key = ?2"
                ),
                params![repo, question_key],
                answer_row,
            )
            .optional()?)
    }

    /// Forget an answer; the forgotten one, if it existed.
    pub(crate) fn delete_saved_answer(&mut self, id: i64) -> Result<Option<StoredAnswer>> {
        let answer = self
            .conn
            .query_row(
                &format!("SELECT {ANSWER_COLUMNS} FROM saved_answers WHERE id = ?1"),
                [id],
                answer_row,
            )
            .optional()?;
        if answer.is_some() {
            self.conn
                .execute("DELETE FROM saved_answers WHERE id = ?1", [id])?;
        }
        Ok(answer)
    }

    /// Full commands live only in the event store. The learning keys deliberately
    /// omit arguments and risky operations, both of which matter here.
    pub(crate) fn command_changes(
        &self,
        cwd: &Path,
        command: &str,
    ) -> Result<Option<CommandComparison>> {
        use crate::{command_diff, policy};
        use styr_core::event::EventKind;

        if command.len() > command_diff::MAX_BYTES {
            return Ok(None);
        }
        let Some(folder) = cwd.to_str().and_then(command_folder) else {
            return Ok(None);
        };
        let personal = self.team_mode()? == policy::Mode::Personal;
        // Bound the index walk *before* any JSON reads or repo filters, even
        // on a first visit. CROSS JOIN keeps the small recent set outermost.
        // "mac" is the owner-only local IPC answer. Skip requests with no
        // captured folder: today's session folder cannot establish it.
        let mut stmt = self.conn.prepare_cached(
            "WITH recent AS MATERIALIZED (
                 SELECT rowid AS id FROM events INDEXED BY events_catch_up_time
                 WHERE kind = 'permission_resolved'
                 ORDER BY at_ms DESC, session_id DESC, seq DESC LIMIT 512
             )
             SELECT q.body, json_extract(q.body, '$.command_cwd') = ?3
             FROM recent CROSS JOIN events a ON a.rowid = recent.id
             LEFT JOIN devices d ON d.id = json_extract(a.body, '$.by.device')
             LEFT JOIN people p ON p.id = d.person_id AND p.removed = 0
             CROSS JOIN events q ON q.rowid = (
                 SELECT r.rowid FROM events r WHERE r.session_id = a.session_id
                   AND r.kind = 'permission_requested' AND r.seq < a.seq
                   AND (CASE WHEN json_valid(r.body) THEN json_extract(r.body, '$.request') END)
                       = json_extract(a.body, '$.request')
                 ORDER BY r.seq DESC LIMIT 1)
             WHERE json_valid(a.body) AND json_valid(q.body)
               AND json_extract(a.body, '$.by.by') = 'phone'
               AND json_extract(a.body, '$.decided_by') IS NULL
               AND json_extract(a.body, '$.outcome.outcome') = 'selected'
               AND json_extract(a.body, '$.outcome.kind') IN ('allow_once', 'allow_always')
               AND (json_extract(a.body, '$.by.device') = 'mac' OR p.role = 'owner'
                    OR (?1 AND d.id IS NOT NULL AND d.person_id IS NULL))
               AND json_extract(q.body, '$.tool.kind') = 'execute'
               AND json_extract(q.body, '$.command_cwd') IS NOT NULL
               AND (json_extract(q.body, '$.command_repo') = ?2
                    OR (json_extract(q.body, '$.command_repo') IS NULL
                        AND json_extract(q.body, '$.command_cwd') = ?3))
             ORDER BY a.at_ms DESC, a.session_id DESC, a.seq DESC LIMIT 128",
        )?;
        let mut rows = stmt.query(params![personal, folder.repo, folder.cwd])?;
        let mut commands = Vec::new();
        while let Some(row) = rows.next()? {
            let body = row.get_ref(0)?.as_str()?;
            if let Ok(EventKind::PermissionRequested { tool, .. }) = serde_json::from_str(body)
                && let Some(previous) = policy::extract_command(&tool)
                && previous.len() <= command_diff::MAX_BYTES
            {
                commands.push((previous.to_owned(), row.get::<_, bool>(1)?));
            }
        }
        Ok(command_diff::compare(
            command,
            commands
                .iter()
                .map(|(command, same)| (command.as_str(), *same)),
        ))
    }

    /// Count one answer the user gave, and return the new totals.
    pub(crate) fn record_decision(
        &mut self,
        repo: &str,
        kind: &str,
        key: &str,
        allowed: bool,
        now_ms: i64,
    ) -> Result<DecisionCounts> {
        let (allow, deny) = if allowed { (1, 0) } else { (0, 1) };
        self.conn.execute(
            "INSERT INTO approval_history (repo, kind, key, allows, denies, last_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(repo, kind, key) DO UPDATE SET
                allows = allows + excluded.allows,
                denies = denies + excluded.denies,
                last_ms = excluded.last_ms",
            params![repo, kind, key, allow, deny, now_ms],
        )?;
        Ok(self.decision_counts(repo, kind, key)?.unwrap_or_default())
    }

    pub(crate) fn decision_counts(
        &self,
        repo: &str,
        kind: &str,
        key: &str,
    ) -> Result<Option<DecisionCounts>> {
        Ok(self
            .conn
            .query_row(
                "SELECT allows, denies, snoozed_until_count FROM approval_history
                 WHERE repo = ?1 AND kind = ?2 AND key = ?3",
                params![repo, kind, key],
                |r| {
                    Ok(DecisionCounts {
                        allows: r.get(0)?,
                        denies: r.get(1)?,
                        snoozed_until_count: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// Don't offer it again until it was allowed `more` times more.
    pub(crate) fn snooze_suggestion(
        &mut self,
        repo: &str,
        kind: &str,
        key: &str,
        more: u32,
        now_ms: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO approval_history (repo, kind, key, last_ms, snoozed_until_count)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(repo, kind, key) DO UPDATE SET
                snoozed_until_count = approval_history.allows + ?5",
            params![repo, kind, key, now_ms, more],
        )?;
        Ok(())
    }

    pub(crate) fn allow_rules(&self) -> Result<Vec<StoredAllowRule>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, repo, kind, key, created_ms, worktrees
             FROM allow_rules ORDER BY repo, kind, key, id",
        )?;
        Ok(stmt
            .query_map([], |r| {
                Ok(StoredAllowRule {
                    id: r.get(0)?,
                    repo: r.get(1)?,
                    kind: r.get(2)?,
                    key: r.get(3)?,
                    created_ms: r.get(4)?,
                    worktrees: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn has_allow_rule(&self, repo: &str, kind: &str, key: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare("SELECT 1 FROM allow_rules WHERE repo = ?1 AND kind = ?2 AND key = ?3")?
            .exists(params![repo, kind, key])?)
    }

    /// Add a rule; its id. Adding one that exists keeps it, and turns its
    /// worktrees flag on if asked (never off: an older app sends `false`).
    pub(crate) fn add_allow_rule(
        &mut self,
        repo: &str,
        kind: &str,
        key: &str,
        now_ms: i64,
        worktrees: bool,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO allow_rules (repo, kind, key, created_ms, worktrees)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(repo, kind, key) DO UPDATE SET
               worktrees = worktrees OR excluded.worktrees",
            params![repo, kind, key, now_ms, worktrees],
        )?;
        Ok(self.conn.query_row(
            "SELECT id FROM allow_rules WHERE repo = ?1 AND kind = ?2 AND key = ?3",
            params![repo, kind, key],
            |r| r.get(0),
        )?)
    }

    /// Turn a rule's worktrees flag on or off; whether the rule exists.
    pub(crate) fn set_allow_rule_worktrees(&mut self, id: i64, on: bool) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE allow_rules SET worktrees = ?1 WHERE id = ?2",
            params![on, id],
        )? != 0)
    }

    /// Remove a rule; the removed one, if it existed.
    pub(crate) fn delete_allow_rule(&mut self, id: i64) -> Result<Option<StoredAllowRule>> {
        let rule = self.allow_rules()?.into_iter().find(|rule| rule.id == id);
        if rule.is_some() {
            self.conn
                .execute("DELETE FROM allow_rules WHERE id = ?1", [id])?;
        }
        Ok(rule)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_history_tracks_worktrees_and_bounds_the_resolution_scan() -> Result<()> {
        use std::fs;
        use styr_core::event::{EventKind, EventSource};
        use styr_core::ids::{AgentKind, NativeSessionRef};
        use styr_core::ipc::SessionUpdate;

        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let repo = root.join("repo");
        let alias = root.join("alias");
        let nested = repo.join("nested");
        fs::create_dir_all(nested.join(".git"))?;
        for name in ["one", "two"] {
            let tree = root.join(name);
            let meta = repo.join(".git/worktrees").join(name);
            fs::create_dir_all(&meta)?;
            fs::create_dir(&tree)?;
            fs::write(tree.join(".git"), format!("gitdir: {}\n", meta.display()))?;
            fs::write(meta.join("commondir"), "../..\n")?;
            fs::write(meta.join("gitdir"), format!("{}/.git\n", tree.display()))?;
        }
        let one = root.join("one");
        std::os::unix::fs::symlink(&one, &alias)?;
        let mut store = Store::open_in_memory()?;
        let (session, _) = store.upsert_session(
            &SessionUpdate {
                native: Some(NativeSessionRef::new(AgentKind::Claude, "tree")),
                cwd: Some(alias),
                ..Default::default()
            },
            0,
        )?;
        let command = "rm -rf .";
        let request = serde_json::from_value(serde_json::json!({
            "type":"permission_requested", "request":"r", "options":[],
            "tool":{"name":"Bash","kind":"execute","title":"Run","input":{"command":command}}
        }))?;
        let answer: EventKind = serde_json::from_value(serde_json::json!({
            "type":"permission_resolved","request":"r","by":{"by":"phone","device":"mac"},
            "outcome":{"outcome":"selected","option":"allow","kind":"allow_once"}
        }))?;
        store.append(&session.id, EventSource::Hook, request, 1)?;
        store.append(&session.id, EventSource::Daemon, answer, 2)?;
        assert_eq!(
            store.command_changes(&one, command)?,
            Some(CommandComparison::default())
        );
        for cwd in [repo, root.join("two")] {
            let diff = store.command_changes(&cwd, command)?.unwrap();
            assert!(diff.command_folder_changed && diff.new_command_tokens.is_empty());
        }
        assert_eq!(store.command_changes(&nested, command)?, None);

        // A missing historical folder must not borrow the session's current cwd.
        store.conn.execute(
            "UPDATE events SET body = json_remove(body, '$.command_cwd') WHERE seq = 1",
            [],
        )?;
        assert_eq!(store.command_changes(&one, command)?, None);
        store.conn.execute(
            "UPDATE events SET body = json_set(body, '$.command_cwd', ?1) WHERE seq = 1",
            [one.to_str().unwrap()],
        )?;
        assert!(store.command_changes(&one, command)?.is_some());
        // Newer unrelated resolutions consume the scan budget before filtering.
        store.conn.execute(
            "WITH RECURSIVE n(i) AS (VALUES(3) UNION ALL SELECT i+1 FROM n WHERE i < 514)
             INSERT INTO events(session_id, seq, at_ms, source, kind, body)
             SELECT ?1, i, i, 'daemon', 'permission_resolved', '{}' FROM n",
            [session.id.as_str()],
        )?;
        assert_eq!(store.command_changes(&one, command)?, None);
        Ok(())
    }

    #[test]
    fn command_comparison_only_uses_the_owners_confirmed_answers() -> Result<()> {
        use crate::policy::{Mode, Role};
        use styr_core::event::*;
        use styr_core::ids::{AgentKind, NativeSessionRef};
        use styr_core::ipc::SessionUpdate;

        let mut store = Store::open_in_memory()?;
        store.insert_device("phone", "Phone", b"hash", 0)?;
        let repo = tempfile::tempdir()?;
        let cwd = repo.path().canonicalize()?;
        let session = store
            .upsert_session(
                &SessionUpdate {
                    native: Some(NativeSessionRef::new(AgentKind::Antigravity, "old")),
                    cwd: Some(cwd.clone()),
                    ..Default::default()
                },
                1,
            )?
            .0
            .id;
        let allow = PermissionOutcome::Selected {
            option: "yes".into(),
            kind: OptionKind::AllowAlways,
        };
        let phone = Resolver::Phone("phone".into());
        for (request, by, outcome, expected) in [
            ("auto", Resolver::Daemon, allow.clone(), None),
            (
                "sent",
                phone.clone(),
                PermissionOutcome::SentUnconfirmed {
                    option: "yes".into(),
                },
                None,
            ),
            (
                "owner",
                phone,
                allow,
                Some(CommandComparison {
                    new_command_tokens: vec!["prod".to_owned()],
                    ..Default::default()
                }),
            ),
        ] {
            store.append(
                &session,
                EventSource::Pty,
                EventKind::PermissionRequested {
                    request: request.into(),
                    call: None,
                    reason: None,
                    options: vec![],
                    tool: ToolInfo {
                        name: "run_command".into(),
                        kind: ToolKind::Execute,
                        title: "Run".into(),
                        input: serde_json::json!({"CommandLine": "ssh test"}),
                        locations: vec![],
                    },
                    expires_at_ms: None,
                    decided_by: None,
                    command_comparison: None,
                },
                2,
            )?;
            store.append(
                &session,
                EventSource::Daemon,
                EventKind::PermissionResolved {
                    request: request.into(),
                    outcome,
                    by,
                    decided_by: None,
                },
                3,
            )?;
            assert_eq!(store.command_changes(&cwd, "ssh prod")?, expected);
        }
        store.add_person("p", "Paired", Role::Approver, 4)?;
        store.link_device_to_person("phone", Some("p"))?;
        store.set_team_mode(Mode::Team)?;
        assert_eq!(store.command_changes(&cwd, "ssh test")?, None);
        store.set_person_role("p", Role::Owner)?;
        assert_eq!(
            store.command_changes(&cwd, "ssh test")?,
            Some(CommandComparison::default())
        );

        // A new session in that repo gets the comparison on its request,
        // including after replay. Unscoped readers don't get owner history.
        let daemon = crate::Daemon::open(store, vec![])?;
        let native = NativeSessionRef::new(AgentKind::Claude, "new");
        let session = daemon.set_sharing(&native, true)?;
        let mut update = SessionUpdate::for_native(native);
        update.cwd = Some(cwd);
        let request: EventKind = serde_json::from_value(serde_json::json!({
            "type": "permission_requested", "request": "new", "options": [],
            "tool": {"name": "Bash", "kind": "execute", "title": "Run",
                     "input": {"command": "ssh prod"}}
        }))?;
        daemon.ingest(&update, EventSource::Hook, vec![request])?;
        for (viewer, expected) in [
            (
                Some("phone"),
                Some(CommandComparison {
                    new_command_tokens: vec!["prod".to_owned()],
                    ..Default::default()
                }),
            ),
            (None, None),
        ] {
            let events = daemon.phone_events(viewer, &session, 0, 10)?.unwrap();
            let EventKind::PermissionRequested {
                command_comparison, ..
            } = &events.last().unwrap().kind
            else {
                panic!("missing approval")
            };
            assert_eq!(command_comparison, &expected);
        }
        Ok(())
    }

    #[test]
    fn the_tables_appear_in_any_store_without_a_schema_version_of_their_own() {
        // An older store (v17), and one where another change already took the next
        // version: either way the tables are made, and the version follows the normal migrations.
        for version in [17, super::super::SCHEMA_VERSION] {
            let store = Store::open_in_memory().unwrap();
            store
                .conn
                .execute_batch(&format!(
                    "DROP TABLE approval_history; DROP TABLE allow_rules; PRAGMA user_version = {version};"
                ))
                .unwrap();
            let mut store = Store::init(store.conn).unwrap();
            let after: i64 = store
                .conn
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap();
            assert_eq!(after, super::super::SCHEMA_VERSION);
            store
                .record_decision("/r", "execute", "cargo test", true, 1)
                .unwrap();
            store
                .add_allow_rule("/r", "execute", "cargo test", 1, false)
                .unwrap();
            // Opening again keeps what's there.
            let store = Store::init(store.conn).unwrap();
            assert_eq!(store.allow_rules().unwrap().len(), 1);
            assert_eq!(
                store
                    .decision_counts("/r", "execute", "cargo test")
                    .unwrap()
                    .unwrap()
                    .allows,
                1
            );
        }
    }

    #[test]
    fn counts_allows_and_denies_and_snoozes_from_the_current_count() {
        let mut s = Store::open_in_memory().unwrap();
        for _ in 0..3 {
            s.record_decision("/r", "execute", "cargo test", true, 1)
                .unwrap();
        }
        let c = s
            .record_decision("/r", "execute", "cargo test", false, 2)
            .unwrap();
        assert_eq!((c.allows, c.denies, c.snoozed_until_count), (3, 1, None));
        s.snooze_suggestion("/r", "execute", "cargo test", 10, 3)
            .unwrap();
        let c = s.decision_counts("/r", "execute", "cargo test").unwrap();
        assert_eq!(c.unwrap().snoozed_until_count, Some(13));
        // Other repos and keys are separate.
        assert!(
            s.decision_counts("/other", "execute", "cargo test")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn existing_rules_keep_their_scope_after_upgrade() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute_batch(
                "ALTER TABLE allow_rules DROP COLUMN worktrees;
             INSERT INTO allow_rules (id, repo, kind, key, created_ms)
             VALUES (1, '/r', 'execute', 'cargo test', 10);",
            )
            .unwrap();
        let mut store = Store::init(store.conn).unwrap();
        let rule = &store.allow_rules().unwrap()[0];
        assert_eq!((rule.id, rule.created_ms, rule.worktrees), (1, 10, false));
        assert!(store.set_allow_rule_worktrees(1, true).unwrap());
        let store = Store::init(store.conn).unwrap();
        assert!(store.allow_rules().unwrap()[0].worktrees);
    }

    #[test]
    fn saved_answers_replace_per_question_list_and_delete() {
        let mut s = Store::open_in_memory().unwrap();
        let answer = |picks: &str, at| StoredAnswer {
            id: 0,
            repo: "/r".into(),
            question_key: "which test runner".into(),
            options_key: "0\ncargo test\nnextest".into(),
            question: "Which test runner?".into(),
            picks: picks.into(),
            answer: picks.into(),
            created_ms: at,
        };
        let id = s.save_answer(&answer("nextest", 1)).unwrap();
        // The same question again: one row, the new answer, under a new id.
        let first = id;
        let id = s.save_answer(&answer("cargo test", 2)).unwrap();
        assert!(id > first);
        assert!(s.delete_saved_answer(first).unwrap().is_none());
        s.record_saved_answer_uses("S", "R", &[id, id]).unwrap();
        assert_eq!(s.saved_answer_uses("S", "R").unwrap(), vec![id]);
        assert!(s.saved_answer_uses("S", "other").unwrap().is_empty());
        assert_eq!(s.saved_answers_page(None, 10).unwrap().len(), 1);
        assert!(s.saved_answers_page(Some(id), 10).unwrap().is_empty());
        let all = s.saved_answers().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(
            (all[0].picks.as_str(), all[0].created_ms),
            ("cargo test", 2)
        );
        assert_eq!(
            s.saved_answer("/r", "which test runner")
                .unwrap()
                .unwrap()
                .id,
            id
        );
        assert!(
            s.saved_answer("/other", "which test runner")
                .unwrap()
                .is_none()
        );
        assert_eq!(s.delete_saved_answer(id).unwrap().unwrap().id, id);
        assert!(s.delete_saved_answer(id).unwrap().is_none());
        assert!(s.saved_answers().unwrap().is_empty());
    }

    #[test]
    fn rules_add_once_list_and_delete() {
        let mut s = Store::open_in_memory().unwrap();
        let id = s
            .add_allow_rule("/r", "execute", "cargo test", 5, true)
            .unwrap();
        assert_eq!(
            s.add_allow_rule("/r", "execute", "cargo test", 6, false)
                .unwrap(),
            id
        );
        assert!(s.has_allow_rule("/r", "execute", "cargo test").unwrap());
        assert_eq!(s.allow_rules().unwrap().len(), 1);
        assert!(s.allow_rules().unwrap()[0].worktrees);
        // Adding again can turn the flag on, never off, and keeps the rule's id and age.
        let other = s
            .add_allow_rule("/r", "edit", "edit-in-repo", 7, false)
            .unwrap();
        assert_eq!(
            s.add_allow_rule("/r", "edit", "edit-in-repo", 8, true)
                .unwrap(),
            other
        );
        let rule = s
            .allow_rules()
            .unwrap()
            .into_iter()
            .find(|r| r.id == other)
            .unwrap();
        assert_eq!((rule.created_ms, rule.worktrees), (7, true));
        s.delete_allow_rule(other).unwrap();
        assert_eq!(s.delete_allow_rule(id).unwrap().unwrap().key, "cargo test");
        assert!(s.delete_allow_rule(id).unwrap().is_none());
        assert!(!s.has_allow_rule("/r", "execute", "cargo test").unwrap());
    }
}
