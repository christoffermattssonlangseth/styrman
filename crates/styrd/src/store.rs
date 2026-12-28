//! SQLite persistence: sessions and their sequenced event history.

use crate::daemon::audit::AuditEntry;
use crate::policy::{Mode, Person, Role};
use crate::prompts::QueuedPrompt;
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};
use styr_core::event::{Event, EventKind, EventSource, Level, TimestampMs, TurnEndReason};
use styr_core::ids::{AgentKind, NativeSessionRef, RequestId, SessionId, ToolCallId};
use styr_core::ipc::SessionUpdate;
use styr_core::phone::{GoalBudget, Task, TaskState};

mod brief_adoption;
pub(crate) mod catch_up;
pub(crate) mod review_store;

pub(crate) const PRIVATE_NOTICE: &str = "Private notice";

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct EditOverlapNotice {
    pub(crate) peer: SessionId,
    pub(crate) person: Option<String>,
    pub(crate) text: String,
}

pub(crate) struct TurnBaselineRecord {
    pub session: SessionId,
    pub seq: u64,
    pub at_ms: TimestampMs,
    pub label: String,
    pub cwd: PathBuf,
    pub checkout: Option<PathBuf>,
    pub reason: Option<String>,
    pub checkpoint_seq: Option<u64>,
}

pub(crate) struct PromptDispatch {
    pub batch: String,
    pub route: String,
    pub review_after_ms: Option<i64>,
    pub recovered: bool,
    pub review_only: bool,
    pub prompt: QueuedPrompt,
}

pub(crate) enum RecallResult {
    Recalled,
    Handed,
    WrongDevice,
    Unavailable,
}

impl PromptDispatch {
    pub fn needs_review(&self, now: i64) -> bool {
        self.review_after_ms
            .is_some_and(|deadline| self.recovered || deadline <= now)
    }
}

const SCHEMA_VERSION: i64 = 18;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    id              TEXT PRIMARY KEY,
    agent           TEXT NOT NULL,
    native_id       TEXT NOT NULL,
    cwd             TEXT,
    transcript_path TEXT,
    model           TEXT,
    title           TEXT,
    shared          INTEGER NOT NULL DEFAULT 0,
    created_ms      INTEGER NOT NULL,
    updated_ms      INTEGER NOT NULL,
    last_seq        INTEGER NOT NULL DEFAULT 0,
    UNIQUE (agent, native_id)
);
CREATE TABLE IF NOT EXISTS events (
    session_id TEXT    NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    seq        INTEGER NOT NULL,
    at_ms      INTEGER NOT NULL,
    source     TEXT    NOT NULL,
    kind       TEXT    NOT NULL,
    body       TEXT    NOT NULL,
    PRIMARY KEY (session_id, seq)
);
CREATE TABLE IF NOT EXISTS turn_baselines (
    session_id TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    label      TEXT NOT NULL,
    cwd        TEXT NOT NULL,
    checkout   TEXT,
    reason     TEXT,
    checkpoint_seq INTEGER,
    PRIMARY KEY (session_id, seq),
    FOREIGN KEY (session_id, seq) REFERENCES events(session_id, seq) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS turn_baselines_checkout ON turn_baselines(checkout);
-- Latest prompts (including the terminal-echo check) should only visit prompts,
-- not walk backwards through thousands of tool calls and assistant messages.
CREATE INDEX IF NOT EXISTS events_prompts ON events(session_id, seq)
    WHERE kind = 'user_message';
-- A completed lifecycle needs no status replay until the session changes again.
CREATE INDEX IF NOT EXISTS events_lifecycle_requests ON events(session_id, seq)
    WHERE kind IN ('session_started', 'session_ended', 'permission_requested');
CREATE INDEX IF NOT EXISTS events_turn_boundaries ON events(session_id, seq)
    WHERE kind IN ('session_started', 'session_ended', 'turn_started', 'turn_ended', 'user_message');
CREATE INDEX IF NOT EXISTS events_request_id ON events(
    session_id, (CASE WHEN json_valid(body) THEN json_extract(body, '$.request') END), seq
) WHERE kind = 'permission_requested';
CREATE INDEX IF NOT EXISTS events_prompt_id ON events(
    session_id, (CASE WHEN json_valid(body) THEN json_extract(body, '$.prompt_id') END)
) WHERE kind = 'user_message';
CREATE INDEX IF NOT EXISTS events_at_ms ON events(at_ms);
CREATE INDEX IF NOT EXISTS events_catch_up_time ON events(
    at_ms, session_id, seq,
    (CASE WHEN json_valid(body) THEN json_extract(body, '$.request') END),
    (CASE WHEN json_valid(body) THEN json_extract(body, '$.outcome.outcome') END),
    (CASE WHEN json_valid(body) THEN json_extract(body, '$.by.by') END),
    (CASE WHEN json_valid(body) THEN json_extract(body, '$.by.device') END),
    source
) WHERE kind = 'permission_resolved';
CREATE INDEX IF NOT EXISTS events_resolution_request ON events(
    session_id, (CASE WHEN json_valid(body) THEN json_extract(body, '$.request') END), seq
) WHERE kind = 'permission_resolved';
CREATE INDEX IF NOT EXISTS events_task_shells ON events(
    session_id, json_extract(body, '$.shell')
) WHERE kind = 'task_started';
CREATE INDEX IF NOT EXISTS events_task_ends ON events(
    session_id, json_extract(body, '$.call')
) WHERE kind = 'task_ended';
"#;

/// v2: paired phones. Only a SHA-256 of each device secret is stored.
const SCHEMA_V2: &str = r#"
CREATE TABLE IF NOT EXISTS devices (
    id           TEXT PRIMARY KEY,
    name         TEXT NOT NULL,
    secret_hash  BLOB NOT NULL,
    created_ms   INTEGER NOT NULL,
    last_seen_ms INTEGER,
    revoked      INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS device_connections (
    device_id TEXT PRIMARY KEY NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    last_connected_ms INTEGER NOT NULL,
    pending_since_ms INTEGER
);
"#;

const SCHEMA_AUDIT: &str = r#"
CREATE TABLE IF NOT EXISTS audit_log (
    id        INTEGER PRIMARY KEY,
    at_ms     INTEGER NOT NULL,
    kind      TEXT NOT NULL,
    device_id TEXT,
    person_id TEXT,
    session   TEXT,
    detail    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS audit_log_at_ms ON audit_log (at_ms);
"#;

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct DeviceRecord {
    pub id: String,
    pub name: String,
    #[serde(skip)]
    pub secret_hash: Vec<u8>,
    pub created_ms: TimestampMs,
    pub last_seen_ms: Option<TimestampMs>,
    pub revoked: bool,
    #[serde(skip)]
    pub push_token: Option<String>,
    /// "sandbox" or "production".
    #[serde(skip)]
    pub push_env: Option<String>,
    #[serde(skip)]
    pub push_platform: styr_core::phone::PushPlatform,
    /// The phone's current Live Activity push token (updates and ends it).
    #[serde(skip)]
    pub activity_token: Option<String>,
    /// The phone's push-to-start token (starts a Live Activity while the app is closed).
    #[serde(skip)]
    pub start_token: Option<String>,
    /// Notifications at all (set from the phone's settings).
    #[serde(skip)]
    pub notify: bool,
    /// Also when a turn finishes or a session is shared (approvals and errors always).
    #[serde(skip)]
    pub notify_finished: bool,
    #[serde(skip)]
    pub reminder_minutes: u32,
    /// Which finished check runs to tell this phone about.
    #[serde(skip)]
    pub notify_checks: styr_core::phone::ChecksNotify,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionRecord {
    pub id: SessionId,
    pub native: NativeSessionRef,
    pub cwd: Option<PathBuf>,
    pub current_cwd: Option<PathBuf>,
    pub transcript_path: Option<PathBuf>,
    pub model: Option<String>,
    pub title: Option<String>,
    pub role: Option<styr_core::ipc::SessionRole>,
    pub shared: bool,
    pub worker: bool,
    pub created_ms: TimestampMs,
    pub updated_ms: TimestampMs,
    pub last_seq: u64,
    /// When the agent last answered or asked something (a turn ended, or a
    /// permission or question came up).
    pub spoke_ms: Option<TimestampMs>,
    pub agent_pid: Option<u32>,
    pub launch_id: Option<String>,
}

/// Persisted fields needed for a session list, fetched together rather than
/// preparing and executing statements for every field of every session.
pub(crate) struct SummaryRow {
    pub record: SessionRecord,
    pub branch: Option<crate::daemon::session_branches::BranchRecord>,
    pub size: Option<styr_core::size::SizeChoice>,
    pub form_title: Option<String>,
    pub name: Option<String>,
    pub started_by: Option<SessionId>,
    pub ladder: Option<styr_core::ipc::LadderHistory>,
}

pub struct Store {
    conn: Connection,
    summary_token_totals: usage_store::SummaryTokenTotals,
    committed_catch_up: std::sync::Arc<std::sync::atomic::AtomicI64>,
}

fn enum_str<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn path_str(p: &Option<PathBuf>) -> Option<String> {
    p.as_ref().map(|p| p.to_string_lossy().into_owned())
}

// Skip a terminal echo of an earlier remote message (agy can record both).
// Use the same predicate for a single summary and the batched list.
const LAST_PROMPT_DEVICE: &str =
    "SELECT json_extract(e.body, '$.origin.device') FROM events e WHERE e.session_id =";
const PROMPT_NOT_ECHO: &str = "e.kind = 'user_message'
     AND NOT (json_extract(e.body, '$.origin.from') = 'terminal' AND EXISTS (
         SELECT 1 FROM events r
         WHERE r.session_id = e.session_id AND r.kind = 'user_message'
           AND r.seq < e.seq AND json_extract(r.body, '$.origin.from') = 'remote'
           AND json_extract(r.body, '$.text') = json_extract(e.body, '$.text')))";

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    /// Its file, or `None` for a store in memory.
    pub(crate) fn file(&self) -> Option<PathBuf> {
        let path = self.conn.path().filter(|path| !path.is_empty())?;
        Some(path.into())
    }

    /// Another connection to a store's file that only reads, so a slow query doesn't
    /// make everything else wait.
    pub(crate) fn reader(path: &Path) -> Result<Self> {
        use rusqlite::OpenFlags;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        Ok(Self {
            conn,
            summary_token_totals: Default::default(),
            committed_catch_up: Default::default(),
        })
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // Store transactions write, and some read before their first write. A
        // concurrent presence update must wait before they take their snapshot,
        // otherwise SQLite can reject a deferred write upgrade with BUSY_SNAPSHOT.
        conn.set_transaction_behavior(TransactionBehavior::Immediate);
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            bail!("database schema v{version} is newer than this styrd (v{SCHEMA_VERSION})");
        }
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(SCHEMA_V2)?;
        catch_up::migrate(&conn)?;
        conn.execute_batch(SCHEMA_AUDIT)?;
        if !conn
            .prepare("SELECT 1 FROM pragma_table_info('audit_log') WHERE name = 'covering_for'")?
            .exists([])?
        {
            conn.execute("ALTER TABLE audit_log ADD COLUMN covering_for TEXT", [])?;
        }
        conn.execute_batch(branch_store::SCHEMA)?;
        conn.execute_batch(size_store::SCHEMA)?;
        conn.execute_batch(usage_store::SCHEMA)?;
        conn.execute_batch(roundup_store::SCHEMA)?;
        conn.execute_batch(task_token_store::SCHEMA)?;
        // Other apps' tokens (app_store.rs): a new table, created if missing.
        conn.execute_batch(app_store::SCHEMA)?;
        // v3: APNs device tokens.
        let has_push: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('devices') WHERE name = 'push_token'")?
            .exists([])?;
        if !has_push {
            conn.execute_batch(
                "ALTER TABLE devices ADD COLUMN push_token TEXT;
                 ALTER TABLE devices ADD COLUMN push_env TEXT;",
            )?;
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        // v3: the agent's process id, to notice sessions that died without SessionEnd.
        let has_pid: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'agent_pid'")?
            .exists([])?;
        if !has_pid {
            conn.execute_batch("ALTER TABLE sessions ADD COLUMN agent_pid INTEGER;")?;
        }
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS sessions_agent_pid ON sessions(agent_pid)
             WHERE agent_pid IS NOT NULL;",
        )?;
        // v3: the `styr <agent>` wrapper a session runs in (survives daemon restarts).
        let has_launch: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'launch_id'")?
            .exists([])?;
        if !has_launch {
            conn.execute_batch("ALTER TABLE sessions ADD COLUMN launch_id TEXT;")?;
        }
        if !conn
            .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'role'")?
            .exists([])?
        {
            conn.execute_batch("ALTER TABLE sessions ADD COLUMN role TEXT;")?;
        }
        // Live Activity tokens (update + push-to-start).
        let has_live: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('devices') WHERE name = 'activity_token'")?
            .exists([])?;
        if !has_live {
            conn.execute_batch(
                "ALTER TABLE devices ADD COLUMN activity_token TEXT;
                 ALTER TABLE devices ADD COLUMN start_token TEXT;",
            )?;
        }
        // Which notifications each phone wants.
        let has_notify: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('devices') WHERE name = 'notify'")?
            .exists([])?;
        if !has_notify {
            conn.execute_batch(
                "ALTER TABLE devices ADD COLUMN notify INTEGER NOT NULL DEFAULT 1;
                 ALTER TABLE devices ADD COLUMN notify_finished INTEGER NOT NULL DEFAULT 1;",
            )?;
        }
        if !conn
            .prepare("SELECT 1 FROM pragma_table_info('devices') WHERE name = 'notify_checks'")?
            .exists([])?
        {
            conn.execute_batch("ALTER TABLE devices ADD COLUMN notify_checks TEXT;")?;
        }
        if !conn
            .prepare("SELECT 1 FROM pragma_table_info('devices') WHERE name = 'reminder_minutes'")?
            .exists([])?
        {
            conn.execute_batch(
                "ALTER TABLE devices ADD COLUMN reminder_minutes INTEGER NOT NULL DEFAULT 3;",
            )?;
        }
        // Prompts from the phone waiting for their agent (kept through a restart).
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS queued_prompts (
                session TEXT NOT NULL,
                queue TEXT NOT NULL,
                pos INTEGER NOT NULL,
                text TEXT NOT NULL,
                device TEXT NOT NULL,
                prompt_id TEXT,
                anonymous INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS queued_prompts_id ON queued_prompts (session, prompt_id);",
        )?;
        if !conn
            .prepare("SELECT 1 FROM pragma_table_info('queued_prompts') WHERE name = 'anonymous'")?
            .exists([])?
        {
            conn.execute_batch(
                "ALTER TABLE queued_prompts ADD COLUMN anonymous INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        for (name, kind) in [
            ("batch", "TEXT"),
            ("route", "TEXT"),
            ("batch_pos", "INTEGER"),
            ("review_after_ms", "INTEGER"),
            ("recovered", "INTEGER NOT NULL DEFAULT 0"),
            ("review_only", "INTEGER NOT NULL DEFAULT 0"),
            ("retried", "INTEGER NOT NULL DEFAULT 0"),
            ("app", "INTEGER NOT NULL DEFAULT 0"),
            ("handed_at_ms", "INTEGER"),
        ] {
            if !conn
                .prepare("SELECT 1 FROM pragma_table_info('queued_prompts') WHERE name = ?1")?
                .exists([name])?
            {
                conn.execute_batch(&format!(
                    "ALTER TABLE queued_prompts ADD COLUMN {name} {kind};"
                ))?;
            }
        }
        // Next-step buttons already sent (one send per finished turn, kept through a restart).
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS next_step_claims (
                session TEXT NOT NULL,
                turn INTEGER NOT NULL,
                PRIMARY KEY (session, turn)
             );",
        )?;
        // Keep app recall outcomes even when the session is forgotten, so a
        // sender reconnecting after a lost reply can still recover its text.
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS queued_prompts_batch ON queued_prompts(session, batch);
             CREATE TABLE IF NOT EXISTS prompt_receipts (
                session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                id TEXT NOT NULL,
                PRIMARY KEY (session, id)
             );
             CREATE TABLE IF NOT EXISTS app_prompts (
                session TEXT NOT NULL,
                id TEXT NOT NULL,
                device TEXT NOT NULL,
                queued_at_ms INTEGER NOT NULL,
                recalled INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (session, id)
             );",
        )?;
        // Builds that stored the receipt in a column can keep that schema.
        // Copy their flags into the JSON body without rebuilding the events table.
        if conn
            .prepare("SELECT 1 FROM pragma_table_info('events') WHERE name = 'app_prompt_read'")?
            .exists([])?
            && !conn
                .prepare("SELECT 1 FROM meta WHERE key = 'app_prompt_read_in_body'")?
                .exists([])?
        {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "UPDATE events SET body = json_set(body, '$.app_prompt_read', json('true'))
                 WHERE app_prompt_read = 1 AND kind = 'user_message' AND json_valid(body)
                   AND NOT EXISTS (SELECT 1 FROM meta WHERE key = 'app_prompt_read_in_body');
                 INSERT OR IGNORE INTO meta (key, value) VALUES ('app_prompt_read_in_body', '1');",
            )?;
            tx.commit()?;
        }
        if version < 4 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "ALTER TABLE sessions ADD COLUMN worker INTEGER NOT NULL DEFAULT 0;
                 CREATE TABLE rules (
                    scope TEXT PRIMARY KEY NOT NULL, text TEXT NOT NULL, updated_ms INTEGER NOT NULL
                 );
                 CREATE TABLE tasks (
                    id TEXT PRIMARY KEY NOT NULL, folder TEXT NOT NULL, text TEXT NOT NULL,
                    state TEXT NOT NULL CHECK(state IN ('queued','assigned','done','failed','cancelled')),
                    assignee TEXT, created_by TEXT NOT NULL, created_ms INTEGER NOT NULL,
                    assigned_ms INTEGER, finished_ms INTEGER, result TEXT, position INTEGER NOT NULL,
                    prompt_id TEXT, delivery_seq INTEGER, reply_id TEXT, reply TEXT
                 );
                 CREATE INDEX tasks_queue ON tasks(state, folder, position, id);
                 CREATE UNIQUE INDEX tasks_one_per_worker ON tasks(assignee) WHERE state = 'assigned';",
            )?;
            tx.pragma_update(None, "user_version", 4)?;
            tx.commit()?;
        }

        if version < 5 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TABLE ideas (
                    id TEXT PRIMARY KEY NOT NULL, folder TEXT NOT NULL, text TEXT NOT NULL,
                    created_ms INTEGER NOT NULL
                );",
            )?;
            tx.pragma_update(None, "user_version", 5)?;
            tx.commit()?;
        }

        if version < 6 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TABLE briefs (
                    session TEXT PRIMARY KEY NOT NULL, text TEXT NOT NULL,
                    rev INTEGER NOT NULL, updated_ms INTEGER NOT NULL
                 );
                 CREATE TABLE brief_sent (
                    session TEXT NOT NULL, member TEXT NOT NULL, rev INTEGER NOT NULL,
                    PRIMARY KEY (session, member)
                 );",
            )?;
            tx.pragma_update(None, "user_version", 6)?;
            tx.commit()?;
        }

        if version < 7 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TABLE people (
                    id TEXT PRIMARY KEY NOT NULL,
                    name TEXT NOT NULL,
                    role TEXT NOT NULL,
                    created_ms INTEGER NOT NULL,
                    removed INTEGER NOT NULL DEFAULT 0
                 );
                 ALTER TABLE devices ADD COLUMN person_id TEXT;
                 ALTER TABLE sessions ADD COLUMN started_by TEXT;",
            )?;
            tx.pragma_update(None, "user_version", 7)?;
            tx.commit()?;
        }

        if version < 8 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch("ALTER TABLE tasks ADD COLUMN submitted_by TEXT;")?;
            tx.pragma_update(None, "user_version", 8)?;
            tx.commit()?;
        }

        if version < 9 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TABLE workspaces (
                     id TEXT PRIMARY KEY NOT NULL,
                     name TEXT NOT NULL, path TEXT NOT NULL UNIQUE, created_ms INTEGER NOT NULL
                 );
                 CREATE TABLE workspace_people (
                     workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
                     person_id TEXT NOT NULL REFERENCES people(id),
                     approver INTEGER NOT NULL CHECK (approver IN (0, 1)),
                     PRIMARY KEY (workspace_id, person_id)
                 );
                 CREATE TABLE workspace_allow (
                     workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
                     prefix TEXT NOT NULL, PRIMARY KEY (workspace_id, prefix)
                 );",
            )?;
            tx.pragma_update(None, "user_version", 9)?;
            tx.commit()?;
        }

        if version < 10 {
            // When the agent last answered or asked you something: the list's order.
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "ALTER TABLE sessions ADD COLUMN spoke_ms INTEGER;
                 UPDATE sessions SET spoke_ms = (
                     SELECT MAX(at_ms) FROM events e WHERE e.session_id = sessions.id
                       AND e.kind IN ('turn_ended', 'permission_requested'));",
            )?;
            tx.pragma_update(None, "user_version", 10)?;
            tx.commit()?;
        }

        if version < 11 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "ALTER TABLE people ADD COLUMN email TEXT COLLATE NOCASE;
                 ALTER TABLE people ADD COLUMN idp_provider TEXT;
                 ALTER TABLE people ADD COLUMN idp_subject TEXT;
                 CREATE UNIQUE INDEX people_email ON people(email) WHERE removed = 0 AND email IS NOT NULL;
                 CREATE UNIQUE INDEX people_identity ON people(idp_provider, idp_subject) WHERE removed = 0 AND idp_subject IS NOT NULL;
                 ALTER TABLE devices ADD COLUMN signin_enrolled INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE devices ADD COLUMN reauth_required INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE devices ADD COLUMN reauth_generation INTEGER NOT NULL DEFAULT 0;
                 CREATE TRIGGER team_role_changed AFTER UPDATE OF role ON people
                 WHEN OLD.role != NEW.role BEGIN
                   UPDATE devices SET reauth_required = 1, reauth_generation = reauth_generation + 1
                   WHERE person_id = NEW.id AND signin_enrolled = 1;
                 END;
                 CREATE TRIGGER team_device_relinked AFTER UPDATE OF person_id ON devices
                 WHEN OLD.person_id IS NOT NEW.person_id BEGIN
                   UPDATE devices SET reauth_required = signin_enrolled, reauth_generation = reauth_generation + 1
                   WHERE id = NEW.id;
                 END;
                 CREATE TABLE admin_requests (
                    id TEXT PRIMARY KEY NOT NULL, change_json TEXT NOT NULL,
                    status TEXT NOT NULL, requested_by TEXT NOT NULL, requested_device TEXT NOT NULL,
                    created_ms INTEGER NOT NULL, decided_by TEXT, decided_ms INTEGER
                 );
                 CREATE INDEX admin_requests_status ON admin_requests(status, created_ms);",
            )?;
            tx.pragma_update(None, "user_version", 11)?;
            tx.commit()?;
        }

        if version < 12 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS workspace_rules (
                    id TEXT PRIMARY KEY NOT NULL,
                    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
                    tool_kind TEXT NOT NULL,
                    prefix TEXT,
                    level TEXT NOT NULL,
                    allow_shell_chaining INTEGER NOT NULL DEFAULT 0,
                    added_by TEXT,
                    added_ms INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS workspace_rules_ws ON workspace_rules(workspace_id, added_ms);",
            )?;
            tx.pragma_update(None, "user_version", 12)?;
            tx.commit()?;
        }

        // v13: result packages (lab notebook), see results_store.rs.
        if version < 13 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(results_store::SCHEMA_V13)?;
            tx.pragma_update(None, "user_version", 13)?;
            tx.commit()?;
        }

        // v14: night runs, see night_store.rs.
        if version < 14 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(night_store::SCHEMA_V14)?;
            tx.pragma_update(None, "user_version", 14)?;
            tx.commit()?;
        }

        // v15: team Inbox claims, notes, and hand-offs, see claim_store.rs.
        if version < 15 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(claim_store::SCHEMA_V15)?;
            tx.pragma_update(None, "user_version", 15)?;
            tx.commit()?;
        }

        // v16: paired devices can use FCM instead of APNs.
        if version < 16 {
            let tx = conn.unchecked_transaction()?;
            let has_platform = tx
                .prepare("SELECT 1 FROM pragma_table_info('devices') WHERE name = 'push_platform'")?
                .exists([])?;
            if !has_platform {
                tx.execute_batch(
                    "ALTER TABLE devices ADD COLUMN push_platform TEXT NOT NULL DEFAULT 'apns';",
                )?;
            }
            tx.pragma_update(None, "user_version", 16)?;
            tx.commit()?;
        }

        // v17: a session's current folder (where its agent last was), for workspace policy.
        if version < 17 {
            let tx = conn.unchecked_transaction()?;
            let has_current = tx
                .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'current_cwd'")?
                .exists([])?;
            if !has_current {
                tx.execute_batch("ALTER TABLE sessions ADD COLUMN current_cwd TEXT;")?;
            }
            tx.pragma_update(None, "user_version", 17)?;
            tx.commit()?;
        }

        // v18: extend the claim kind constraint without losing claims or notes.
        if version < 18 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "
                ALTER TABLE claim_notes RENAME TO old_claim_notes;
                ALTER TABLE inbox_claims RENAME TO old_inbox_claims;
                DROP INDEX inbox_claims_person;
                DROP INDEX claim_notes_item;
            ",
            )?;
            tx.execute_batch(&claim_store::SCHEMA_V15.replace("'deck',", "'deck', 'task',"))?;
            tx.execute_batch(
                "
                INSERT INTO inbox_claims SELECT * FROM old_inbox_claims;
                INSERT INTO claim_notes SELECT * FROM old_claim_notes;
                DROP TABLE old_claim_notes;
                DROP TABLE old_inbox_claims;
            ",
            )?;
            tx.pragma_update(None, "user_version", 18)?;
            tx.commit()?;
        }

        // Approvals that learn are created and upgraded on open, without
        // using a schema version.
        conn.execute_batch(claim_store::COVERAGE_SCHEMA)?;
        learn_store::init(&conn)?;
        project_store::init(&conn)?;
        checks_store::init(&conn)?;
        conn.execute_batch(review_store::SCHEMA)?;
        // Shared notes (what rules became), see notes_store.rs: created if missing,
        // and each scope's rule copied into one note once.
        conn.execute_batch(notes_store::SCHEMA)?;
        conn.execute_batch(notes_store::CONTEXT_SCHEMA)?;
        // Done marks (done_store.rs): a new table, created if missing.
        conn.execute_batch(done_store::SCHEMA)?;
        done_store::upgrade(&conn)?;
        // The sailing game's board (sail_store.rs): a new table, created if missing.
        conn.execute_batch(sail_store::SCHEMA)?;
        // Work items, a session's Work strip (work_store.rs): created if missing.
        conn.execute_batch(work_store::SCHEMA)?;
        // Recurring jobs (jobs_store.rs): new tables, created if missing.
        conn.execute_batch(forms_store::SCHEMA)?;
        conn.execute_batch(jobs_store::SCHEMA)?;
        jobs_store::upgrade(&conn)?;
        // Ship it (ship_store.rs): new tables, created if missing.
        conn.execute_batch(ship_store::SCHEMA)?;
        // Explore nights' attempts and unattended answers: new tables, created if missing.
        conn.execute_batch(night_explore_store::SCHEMA)?;
        brief_adoption::init(&conn)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS goal_budgets (
                session TEXT PRIMARY KEY NOT NULL REFERENCES briefs(session) ON DELETE CASCADE,
                limit_cents INTEGER CHECK (limit_cents > 0),
                reserve_percent INTEGER NOT NULL CHECK (reserve_percent BETWEEN 0 AND 100)
            );",
        )?;
        if conn.prepare(
            "SELECT 1 FROM pragma_table_info('goal_budgets') WHERE name = 'limit_cents' AND [notnull] = 1",
        )?.exists([])? {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "ALTER TABLE goal_budgets RENAME TO old_goal_budgets;
                 CREATE TABLE goal_budgets (
                     session TEXT PRIMARY KEY NOT NULL REFERENCES briefs(session) ON DELETE CASCADE,
                     limit_cents INTEGER CHECK (limit_cents > 0),
                     reserve_percent INTEGER NOT NULL CHECK (reserve_percent BETWEEN 0 AND 100)
                 );
                 INSERT INTO goal_budgets SELECT * FROM old_goal_budgets;
                 DROP TABLE old_goal_budgets;",
            )?;
            tx.commit()?;
        }

        conn.execute_batch(goal_permit_store::SCHEMA)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS goal_sizes (
                session TEXT PRIMARY KEY NOT NULL REFERENCES briefs(session) ON DELETE CASCADE,
                size TEXT NOT NULL CHECK (size IN ('small', 'medium', 'large'))
            );",
        )?;

        let mut store = Self {
            committed_catch_up: catch_up::shared_cursor(&conn)?,
            conn,
            summary_token_totals: Default::default(),
        };
        store.migrate_note_revisions()?;
        store.migrate_rules_to_notes()?;
        Ok(store)
    }

    pub fn ideas(&self) -> Result<Vec<styr_core::phone::Idea>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, folder, text, created_ms FROM ideas ORDER BY created_ms, id")?;
        Ok(stmt
            .query_map([], |row| {
                Ok(styr_core::phone::Idea {
                    id: row.get(0)?,
                    folder: row.get(1)?,
                    text: row.get(2)?,
                    created_ms: row.get(3)?,
                    tried: None,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn save_idea(&mut self, idea: &styr_core::phone::Idea) -> Result<bool> {
        anyhow::ensure!(
            Path::new(&idea.folder).is_absolute(),
            "folder must be an absolute path"
        );
        anyhow::ensure!(!idea.text.trim().is_empty(), "idea text is empty");
        anyhow::ensure!(
            idea.text.chars().count() <= 4000,
            "idea text is too long (maximum 4000 characters)"
        );
        Ok(self.conn.execute(
            "INSERT INTO ideas(id, folder, text, created_ms) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET folder=excluded.folder, text=excluded.text, created_ms=excluded.created_ms
             WHERE ideas.folder != excluded.folder OR ideas.text != excluded.text OR ideas.created_ms != excluded.created_ms",
            params![idea.id, idea.folder, idea.text, idea.created_ms],
        )? != 0)
    }

    pub fn briefs(&self) -> Result<Vec<styr_core::phone::Brief>> {
        let mut stmt = self.conn.prepare(
            "SELECT b.session, b.text, b.rev, b.updated_ms, g.limit_cents, g.reserve_percent, s.size
             FROM briefs b LEFT JOIN goal_budgets g ON g.session = b.session
             LEFT JOIN goal_sizes s ON s.session = b.session ORDER BY b.session",
        )?;
        let mut briefs: Vec<styr_core::phone::Brief> = stmt
            .query_map([], |row| {
                Ok(styr_core::phone::Brief {
                    session: SessionId::new(row.get::<_, String>(0)?),
                    text: row.get(1)?,
                    rev: row.get(2)?,
                    updated_ms: row.get(3)?,
                    size: row
                        .get::<_, Option<String>>(6)?
                        .and_then(|size| size.parse().ok()),
                    sent: Default::default(),
                    adoption: Some(styr_core::phone::BriefAdoption {
                        resend_supported: true,
                        ..Default::default()
                    }),
                    prior_leads: vec![],
                    permit: None,
                    goal_budget: Some(GoalBudget {
                        limit_cents: row.get(4)?,
                        reserve_percent: row
                            .get::<_, Option<u8>>(5)?
                            .unwrap_or(GoalBudget::DEFAULT_RESERVE_PERCENT),
                    }),
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut stmt = self.conn.prepare(
            "SELECT s.session, s.member, s.rev, p.picked_up, p.answered, r.rev, r.text
                 FROM brief_sent s JOIN briefs b ON b.session = s.session
                 LEFT JOIN brief_adoption p ON p.session = s.session AND p.member = s.member
                 LEFT JOIN brief_revisions r ON r.session = s.session
                     AND r.rev = p.picked_up AND r.rev < b.rev",
        )?;
        let sent = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u32>(2)?,
                    row.get::<_, Option<u32>>(3)?.filter(|rev| *rev > 0),
                    row.get::<_, Option<u32>>(4)?.filter(|rev| *rev > 0),
                    row.get::<_, Option<u32>>(5)?
                        .zip(row.get::<_, Option<String>>(6)?),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (session, member, rev, picked_up, answered, previous) in sent {
            if let Some(b) = briefs.iter_mut().find(|b| b.session.as_str() == session) {
                let member = SessionId::new(member);
                b.sent.insert(member.clone(), rev);
                let adoption = b.adoption.as_mut().expect("adoption data");
                if let Some(rev) = picked_up {
                    adoption.picked_up.insert(member.clone(), rev);
                }
                if let Some(rev) = answered {
                    adoption.answered.insert(member, rev);
                }
                if let Some((rev, text)) = previous {
                    adoption.previous_text.insert(rev.to_string(), text);
                }
            }
        }
        for brief in &mut briefs {
            brief.prior_leads = self.goal_prior_leads(&brief.session)?;
            brief.permit = self.goal_permit(&brief.session)?;
        }
        Ok(briefs)
    }

    pub(super) fn has_goal_limits(&self) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT 1 FROM goal_budgets WHERE limit_cents IS NOT NULL LIMIT 1")?
            .exists([])?)
    }

    pub(super) fn goal_budget(&self, lead: &SessionId) -> Result<Option<GoalBudget>> {
        Ok(self
            .conn
            .query_row(
                "SELECT limit_cents, reserve_percent FROM goal_budgets WHERE session = ?1",
                [lead.as_str()],
                |r| {
                    Ok(GoalBudget {
                        limit_cents: r.get(0)?,
                        reserve_percent: r.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    pub(super) fn write_goal_budget(&self, lead: &SessionId, budget: GoalBudget) -> Result<()> {
        ensure!(
            self.brief_revision(lead)?.is_some(),
            "Save the goal before setting its budget."
        );
        self.conn.execute(
            "INSERT INTO goal_budgets (session, limit_cents, reserve_percent) VALUES (?1, ?2, ?3)
             ON CONFLICT(session) DO UPDATE SET limit_cents = excluded.limit_cents,
                 reserve_percent = excluded.reserve_percent",
            params![lead.as_str(), budget.limit_cents, budget.reserve_percent],
        )?;
        Ok(())
    }

    pub(super) fn current_goal_lead(&self, lead: &SessionId) -> Result<SessionId> {
        let mut current = lead.clone();
        let mut visited = HashSet::new();
        while visited.insert(current.clone()) {
            let Some(next) = self.meta(&format!("goal_successor.{current}"))? else {
                return Ok(current);
            };
            current = SessionId::new(next);
        }
        Ok(lead.clone())
    }

    pub(super) fn goal_prior_leads(&self, lead: &SessionId) -> Result<Vec<SessionId>> {
        let mut stmt = self.conn.prepare_cached(
            "WITH RECURSIVE family(id) AS (
                 SELECT ?1 UNION SELECT substr(m.key, 16) FROM meta m JOIN family f ON m.value = f.id
                 WHERE m.key GLOB 'goal_successor.*'
             ) SELECT id FROM family WHERE id != ?1 ORDER BY id",
        )?;
        Ok(stmt
            .query_map([lead.as_str()], |row| {
                row.get::<_, String>(0).map(SessionId::new)
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(super) fn goal_added_members(&self, lead: &SessionId) -> Result<HashSet<SessionId>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT member FROM brief_sent WHERE session = ?1")?;
        let rows = stmt.query_map([lead.as_str()], |row| {
            row.get::<_, String>(0).map(SessionId::new)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Stores `text` as the next revision of `session`'s brief; returns that revision
    /// (the same one if the text didn't change).
    pub fn set_brief(&mut self, session: &SessionId, text: &str, now: i64) -> Result<u32> {
        self.set_brief_with_budget(session, text, now, None)
    }

    pub(super) fn set_brief_with_budget(
        &mut self,
        session: &SessionId,
        text: &str,
        now: i64,
        initial: Option<(styr_core::size::TaskSize, GoalBudget)>,
    ) -> Result<u32> {
        let text = text.trim();
        anyhow::ensure!(!text.is_empty(), "the goal is empty");
        anyhow::ensure!(
            text.chars().count() <= 8000,
            "the goal is too long (maximum 8000 characters)"
        );
        let current = self.brief_revision(session)?;
        if let Some((old, rev)) = &current
            && old == text
        {
            return Ok(*rev);
        }
        let tx = self.conn.transaction()?;
        if let Some((old, rev)) = &current {
            tx.execute(
                "INSERT OR IGNORE INTO brief_revisions(session, rev, text) VALUES (?1, ?2, ?3)",
                params![session.as_str(), rev, old],
            )?;
        }
        let rev = current.map_or(1, |(_, rev)| rev + 1);
        tx.execute(
            "INSERT INTO briefs(session, text, rev, updated_ms) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(session) DO UPDATE SET text=excluded.text, rev=excluded.rev, updated_ms=excluded.updated_ms",
            params![session.as_str(), text, rev, now],
        )?;
        tx.execute(
            "INSERT INTO brief_revisions(session, rev, text) VALUES (?1, ?2, ?3)",
            params![session.as_str(), rev, text],
        )?;
        if rev == 1
            && let Some((size, budget)) = initial
        {
            tx.execute(
                "INSERT INTO goal_sizes (session, size) VALUES (?1, ?2)
                 ON CONFLICT(session) DO NOTHING",
                params![session.as_str(), size.as_str()],
            )?;
            tx.execute(
                "INSERT INTO goal_budgets (session, limit_cents, reserve_percent) VALUES (?1, ?2, ?3)
                 ON CONFLICT(session) DO NOTHING",
                params![session.as_str(), budget.limit_cents, budget.reserve_percent],
            )?;
        }
        tx.commit()?;
        Ok(rev)
    }

    pub(crate) fn brief_revision(&self, session: &SessionId) -> Result<Option<(String, u32)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT text, rev FROM briefs WHERE session = ?1",
                [session.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub(crate) fn brief_needs_send(
        &self,
        session: &SessionId,
        member: &SessionId,
        rev: u32,
    ) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT 1 FROM briefs WHERE session = ?1 AND rev = ?3
             AND NOT EXISTS (
                 SELECT 1 FROM brief_sent WHERE session = ?1 AND member = ?2 AND rev >= ?3
             )",
            )?
            .exists(params![session.as_str(), member.as_str(), rev])?)
    }

    pub fn mark_brief_sent(
        &mut self,
        session: &SessionId,
        member: &SessionId,
        rev: u32,
    ) -> Result<()> {
        Self::write_brief_sent(&self.conn, session, member, rev)
    }

    fn write_brief_sent(
        conn: &Connection,
        session: &SessionId,
        member: &SessionId,
        rev: u32,
    ) -> Result<()> {
        conn.execute(
            "INSERT INTO brief_sent(session, member, rev) VALUES (?1, ?2, ?3)
             ON CONFLICT(session, member) DO UPDATE SET rev=excluded.rev WHERE brief_sent.rev < excluded.rev",
            params![session.as_str(), member.as_str(), rev],
        )?;
        Ok(())
    }

    pub fn delete_idea(&mut self, id: &str) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM ideas WHERE id = ?1", [id])? != 0)
    }

    pub fn set_worker(&mut self, session: &SessionId, on: bool) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE sessions SET worker = ?2 WHERE id = ?1",
            params![session.as_str(), on],
        )? != 0)
    }

    pub fn has_queued_tasks(&self) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE state='queued')",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn tasks(&self) -> Result<Vec<Task>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM tasks ORDER BY folder, position, id")?;
        Ok(stmt
            .query_map([], |r| {
                let state: String = r.get("state")?;
                let state = match state.as_str() {
                    "queued" => TaskState::Queued,
                    "assigned" => TaskState::Assigned,
                    "done" => TaskState::Done,
                    "failed" => TaskState::Failed,
                    "cancelled" => TaskState::Cancelled,
                    _ => return Err(rusqlite::Error::InvalidQuery),
                };
                Ok(Task {
                    id: r.get("id")?,
                    folder: r.get("folder")?,
                    text: r.get("text")?,
                    state,
                    assignee: r.get::<_, Option<String>>("assignee")?.map(SessionId),
                    created_by: r.get("created_by")?,
                    created_ms: r.get("created_ms")?,
                    assigned_ms: r.get("assigned_ms")?,
                    finished_ms: r.get("finished_ms")?,
                    result: r.get("result")?,
                    position: r.get("position")?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_task(
        &mut self,
        id: &str,
        folder: &str,
        text: &str,
        by: &str,
        submitted_by: Option<&str>,
        now: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO tasks(id,folder,text,state,created_by,submitted_by,created_ms,position)
             VALUES (?1,?2,?3,'queued',?4,?5,?6,(SELECT COALESCE(MAX(position)+1,0) FROM tasks WHERE folder=?2))",
            params![id, folder, text, by, submitted_by, now],
        )?;
        Ok(())
    }

    pub fn task_submitter(&self, id: &str) -> Result<Option<String>> {
        let row: Option<Option<String>> = self
            .conn
            .query_row("SELECT submitted_by FROM tasks WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(row.flatten())
    }

    pub fn update_task(
        &mut self,
        id: &str,
        text: Option<&str>,
        position: Option<usize>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        let folder: Option<String> = tx
            .query_row(
                "SELECT folder FROM tasks WHERE id=?1 AND state='queued'",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let folder = folder.context("task is not queued")?;
        if let Some(text) = text {
            tx.execute("UPDATE tasks SET text=?2 WHERE id=?1", params![id, text])?;
        }
        if let Some(position) = position {
            let mut ids = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM tasks WHERE folder=?1 AND state='queued' AND id<>?2 ORDER BY position,id",
                )?;
                stmt.query_map(params![folder, id], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            ids.insert(position.min(ids.len()), id.to_owned());
            for (pos, task) in ids.iter().enumerate() {
                tx.execute(
                    "UPDATE tasks SET position=?2 WHERE id=?1",
                    params![task, pos as i64],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn requeue_task(&mut self, id: &str) -> Result<()> {
        anyhow::ensure!(self.conn.execute(
            "UPDATE tasks AS t SET state='queued',assignee=NULL,assigned_ms=NULL,finished_ms=NULL,
             result=NULL,prompt_id=NULL,delivery_seq=NULL,reply_id=NULL,reply=NULL,
             position=(SELECT COALESCE(MAX(position)+1,0) FROM tasks WHERE folder=t.folder)
             WHERE id=?1 AND state IN ('failed','cancelled','done')", [id],
        )? != 0, "task is not finished");
        Ok(())
    }

    pub fn claim_task(
        &mut self,
        session: &SessionId,
        cwd: &std::path::Path,
        now: i64,
    ) -> Result<Option<(String, String, String)>> {
        let mode = self.team_mode()?;
        let worker_owner = if mode == Mode::Team {
            self.session_started_by(session)?
        } else {
            None
        };
        let candidates: Vec<(String, String, String, Option<String>)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id,folder,text,submitted_by FROM tasks WHERE state='queued' AND NOT EXISTS
                 (SELECT 1 FROM tasks WHERE assignee=?1 AND state='assigned') ORDER BY position,id",
            )?;
            let rows = stmt.query_map([session.as_str()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };

        let worker_folders = self.session_folders(session)?;
        let mut next = None;
        for (id, folder, text, submitted_by) in candidates {
            if !cwd.starts_with(&folder) {
                continue;
            }
            if mode == Mode::Team {
                let Some(sub) = submitted_by.as_deref() else {
                    let _ = self.conn.execute(
                        "UPDATE tasks SET result = 'not dispatched in team mode: task has no submitter'
                         WHERE id = ?1 AND state = 'queued' AND result IS NULL",
                        [&id],
                    );
                    continue;
                };
                let Some(person) = self.person(sub)? else {
                    continue;
                };
                // Dispatching steers the worker: the submitter must still be
                // allowed to steer it now, not just when they queued the task.
                // Every workspace the worker is in must allow it.
                let mut workspaces = Vec::new();
                for folder in std::iter::once(cwd.to_path_buf()).chain(worker_folders.clone()) {
                    if let Some(w) = self.workspace_for_path(&folder)?
                        && !workspaces
                            .iter()
                            .any(|o: &styr_core::ipc::WorkspaceInfo| o.id == w.id)
                    {
                        workspaces.push(w);
                    }
                }
                let accesses: Vec<_> = if workspaces.is_empty() {
                    vec![crate::policy::WorkspaceAccess::for_person(None, &person)]
                } else {
                    workspaces
                        .iter()
                        .map(|w| crate::policy::WorkspaceAccess::for_person(Some(w), &person))
                        .collect()
                };
                if accesses.into_iter().any(|access| {
                    crate::policy::authorize_workspace(
                        &person,
                        crate::policy::WorkspaceAction::Steer,
                        access,
                        worker_owner.as_deref() == Some(sub),
                    )
                    .is_err()
                }) {
                    continue;
                }
            }
            next = Some((id, text));
            break;
        }
        let Some((id, text)) = next else {
            return Ok(None);
        };
        let prompt = format!("pipeline:{}", SessionId::generate());
        self.conn.execute(
            "UPDATE tasks SET state='assigned',assignee=?2,assigned_ms=?3,prompt_id=?4,result=NULL WHERE id=?1",
            params![id, session.as_str(), now, prompt],
        )?;
        Ok(Some((id, text, prompt)))
    }

    pub fn finish_task(
        &mut self,
        id: &str,
        state: TaskState,
        result: Option<&str>,
        now: i64,
    ) -> Result<Option<(SessionId, String)>> {
        let allowed = match state {
            TaskState::Done => "done",
            TaskState::Failed => "failed",
            TaskState::Cancelled => "cancelled",
            _ => anyhow::bail!("invalid task outcome"),
        };
        let pending = self.conn.query_row(
            "UPDATE tasks SET state=?2,result=CASE WHEN ?2='done' THEN COALESCE(?3, reply) ELSE ?3 END,finished_ms=?4 WHERE id=?1
             AND (state='assigned' OR (state='queued' AND ?2='cancelled'))
             RETURNING assignee,prompt_id",
            params![id, allowed, result, now],
            |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)),
        ).optional()?.context("task cannot change to that state")?;
        Ok(pending
            .0
            .zip(pending.1)
            .map(|(session, prompt)| (SessionId(session), prompt)))
    }

    pub fn task_assignee(&self, id: &str) -> Result<Option<SessionId>> {
        Ok(self
            .conn
            .query_row("SELECT assignee FROM tasks WHERE id=?1", [id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()?
            .flatten()
            .map(SessionId))
    }

    pub fn fail_interrupted_tasks(&mut self, now: i64) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM queued_prompts WHERE device='pipeline'", [])?;
        tx.execute(
            "UPDATE tasks SET state='failed',finished_ms=?1,result='styrd restarted before the task finished'
             WHERE state='assigned'", [now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn assigned_task(
        &self,
        session: &SessionId,
    ) -> Result<Option<crate::daemon::pipeline::Assignment>> {
        Ok(self.conn.query_row(
            "SELECT id,prompt_id,delivery_seq,reply_id,reply FROM tasks WHERE state='assigned' AND assignee=?1",
            [session.as_str()], |r| Ok(crate::daemon::pipeline::Assignment {
                id: r.get(0)?, prompt_id: r.get(1)?, delivery_seq: r.get(2)?, reply_id: r.get(3)?, reply: r.get(4)?,
            }),
        ).optional()?)
    }

    pub fn note_task_delivery(&mut self, id: &str, seq: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE tasks SET delivery_seq=?2 WHERE id=?1",
            params![id, seq as i64],
        )?;
        Ok(())
    }

    pub fn note_task_reply(&mut self, id: &str, message: &str, reply: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE tasks SET reply_id=?2,reply=?3 WHERE id=?1",
            params![id, message, reply],
        )?;
        Ok(())
    }

    fn row_to_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
        let agent: String = r.get("agent")?;
        let agent: AgentKind = agent.parse().map_err(|e: String| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.into())
        })?;
        Ok(SessionRecord {
            id: SessionId(r.get("id")?),
            native: NativeSessionRef::new(agent, r.get::<_, String>("native_id")?),
            cwd: r.get::<_, Option<String>>("cwd")?.map(PathBuf::from),
            current_cwd: r
                .get::<_, Option<String>>("current_cwd")?
                .map(PathBuf::from),
            transcript_path: r
                .get::<_, Option<String>>("transcript_path")?
                .map(PathBuf::from),
            model: r.get("model")?,
            title: r.get("title")?,
            role: match r.get::<_, Option<String>>("role")?.as_deref() {
                Some("lead") => Some(styr_core::ipc::SessionRole::Lead),
                _ => None,
            },
            shared: r.get::<_, i64>("shared")? != 0,
            worker: r.get::<_, i64>("worker")? != 0,
            created_ms: r.get("created_ms")?,
            updated_ms: r.get("updated_ms")?,
            last_seq: r.get::<_, i64>("last_seq")? as u64,
            spoke_ms: r.get("spoke_ms")?,
            agent_pid: r.get::<_, Option<i64>>("agent_pid")?.map(|p| p as u32),
            launch_id: r.get("launch_id")?,
        })
    }

    pub fn session(&self, id: &SessionId) -> Result<Option<SessionRecord>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM sessions WHERE id = ?1",
                [id.as_str()],
                Self::row_to_session,
            )
            .optional()?)
    }

    pub fn session_by_native(&self, native: &NativeSessionRef) -> Result<Option<SessionRecord>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM sessions WHERE agent = ?1 AND native_id = ?2",
                params![native.agent.as_str(), native.native_id],
                Self::row_to_session,
            )
            .optional()?)
    }

    pub fn sessions(&self) -> Result<Vec<SessionRecord>> {
        let mut st = self
            .conn
            .prepare("SELECT * FROM sessions ORDER BY updated_ms DESC")?;
        let rows = st.query_map([], Self::row_to_session)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn sessions_at_pid(&self, pid: u32) -> Result<Vec<SessionRecord>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT * FROM sessions WHERE agent_pid = ?1")?;
        let rows = stmt.query_map([pid], Self::row_to_session)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn transcript_sessions(&self) -> Result<Vec<SessionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM sessions WHERE shared != 0 AND transcript_path IS NOT NULL
             AND agent IN ('claude', 'codex') ORDER BY updated_ms DESC",
        )?;
        let rows = stmt.query_map([], Self::row_to_session)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn summary_rows(&self, full: bool) -> Result<Vec<SummaryRow>> {
        let (columns, joins) = if full {
            (
                "b.data AS branch_data, sz.data AS size_data, f.title AS form_title, lh.value AS ladder_data",
                "LEFT JOIN session_branches b ON b.session = s.id
                 LEFT JOIN session_sizes sz ON sz.session = s.id
                 LEFT JOIN form_runs f ON f.session = s.id
                 LEFT JOIN meta lk ON lk.key = 'ladder.link.' || s.id
                 LEFT JOIN meta lh ON lh.key = 'ladder.history.' || lk.value",
            )
        } else {
            (
                "NULL AS branch_data, NULL AS size_data, NULL AS form_title, NULL AS ladder_data",
                "",
            )
        };
        let sql = format!(
            "SELECT s.*, n.value AS custom_name, h.value AS summary_helper_id, {columns}
             FROM sessions s
             LEFT JOIN meta n ON n.key = 'name.' || s.id
             LEFT JOIN meta h ON h.key = 'helper_of.' || s.id
             {joins}
             ORDER BY s.updated_ms DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| {
            let optional = |name| r.get::<_, Option<String>>(name).ok().flatten();
            Ok(SummaryRow {
                record: Self::row_to_session(r)?,
                branch: optional("branch_data").and_then(|data| serde_json::from_str(&data).ok()),
                size: optional("size_data")
                    .and_then(|data| serde_json::from_str::<size_store::SizeRecord>(&data).ok())
                    .map(|r| r.choice),
                form_title: optional("form_title"),
                name: optional("custom_name").filter(|n| !n.is_empty()),
                started_by: optional("summary_helper_id").map(SessionId::new),
                ladder: optional("ladder_data").and_then(|data| serde_json::from_str(&data).ok()),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn last_prompt_devices(
        &self,
        include_unshared: bool,
    ) -> Result<std::collections::HashMap<SessionId, String>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT s.id, ({LAST_PROMPT_DEVICE} s.id AND {PROMPT_NOT_ECHO}
                       ORDER BY e.seq DESC LIMIT 1)
             FROM sessions s WHERE ?1 OR s.shared != 0"
        ))?;
        let rows = stmt.query_map([include_unshared], |r| {
            Ok((
                SessionId::new(r.get::<_, String>(0)?),
                r.get::<_, Option<String>>(1)?,
            ))
        })?;
        let mut prompts = std::collections::HashMap::new();
        for row in rows {
            let (id, device) = row?;
            if let Some(device) = device {
                prompts.insert(id, device);
            }
        }
        Ok(prompts)
    }

    /// The last lifecycle or permission request. If it is a valid SessionEnded,
    /// a replay cannot expose activity or open requests, even with trailing
    /// events (e.g. checks). Only sessions which change again need that history.
    pub(crate) fn completed_sessions(&self) -> Result<std::collections::HashSet<SessionId>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id, e.body FROM sessions s
             JOIN events e ON e.rowid = (
                 SELECT rowid FROM events WHERE session_id = s.id
                   AND kind IN ('session_started', 'session_ended', 'permission_requested')
                 ORDER BY seq DESC LIMIT 1)
             WHERE e.kind = 'session_ended'",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                SessionId::new(r.get::<_, String>(0)?),
                r.get::<_, String>(1)?,
            ))
        })?;
        let mut completed = std::collections::HashSet::new();
        for row in rows {
            let (id, body) = row?;
            if matches!(
                serde_json::from_str::<EventKind>(&body),
                Ok(EventKind::SessionEnded { .. })
            ) {
                completed.insert(id);
            }
        }
        Ok(completed)
    }

    /// Find or create the session for `update.native`, then apply its non-empty fields.
    /// Returns the record and whether it was created.
    pub fn upsert_session(
        &mut self,
        update: &SessionUpdate,
        now: TimestampMs,
    ) -> Result<(SessionRecord, bool)> {
        let native = update
            .native
            .as_ref()
            .context("session update without a native id")?;
        let tx = self.conn.transaction()?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT id FROM sessions WHERE agent = ?1 AND native_id = ?2",
                params![native.agent.as_str(), native.native_id],
                |r| r.get(0),
            )
            .optional()?;
        let created = existing.is_none();
        let id = match existing {
            Some(id) => {
                tx.execute(
                    // A `cd` into a subfolder (the agent's shell moved) keeps the
                    // session's own folder; anywhere else is a new folder.
                    "UPDATE sessions SET
                        cwd = CASE
                            WHEN ?2 IS NULL THEN cwd
                            WHEN cwd IS NOT NULL AND substr(?2, 1, length(cwd) + 1) = cwd || '/' THEN cwd
                            ELSE ?2 END,
                        current_cwd = COALESCE(?2, current_cwd),
                        transcript_path = COALESCE(?3, transcript_path),
                        model = COALESCE(?4, model),
                        title = COALESCE(?5, title),
                        updated_ms = ?6,
                        agent_pid = COALESCE(?7, agent_pid),
                        launch_id = COALESCE(?8, launch_id)
                     WHERE id = ?1",
                    params![
                        id,
                        path_str(&update.cwd),
                        path_str(&update.transcript_path),
                        update.model,
                        update.title,
                        now,
                        update.agent_pid.map(|p| p as i64),
                        update.launch_id
                    ],
                )?;
                id
            }
            None => {
                let id = SessionId::generate().0;
                tx.execute(
                    "INSERT INTO sessions (id, agent, native_id, cwd, current_cwd, transcript_path, model, title, created_ms, updated_ms, agent_pid, launch_id)
                     VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?8, ?9, ?10)",
                    params![
                        id,
                        native.agent.as_str(),
                        native.native_id,
                        path_str(&update.cwd),
                        path_str(&update.transcript_path),
                        update.model,
                        update.title,
                        now,
                        update.agent_pid.map(|p| p as i64),
                        update.launch_id
                    ],
                )?;
                id
            }
        };
        tx.commit()?;
        if created {
            // The owner's "hand off automatically in new sessions": written into the
            // session's own record now, so later changes never reach it.
            let on = self.meta(crate::daemon::long_sessions::AUTO_FRESH_DEFAULT_KEY)?.as_deref() == Some("true");
            let key = format!("auto_fresh.{id}");
            if on && self.meta(&key)?.is_none() {
                self.set_meta(&key, r#"{"enabled":true,"state_folder":null}"#)?;
            }
        }
        let rec = self
            .session(&SessionId(id))?
            .context("session vanished after upsert")?;
        Ok((rec, created))
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    /// All meta rows whose key starts with `prefix` (one query).
    pub fn meta_with_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM meta WHERE substr(key, 1, ?2) = ?1")?;
        let rows = stmt
            .query_map(params![prefix, prefix.chars().count() as i64], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn set_meta(&mut self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn delete_meta(&mut self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM meta WHERE key = ?1", [key])?;
        Ok(())
    }

    pub(crate) fn begin_turn_baseline(
        &mut self,
        session: &SessionId,
        seq: u64,
        label: &str,
        cwd: &Path,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO turn_baselines (session_id, seq, label, cwd, reason)
             VALUES (?1, ?2, ?3, ?4, 'the before-turn capture did not finish in time')",
            params![session.as_str(), seq as i64, label, cwd.to_string_lossy()],
        )?;
        Ok(())
    }

    /// Recording checkout identity is safe even if the snapshot itself times out.
    pub(crate) fn identify_turn_checkout(
        &mut self,
        session: &SessionId,
        seq: u64,
        checkout: &Path,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE turn_baselines SET checkout = ?3 WHERE session_id = ?1 AND seq = ?2",
            params![session.as_str(), seq as i64, checkout.to_string_lossy()],
        )?;
        Ok(())
    }

    pub(crate) fn finish_turn_baseline(
        &mut self,
        session: &SessionId,
        seq: u64,
        reason: Option<&str>,
        checkpoint_seq: Option<u64>,
    ) -> Result<()> {
        if reason.is_some() || checkpoint_seq.is_some() {
            self.conn.execute(
                "UPDATE turn_baselines SET reason = ?3, checkpoint_seq = ?4
                 WHERE session_id = ?1 AND seq = ?2",
                params![
                    session.as_str(),
                    seq as i64,
                    reason,
                    checkpoint_seq.map(|s| s as i64)
                ],
            )?;
            return Ok(());
        }
        self.conn.execute(
            "DELETE FROM turn_baselines WHERE session_id = ?1 AND seq = ?2",
            params![session.as_str(), seq as i64],
        )?;
        Ok(())
    }

    pub(crate) fn turn_baselines_for_checkout(
        &self,
        checkout: &Path,
    ) -> Result<Vec<TurnBaselineRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT b.session_id, b.seq, e.at_ms, b.label, b.cwd, b.checkout, b.reason, b.checkpoint_seq
             FROM turn_baselines b
             JOIN events e ON e.session_id = b.session_id AND e.seq = b.seq
             WHERE b.checkout = ?1 OR b.checkout IS NULL",
        )?;
        let rows = stmt
            .query_map([checkout.to_string_lossy()], |row| {
                Ok(TurnBaselineRecord {
                    session: SessionId::from(row.get::<_, String>(0)?.as_str()),
                    seq: row.get::<_, i64>(1)? as u64,
                    at_ms: row.get(2)?,
                    label: row.get(3)?,
                    cwd: PathBuf::from(row.get::<_, String>(4)?),
                    checkout: row.get::<_, Option<String>>(5)?.map(PathBuf::from),
                    reason: row.get(6)?,
                    checkpoint_seq: row.get::<_, Option<i64>>(7)?.map(|s| s as u64),
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Resolve the first prompt's checkpoint for a finished turn while the
    /// checkout can still represent that turn's end.
    pub(crate) fn finish_checkpoint_seq(
        &self,
        session: &SessionId,
        end: u64,
    ) -> Result<Option<u64>> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(b.checkpoint_seq, p.seq)
             FROM events p LEFT JOIN turn_baselines b
               ON b.session_id = p.session_id AND b.seq = p.seq
             WHERE p.session_id = ?1 AND p.kind = 'user_message' AND p.seq < ?2
               AND p.seq > COALESCE((
                 SELECT MAX(seq) FROM events
                 WHERE session_id = ?1 AND seq < ?2
                   AND kind IN ('session_started','session_ended','turn_started','turn_ended','user_message')
                   AND (kind IN ('session_ended','turn_ended')
                        OR (kind = 'session_started' AND json_extract(body, '$.start') != 'compact'))
               ), 0)
               AND NOT EXISTS (
                 SELECT 1 FROM events WHERE session_id = ?1 AND seq > ?2
                   AND kind IN ('session_started','turn_started','turn_ended','user_message')
               )
             ORDER BY p.seq LIMIT 1",
            params![session.as_str(), end as i64],
            |r| r.get::<_, i64>(0),
        ).optional()?.map(|seq| seq as u64))
    }

    /// Move persisted crew links and night starters together. An attempt linked
    /// during the handoff will either be moved here or read the new starter.
    pub(crate) fn save_fresh_successor(
        &mut self,
        old: &SessionId,
        new: &SessionId,
    ) -> Result<Vec<SessionId>> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![format!("fresh_successor.{old}"), new.as_str()],
        )?;
        if old != new
            && tx
                .prepare("SELECT 1 FROM briefs WHERE session = ?1")?
                .exists([old.as_str()])?
        {
            // Keep the original brief for its in-flight deliveries and history.
            // A rollback may make an earlier lead current again.
            tx.execute(
                "DELETE FROM meta WHERE key = ?1",
                [format!("goal_successor.{new}")],
            )?;
            tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![format!("goal_successor.{old}"), new.as_str()],
            )?;
            let ids = params![new.as_str(), old.as_str()];
            tx.execute(
                "INSERT OR IGNORE INTO briefs SELECT ?1, text, rev, updated_ms FROM briefs WHERE session = ?2",
                ids,
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO brief_revisions SELECT ?1, rev, text FROM brief_revisions WHERE session = ?2",
                ids,
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO brief_sent SELECT ?1, member, rev FROM brief_sent WHERE session = ?2",
                ids,
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO brief_adoption
                 SELECT ?1, member, picked_up, answered, awaiting_start, turn_seq FROM brief_adoption WHERE session = ?2",
                ids,
            )?;
            tx.execute(
                "INSERT INTO goal_budgets SELECT ?1, limit_cents, reserve_percent FROM goal_budgets WHERE session = ?2
                 ON CONFLICT(session) DO UPDATE SET limit_cents = excluded.limit_cents,
                     reserve_percent = excluded.reserve_percent",
                ids,
            )?;
            tx.execute(
                "DELETE FROM goal_budgets WHERE session = ?1",
                [old.as_str()],
            )?;
            tx.execute(
                "INSERT INTO goal_sizes SELECT ?1, size FROM goal_sizes WHERE session = ?2
                 ON CONFLICT(session) DO UPDATE SET size = excluded.size",
                ids,
            )?;
            Self::move_goal_permit(&tx, old, new)?;
        }
        let starter = night_store::NIGHT_STARTER_KEY;
        tx.execute(
            "UPDATE meta SET value = ?1 WHERE value = ?2 AND substr(key, 1, length(?3)) = ?3",
            params![new.as_str(), old.as_str(), starter],
        )?;
        let prefix = crate::peers::HELPER_OF_KEY;
        let moved = tx
            .prepare(
                "UPDATE meta SET value = ?1
                 WHERE value = ?2 AND substr(key, 1, length(?3)) = ?3 AND key != ?4
                 RETURNING substr(key, length(?3) + 1)",
            )?
            .query_map(
                params![new.as_str(), old.as_str(), prefix, format!("{prefix}{new}")],
                |r| r.get::<_, String>(0).map(|id| SessionId::from(id.as_str())),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(moved)
    }

    /// Delete a session and (by cascade) its history. Returns whether it existed.
    pub fn delete_session(&mut self, id: &SessionId) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let deleted = tx.execute("DELETE FROM sessions WHERE id = ?1", [id.as_str()])? > 0;
        Self::clear_prompt_queues(&tx, id)?;
        Self::delete_work_of(&tx, id)?;
        tx.commit()?;
        self.summary_token_totals.sessions.remove(id);
        Ok(deleted)
    }

    pub fn set_title_if_empty(&mut self, id: &SessionId, title: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET title = ?2 WHERE id = ?1 AND (title IS NULL OR title = '')",
            params![id.as_str(), title],
        )?;
        Ok(())
    }

    /// Backdates a session's start so tests can reach a day-old Lead without sleeping.
    #[cfg(test)]
    pub(crate) fn set_session_created_for_test(&self, id: &SessionId, created_ms: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET created_ms = ?2 WHERE id = ?1",
            params![id.as_str(), created_ms],
        )?;
        Ok(())
    }

    pub(crate) fn mark_lead(&mut self, id: &SessionId, name: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE sessions SET role = 'lead' WHERE id = ?1",
            [id.as_str()],
        )?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![format!("name.{id}"), name],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn lead_sessions(&self) -> Result<Vec<SessionId>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM sessions WHERE role = 'lead'
             ORDER BY created_ms DESC, id DESC",
        )?;
        let rows = stmt.query_map([], |r| Ok(SessionId::new(r.get::<_, String>(0)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Sessions that run, or last ran, in this terminal.
    pub fn sessions_of_launch(&self, launch: &str) -> Result<Vec<SessionId>> {
        let mut query = self
            .conn
            .prepare("SELECT id FROM sessions WHERE launch_id = ?1")?;
        let rows = query.query_map([launch], |r| r.get::<_, String>(0))?;
        Ok(rows
            .map(|id| id.map(|id| SessionId::from(id.as_str())))
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn clear_launch(&mut self, id: &SessionId) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET launch_id = NULL WHERE id = ?1",
            params![id.as_str()],
        )?;
        Ok(())
    }

    /// Move an existing session to a new wrapper. Its old agent PID cannot
    /// be used to reap it while the new agent is starting.
    pub fn replace_terminal(&mut self, id: &SessionId, launch: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET launch_id = ?2, agent_pid = NULL WHERE id = ?1",
            params![id.as_str(), launch],
        )?;
        Ok(())
    }

    /// Give a placeholder session (see `Daemon::share_launch`) its real native id.
    pub fn rename_native(&mut self, id: &SessionId, native_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET native_id = ?2 WHERE id = ?1",
            params![id.as_str(), native_id],
        )?;
        Ok(())
    }

    pub fn set_shared(&mut self, id: &SessionId, shared: bool, now: TimestampMs) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET shared = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id.as_str(), shared as i64, now],
        )?;
        Ok(())
    }

    /// Append one event, assigning the next per-session sequence number atomically.
    pub fn append(
        &mut self,
        session: &SessionId,
        source: EventSource,
        kind: EventKind,
        at_ms: TimestampMs,
    ) -> Result<Event> {
        self.append_with_audit(session, source, kind, at_ms, None, None)
    }

    pub(crate) fn append_ingested(
        &mut self,
        session: &SessionId,
        source: EventSource,
        kind: EventKind,
        at_ms: TimestampMs,
    ) -> Result<(Event, bool)> {
        self.append_record(session, source, kind, at_ms, None, None)
    }

    pub(crate) fn append_with_audit(
        &mut self,
        session: &SessionId,
        source: EventSource,
        kind: EventKind,
        at_ms: TimestampMs,
        audit: Option<&AuditEntry>,
        menu_key: Option<&str>,
    ) -> Result<Event> {
        self.append_record(session, source, kind, at_ms, audit, menu_key)
            .map(|(event, _)| event)
    }

    /// A second resolution replacing a "cancelled" one, with its audit. Unlike a
    /// first one it has no side effects: the session's inbox claim may by now be
    /// for a newer request.
    pub(crate) fn append_correction(
        &mut self,
        session: &SessionId,
        source: EventSource,
        kind: EventKind,
        at_ms: TimestampMs,
        audit: Option<&AuditEntry>,
        menu_key: Option<&str>,
    ) -> Result<Event> {
        let tx = self.conn.transaction()?;
        let event = Self::append_event(&tx, session, source, kind, at_ms)?;
        if let Some(audit) = audit {
            Self::write_audit(&tx, audit)?;
        }
        if let Some(key) = menu_key {
            tx.execute("DELETE FROM meta WHERE key = ?1", [key])?;
        }
        let cursor = catch_up::database_cursor(&tx)?;
        tx.commit()?;
        self.committed_catch_up
            .fetch_max(cursor, std::sync::atomic::Ordering::Release);
        Ok(event)
    }

    fn append_record(
        &mut self,
        session: &SessionId,
        source: EventSource,
        kind: EventKind,
        at_ms: TimestampMs,
        audit: Option<&AuditEntry>,
        menu_key: Option<&str>,
    ) -> Result<(Event, bool)> {
        let tx = self.conn.transaction()?;
        let event = Self::append_with_effects(&tx, session, source, kind, at_ms)?;
        let brief_changed = brief_adoption::observe(&tx, &event)?;
        if let Some(audit) = audit {
            Self::write_audit(&tx, audit)?;
        }
        if let Some(key) = menu_key {
            tx.execute("DELETE FROM meta WHERE key = ?1", [key])?;
        }
        let cursor = if matches!(
            event.kind,
            EventKind::PermissionRequested { .. } | EventKind::PermissionResolved { .. }
        ) {
            Some(catch_up::database_cursor(&tx)?)
        } else {
            None
        };
        tx.commit()?;
        if let Some(cursor) = cursor {
            self.committed_catch_up
                .fetch_max(cursor, std::sync::atomic::Ordering::Release);
        }
        Ok((event, brief_changed))
    }

    pub(crate) fn append_automatic_permission(
        &mut self,
        session: &SessionId,
        source: EventSource,
        request: EventKind,
        resolution: EventKind,
        at_ms: TimestampMs,
    ) -> Result<[Event; 2]> {
        let tx = self.conn.transaction()?;
        let request = Self::append_with_effects(&tx, session, source, request, at_ms)?;
        let resolution = Self::append_with_effects(&tx, session, source, resolution, at_ms)?;
        let cursor = catch_up::database_cursor(&tx)?;
        tx.commit()?;
        self.committed_catch_up
            .fetch_max(cursor, std::sync::atomic::Ordering::Release);
        Ok([request, resolution])
    }

    pub(crate) fn append_edit_overlap_notices(
        &mut self,
        notices: Vec<(SessionId, Vec<EditOverlapNotice>)>,
        at_ms: TimestampMs,
    ) -> Result<Vec<(SessionId, Vec<Event>)>> {
        if notices.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.conn.transaction()?;
        let mut published = Vec::with_capacity(notices.len());
        for (session, notices) in notices {
            let mut events = Vec::with_capacity(notices.len());
            for notice in notices {
                let kind = EventKind::Notice {
                    level: Level::Info,
                    text: PRIVATE_NOTICE.into(),
                };
                let event = Self::append_with_effects(
                    &tx,
                    &session,
                    EventSource::Daemon,
                    kind,
                    at_ms,
                )?;
                // The public event stays a plain notice. Keep its private text
                // in the stored body so only authorized history reads can add it.
                tx.execute(
                    "UPDATE events SET body = json_set(body, '$.edit_overlap', json(?3))
                     WHERE session_id = ?1 AND seq = ?2",
                    params![session.as_str(), event.seq as i64, serde_json::to_string(&notice)?],
                )?;
                events.push(event);
            }
            published.push((session, events));
        }
        tx.commit()?;
        Ok(published)
    }

    pub(crate) fn edit_overlap_notice(&self, event: &Event) -> Result<Option<EditOverlapNotice>> {
        let body: Option<String> = self.conn.query_row(
            "SELECT json_extract(body, '$.edit_overlap') FROM events
             WHERE session_id = ?1 AND seq = ?2",
            params![event.session.as_str(), event.seq as i64],
            |r| r.get(0),
        ).optional()?.flatten();
        body.map(|body| serde_json::from_str(&body).map_err(Into::into)).transpose()
    }

    fn append_with_effects(
        conn: &Connection,
        session: &SessionId,
        source: EventSource,
        kind: EventKind,
        at_ms: TimestampMs,
    ) -> Result<Event> {
        match &kind {
            EventKind::SessionEnded { .. } => {
                conn.execute(
                    "DELETE FROM queued_prompts WHERE session = ?1 AND batch IS NULL",
                    [session.as_str()],
                )?;
                conn.execute(
                    "UPDATE queued_prompts SET review_after_ms = MIN(review_after_ms, ?2), review_only = 1
                     WHERE session = ?1 AND batch IS NOT NULL",
                    params![session.as_str(), at_ms],
                )?;
            }
            EventKind::UserMessage {
                prompt_id: Some(id),
                ..
            } => {
                conn.execute(
                    "DELETE FROM queued_prompts WHERE session = ?1 AND prompt_id = ?2 AND NOT anonymous AND batch IS NULL",
                    params![session.as_str(), id],
                )?;
            }
            EventKind::PermissionResolved { .. } => {
                conn.execute(
                    "DELETE FROM inbox_claims WHERE item_kind = 'session' AND item_id = ?1",
                    [session.as_str()],
                )?;
            }
            _ => {}
        }
        Self::append_event(conn, session, source, kind, at_ms)
    }

    /// Sharing and its event commit together, with the lead and owner for a
    /// directly started helper. A phone must only see the complete relationship.
    pub(crate) fn append_sharing(
        &mut self,
        session: &SessionId,
        source: EventSource,
        shared: bool,
        at_ms: TimestampMs,
        helper: Option<(&SessionId, Option<&str>)>,
        cancelled: &[RequestId],
    ) -> Result<(Vec<Event>, Event)> {
        let tx = self.conn.transaction()?;
        if let Some((lead, owner)) = helper {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                params![
                    format!("{}{session}", crate::peers::HELPER_OF_KEY),
                    lead.as_str()
                ],
            )?;
            tx.execute(
                "UPDATE sessions SET started_by = ?2 WHERE id = ?1",
                params![session.as_str(), owner],
            )?;
        }
        let mut resolutions = Vec::new();
        for request in cancelled {
            resolutions.push(Self::append_event(
                &tx,
                session,
                EventSource::Daemon,
                EventKind::PermissionResolved {
                    request: request.clone(),
                    outcome: styr_core::event::PermissionOutcome::Cancelled,
                    by: styr_core::event::Resolver::Daemon,
                    decided_by: None,
                },
                at_ms,
            )?);
        }
        if !resolutions.is_empty() {
            tx.execute(
                "DELETE FROM inbox_claims WHERE item_kind = 'session' AND item_id = ?1",
                [session.as_str()],
            )?;
        }
        tx.execute(
            "UPDATE sessions SET shared = ?2 WHERE id = ?1",
            params![session.as_str(), shared],
        )?;
        if !shared {
            Self::clear_prompt_queues(&tx, session)?;
        }
        let event = Self::append_event(
            &tx,
            session,
            source,
            EventKind::SharingChanged { shared },
            at_ms,
        )?;
        tx.commit()?;
        Ok((resolutions, event))
    }

    fn append_event(
        conn: &Connection,
        session: &SessionId,
        source: EventSource,
        kind: EventKind,
        at_ms: TimestampMs,
    ) -> Result<Event> {
        let seq: i64 = conn
            .query_row(
                "UPDATE sessions SET last_seq = last_seq + 1, updated_ms = ?2,
                     spoke_ms = CASE WHEN ?3 THEN ?2 ELSE spoke_ms END
                 WHERE id = ?1 RETURNING last_seq",
                params![
                    session.as_str(),
                    at_ms,
                    matches!(
                        kind,
                        EventKind::TurnEnded { .. } | EventKind::PermissionRequested { .. }
                    )
                ],
                |r| r.get(0),
            )
            .optional()?
            .with_context(|| format!("unknown session {session}"))?;
        let app_prompt_read = if let EventKind::UserMessage {
            origin: styr_core::event::Origin::Remote(device),
            prompt_id: Some(id),
            ..
        } = &kind
        {
            conn.prepare_cached(
                "SELECT 1 FROM app_prompts WHERE session = ?1 AND id = ?2 AND device = ?3 AND NOT recalled",
            )?.exists(params![session.as_str(), id, device.as_str()])?
        } else {
            false
        };
        let event = Event {
            session: session.clone(),
            seq: seq as u64,
            at_ms,
            source,
            app_prompt_read,
            kind,
        };
        let body = if app_prompt_read {
            let mut body = serde_json::to_value(&event.kind)?;
            body["app_prompt_read"] = true.into();
            body.to_string()
        } else if let EventKind::PermissionRequested { tool, .. } = &event.kind
            && tool.kind == styr_core::event::ToolKind::Execute
        {
            // A session can move to another repo. Keep the original folder
            // private to the store, alongside the request it belongs to.
            let cwd: Option<String> = conn.query_row(
                "SELECT COALESCE(current_cwd, cwd) FROM sessions WHERE id = ?1",
                [session.as_str()],
                |r| r.get(0),
            )?;
            let mut body = serde_json::to_value(&event.kind)?;
            // Resolve once at request time. A worktree or symlink may be
            // gone or point somewhere else by the time history is read.
            if let Some(folder) = cwd.as_deref().and_then(learn_store::command_folder) {
                body["command_cwd"] = folder.cwd.into();
                body["command_repo"] = folder.repo.into();
            }
            body.to_string()
        } else {
            serde_json::to_string(&event.kind)?
        };
        conn.execute(
            "INSERT INTO events (session_id, seq, at_ms, source, kind, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                session.as_str(),
                seq,
                at_ms,
                enum_str(&source),
                event.kind.name(),
                body
            ],
        )?;
        Ok(event)
    }

    pub(crate) fn first_user_prompt(&self, session: &SessionId) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT json_extract(body, '$.text') FROM events
             WHERE session_id = ?1 AND kind = 'user_message' ORDER BY seq LIMIT 1",
                [session.as_str()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Up to `limit` events after `since_seq`. A row that no longer decodes (written
    /// by a newer or broken build) is skipped and logged, never an error: one bad
    /// row must not break every backfill.
    /// Where to read the events of a window that began at `since_ms`: just before
    /// its first event, but never more than `tail` events behind the newest.
    pub fn window_start_seq(&self, session: &SessionId, since_ms: i64, tail: u64) -> Result<u64> {
        let (first, last): (Option<i64>, Option<i64>) = self.conn.query_row(
            "SELECT MIN(CASE WHEN at_ms >= ?2 THEN seq END), MAX(seq) FROM events WHERE session_id = ?1",
            params![session.as_str(), since_ms],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let last = last.unwrap_or(0).max(0) as u64;
        let first = first.map_or(last, |f| (f.max(1) - 1) as u64);
        Ok(first.max(last.saturating_sub(tail)))
    }

    pub fn events_since(
        &self,
        session: &SessionId,
        since_seq: u64,
        limit: u32,
    ) -> Result<Vec<Event>> {
        let mut st = self.conn.prepare(
            "SELECT seq, at_ms, source, body FROM events WHERE session_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )?;
        let mut out = Vec::new();
        let mut after = since_seq;
        loop {
            let want = limit - out.len() as u32;
            let rows = st.query_map(params![session.as_str(), after as i64, want], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            let mut fetched = 0;
            for row in rows {
                let (seq, at_ms, source, body) = row?;
                fetched += 1;
                after = seq as u64;
                if let Some(event) = Self::decode_event(session, seq, at_ms, source, &body) {
                    out.push(event);
                }
            }
            // Short of `limit` only because rows were skipped: read on.
            if fetched < want || out.len() as u32 >= limit {
                break;
            }
        }
        Ok(out)
    }

    fn decode_event(
        session: &SessionId,
        seq: i64,
        at_ms: i64,
        source: String,
        body: &str,
    ) -> Option<Event> {
        let decoded = serde_json::from_value(serde_json::Value::String(source))
            .and_then(|source| Ok((source, serde_json::from_str(body)?)));
        match decoded {
            Ok((source, kind)) => {
                // Only user messages carrying a prompt id can have a read receipt.
                #[derive(serde::Deserialize)]
                struct Receipt {
                    #[serde(default)]
                    app_prompt_read: bool,
                }
                let app_prompt_read = matches!(
                    kind,
                    EventKind::UserMessage {
                        prompt_id: Some(_),
                        ..
                    }
                ) && serde_json::from_str::<Receipt>(body)
                    .is_ok_and(|r| r.app_prompt_read);
                Some(Event {
                    session: session.clone(),
                    seq: seq as u64,
                    at_ms,
                    source,
                    app_prompt_read,
                    kind,
                })
            }
            Err(e) => {
                tracing::warn!(%session, seq, "skipping an event that doesn't decode: {e}");
                None
            }
        }
    }

    /// Read a bounded sequence interval. Skipped rows still count toward the interval.
    pub(crate) fn events_between(
        &self,
        session: &SessionId,
        from: u64,
        through: u64,
    ) -> Result<Vec<Event>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, at_ms, source, body FROM events
             WHERE session_id=?1 AND seq BETWEEN ?2 AND ?3 ORDER BY seq",
        )?;
        let mut rows = stmt.query(params![session.as_str(), from as i64, through as i64])?;
        let mut events = Vec::new();
        while let Some(row) = rows.next()? {
            if let Some(event) = Self::decode_event(
                session,
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                &row.get::<_, String>(3)?,
            ) {
                events.push(event);
            }
        }
        Ok(events)
    }

    /// Include the last turn's start and all its prompt parts. The daemon can
    /// record a start when it delivers a prompt, followed by the agent's hook.
    pub(crate) fn phone_turn_start(&self, session: &SessionId, head: u64) -> Result<Option<u64>> {
        Ok(self.conn.query_row(
            "WITH anchor AS (
                SELECT seq, kind FROM events INDEXED BY events_turn_boundaries
                WHERE session_id=?1 AND seq<=?2
                  AND kind IN ('session_started','session_ended','turn_started','turn_ended','user_message')
                  AND kind IN ('turn_started','user_message','session_started')
                ORDER BY seq DESC LIMIT 1
             ), boundary AS (
                SELECT COALESCE(MAX(seq),0) AS seq FROM events INDEXED BY events_turn_boundaries
                WHERE session_id=?1 AND seq<(SELECT seq FROM anchor)
                  AND kind IN ('session_started','session_ended','turn_started','turn_ended','user_message')
                  AND kind IN ('turn_ended','session_started','session_ended')
             ), starts AS (
                SELECT seq, source FROM events INDEXED BY events_turn_boundaries
                WHERE session_id=?1 AND seq>(SELECT seq FROM boundary) AND seq<=(SELECT seq FROM anchor)
                  AND kind IN ('session_started','session_ended','turn_started','turn_ended','user_message')
                  AND kind='turn_started' ORDER BY seq DESC LIMIT 2
             )
             SELECT CASE
                WHEN (SELECT kind FROM anchor)='session_started' THEN NULL
                WHEN (SELECT source FROM starts ORDER BY seq DESC LIMIT 1)='hook'
                     AND (SELECT source FROM starts ORDER BY seq DESC LIMIT 1 OFFSET 1)='daemon'
                    THEN (SELECT seq FROM starts ORDER BY seq DESC LIMIT 1 OFFSET 1)
                ELSE COALESCE((SELECT MAX(seq) FROM starts), (SELECT seq FROM anchor))
             END",
            params![session.as_str(), head as i64],
            |r| r.get::<_, Option<i64>>(0),
        )?.map(|seq| seq as u64))
    }

    /// The device that sent the session's latest prompt (`origin.device`), if any.
    pub(crate) fn last_user_message(&self, id: &SessionId) -> Result<Option<(u64, String)>> {
        Ok(self.conn.query_row(
            "SELECT seq,json_extract(body,'$.text') FROM events WHERE session_id=?1 AND kind='user_message' ORDER BY seq DESC LIMIT 1",
            [id.as_str()], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?)),
        ).optional()?)
    }

    pub(crate) fn last_user_message_seq(&self, id: &SessionId) -> Result<Option<u64>> {
        Ok(self.conn.query_row(
            "SELECT seq FROM events WHERE session_id=?1 AND kind='user_message' ORDER BY seq DESC LIMIT 1",
            [id.as_str()], |r| r.get::<_, i64>(0),
        ).optional()?.map(|seq| seq as u64))
    }

    /// The first-message background must actually have arrived, not just some
    /// unrelated user message typed into the replacement while it starts.
    pub(crate) fn fresh_handoff_received(
        &self,
        replacement: &SessionId,
        old: &SessionId,
    ) -> Result<bool> {
        let prefix = format!("Styrman background:\nHandoff from session {old}:\n");
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE session_id=?1 AND kind='notice'
             AND substr(json_extract(body,'$.text'),1,length(?2))=?2)",
            params![replacement.as_str(), prefix],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn last_turn_is_finished(&self, id: &SessionId) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT kind='turn_ended' FROM events WHERE session_id=?1 AND kind IN ('turn_ended','turn_started','user_message','session_started','session_ended') ORDER BY seq DESC LIMIT 1",
            [id.as_str()], |r| r.get::<_, bool>(0),
        ).optional()?.unwrap_or(false))
    }

    /// The end of the session's latest turn, unless a prompt or turn came after it.
    pub(crate) fn finished_turn(&self, id: &SessionId) -> Result<Option<(u64, TurnEndReason)>> {
        let Some(seq) = self.last_turn_end_seq(id)? else {
            return Ok(None);
        };
        let superseded = self
            .conn
            .prepare_cached(
                "SELECT 1 FROM events WHERE session_id = ?1 AND seq > ?2
                 AND kind IN ('turn_started', 'user_message')",
            )?
            .exists(params![id.as_str(), seq as i64])?;
        if superseded {
            return Ok(None);
        }
        Ok(self
            .events_since(id, seq - 1, 1)?
            .pop()
            .and_then(|event| match event.kind {
                EventKind::TurnEnded { reason, .. } => Some((seq, reason)),
                _ => None,
            }))
    }

    pub(crate) fn last_turn_end_seq(&self, id: &SessionId) -> Result<Option<u64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT seq FROM events WHERE session_id = ?1 AND kind = 'turn_ended'
                 ORDER BY seq DESC LIMIT 1",
                [id.as_str()],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .map(|seq| seq as u64))
    }

    /// What the agent said last in the turn that ended at `end`.
    pub(crate) fn turn_reply(&self, id: &SessionId, end: u64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT CASE
                    WHEN kind = 'turn_ended' THEN json_extract(body, '$.last_message')
                    WHEN json_extract(body, '$.mode') = 'final' THEN json_extract(body, '$.text')
                 END AS reply
                 FROM events WHERE session_id = ?1 AND seq <= ?2
                   AND seq > (SELECT COALESCE(MAX(seq), 0) FROM events
                              WHERE session_id = ?1 AND seq < ?2 AND kind = 'turn_ended')
                   AND kind IN ('assistant_message', 'turn_ended') AND json_valid(body)
                   AND trim(reply, char(9, 10, 13, 32)) != ''
                 ORDER BY seq DESC LIMIT 1",
                params![id.as_str(), end as i64],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The error a turn that ended at `end` stopped with, if the agent gave one.
    pub(crate) fn turn_error(&self, id: &SessionId, end: u64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT json_extract(body, '$.message') FROM events
                 WHERE session_id = ?1 AND seq < ?2 AND kind = 'error' AND json_valid(body)
                   AND seq > (SELECT COALESCE(MAX(seq), 0) FROM events
                              WHERE session_id = ?1 AND seq < ?2 AND kind = 'turn_ended')
                 ORDER BY seq DESC LIMIT 1",
                params![id.as_str(), end as i64],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Whether a turn of this session was stopped by hand at or after `since_ms`.
    pub(crate) fn interrupted_since(&self, id: &SessionId, since_ms: i64) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT 1 FROM events WHERE session_id = ?1 AND kind = 'turn_ended' AND at_ms >= ?2
                 AND (CASE WHEN json_valid(body) THEN json_extract(body, '$.reason') END) = 'interrupted'",
            )?
            .exists(params![id.as_str(), since_ms])?)
    }

    pub fn last_prompt_device(&self, session: &SessionId) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "{LAST_PROMPT_DEVICE} ?1 AND {PROMPT_NOT_ECHO}
                          ORDER BY e.seq DESC LIMIT 1"
                ),
                [session.as_str()],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// The last persisted lifecycle event determines whether a session ended.
    pub(crate) fn last_session_ended(&self, session: &SessionId) -> Result<Option<bool>> {
        let ended = self
            .conn
            .query_row(
                "SELECT kind = 'session_ended' FROM events
             WHERE session_id = ?1 AND kind IN ('session_started', 'session_ended')
             ORDER BY seq DESC LIMIT 1",
                [session.as_str()],
                |r| r.get::<_, bool>(0),
            )
            .optional()?;
        Ok(ended)
    }

    pub(crate) fn session_ended_at(&self, session: &SessionId) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT CASE kind WHEN 'session_ended' THEN at_ms END FROM events
                 WHERE session_id = ?1 AND kind IN ('session_started', 'session_ended')
                 ORDER BY seq DESC LIMIT 1",
                [session.as_str()],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten())
    }

    pub(crate) fn last_repo_reply(&self, session: &SessionId) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT CASE
                    WHEN kind = 'turn_ended' THEN json_extract(body, '$.last_message')
                    WHEN json_extract(body, '$.mode') = 'final' THEN json_extract(body, '$.text')
                 END AS reply
                 FROM events WHERE session_id = ?1
                   AND kind IN ('assistant_message', 'turn_ended') AND json_valid(body)
                   AND trim(reply, char(9, 10, 13, 32)) != ''
                 ORDER BY seq DESC LIMIT 1",
                [session.as_str()],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub(crate) fn unshared_since(&self, session: &SessionId, since: u64) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT 1 FROM events WHERE session_id = ?1 AND seq > ?2
             AND kind = 'sharing_changed' AND json_extract(body, '$.shared') = 0",
            )?
            .exists(params![session.as_str(), since as i64])?)
    }

    pub(crate) fn session_closed_since(&self, session: &SessionId, since: u64) -> Result<bool> {
        Ok(self.conn.prepare_cached(
            "SELECT 1 FROM events WHERE session_id = ?1 AND seq > ?2
             AND (kind = 'session_ended' OR (kind = 'sharing_changed' AND json_extract(body, '$.shared') = 0))",
        )?.exists(params![session.as_str(), since as i64])?)
    }

    /// All event kinds of a session, oldest first (for rebuilding status on start).
    /// Rows that don't decode are skipped and logged.
    /// Requests with no `PermissionResolved` in their session's history, across
    /// all sessions (one indexed scan of the request events).
    pub(crate) fn unanswered_requests(&self) -> Result<Vec<(SessionId, RequestId)>> {
        let mut st = self.conn.prepare(
            "SELECT DISTINCT q.session_id,
                    (CASE WHEN json_valid(q.body) THEN json_extract(q.body, '$.request') END) AS r
             FROM events q
             WHERE q.kind = 'permission_requested' AND r IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM events a
                   WHERE a.session_id = q.session_id AND a.kind = 'permission_resolved'
                     AND (CASE WHEN json_valid(a.body) THEN json_extract(a.body, '$.request') END) = r)
             ORDER BY q.session_id, r",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                SessionId::new(r.get::<_, String>(0)?),
                RequestId::from(r.get::<_, String>(1)?),
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn permission_resolved(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT 1 FROM events WHERE session_id = ?1 AND kind = 'permission_resolved'
             AND (CASE WHEN json_valid(body) THEN json_extract(body, '$.request') END) = ?2",
            )?
            .exists(params![session.as_str(), request.as_str()])?)
    }

    pub(super) fn goal_permission_outcome(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<Option<styr_core::event::PermissionOutcome>> {
        let body: Option<String> = self
            .conn
            .query_row(
                "SELECT body FROM events WHERE session_id = ?1 AND kind = 'permission_resolved'
             AND (CASE WHEN json_valid(body) THEN json_extract(body, '$.request') END) = ?2
             ORDER BY seq DESC LIMIT 1",
                params![session.as_str(), request.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        body.map(|body| {
            let EventKind::PermissionResolved { outcome, .. } = serde_json::from_str(&body)? else {
                bail!("invalid permission resolution event");
            };
            Ok(outcome)
        })
        .transpose()
    }

    /// The call of the background shell `shell` in this session, when nothing has
    /// ended it yet. Indexed by session and shell: a stop never loads the history.
    pub fn unended_task_for_shell(&self, session: &SessionId, shell: &str) -> Result<Option<ToolCallId>> {
        let call: Option<String> = self
            .conn
            .query_row(
                "SELECT json_extract(s.body, '$.call') FROM events s
                 WHERE s.session_id = ?1 AND s.kind = 'task_started'
                   AND json_extract(s.body, '$.shell') = ?2
                   AND NOT EXISTS (
                       SELECT 1 FROM events e WHERE e.session_id = ?1 AND e.kind = 'task_ended'
                         AND json_extract(e.body, '$.call') = json_extract(s.body, '$.call'))
                 ORDER BY s.seq DESC LIMIT 1",
                params![session.as_str(), shell],
                |r| r.get(0),
            )
            .optional()?;
        Ok(call.map(ToolCallId))
    }

    /// What `session` did from `since` on: when it first got to work, and whether
    /// something it left running in the background has no end on record. A call that
    /// may have gone to the background (a subagent) counts as running until its end
    /// is recorded, and so does a schedule that can wake the session.
    pub(crate) fn work_since(
        &self,
        session: &SessionId,
        since: TimestampMs,
    ) -> Result<(Option<TimestampMs>, bool)> {
        let mut stmt = self.conn.prepare(
            "SELECT at_ms, kind, json_extract(body, '$.call'),
                    CASE WHEN kind = 'tool_call' THEN json_extract(body, '$.status') END,
                    CASE WHEN kind = 'tool_call' THEN json_extract(body, '$.tool.name') END,
                    CASE WHEN kind = 'tool_call'
                         THEN json_extract(body, '$.tool.input.run_in_background') = 1 END
             FROM events WHERE session_id = ?1 AND at_ms >= ?2 AND kind IN (
                 'user_message', 'turn_started', 'assistant_message', 'reasoning',
                 'tool_call', 'task_started', 'task_ended')
             ORDER BY seq",
        )?;
        let mut rows = stmt.query(params![session.as_str(), since])?;
        let mut first: Option<TimestampMs> = None;
        let mut scheduled = false;
        let mut open = std::collections::HashSet::new();
        let mut ended = std::collections::HashSet::new();
        while let Some(row) = rows.next()? {
            let at: TimestampMs = row.get(0)?;
            first = Some(first.map_or(at, |first| first.min(at)));
            let kind: String = row.get(1)?;
            let Some(call) = row.get::<_, Option<String>>(2)? else {
                continue;
            };
            let name: Option<String> = row.get(4)?;
            let name = name.as_deref().unwrap_or_default();
            match kind.as_str() {
                "task_started" => {
                    open.insert(call);
                }
                "task_ended" => {
                    open.remove(&call);
                    ended.insert(call);
                }
                "tool_call" if row.get::<_, Option<String>>(3)?.as_deref() == Some("failed") => {
                    open.remove(&call);
                    ended.insert(call);
                }
                "tool_call" => {
                    scheduled |= name == "CronCreate";
                    if matches!(name, "Agent" | "Task" | "Workflow" | "Monitor")
                        || row.get::<_, Option<bool>>(5)? == Some(true)
                    {
                        open.insert(call);
                    }
                }
                _ => {}
            }
        }
        Ok((first, scheduled || !open.is_subset(&ended)))
    }

    pub fn event_kinds(&self, session: &SessionId) -> Result<Vec<EventKind>> {
        let timed = self.timed_event_kinds(session)?;
        Ok(timed.into_iter().map(|(_, kind)| kind).collect())
    }

    /// `event_kinds` with when each was recorded.
    pub(crate) fn timed_event_kinds(
        &self,
        session: &SessionId,
    ) -> Result<Vec<(TimestampMs, EventKind)>> {
        let mut st = self
            .conn
            .prepare("SELECT at_ms, body FROM events WHERE session_id = ?1 ORDER BY seq")?;
        let rows = st.query_map([session.as_str()], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (at_ms, body) = row?;
            match serde_json::from_str(&body) {
                Ok(kind) => out.push((at_ms, kind)),
                // One bad row must not keep the daemon from starting.
                Err(e) => tracing::warn!(%session, "skipping an event that doesn't decode: {e}"),
            }
        }
        Ok(out)
    }

    /// Events of shared sessions with `at_ms > since_ms`, ordered by session and seq.
    /// Rows that don't decode are skipped and logged.
    pub fn shared_events_after(
        &self,
        since_ms: TimestampMs,
    ) -> Result<Vec<(SessionId, TimestampMs, EventKind)>> {
        let mut st = self.conn.prepare(
            "SELECT e.session_id, e.at_ms, e.body
             FROM events e INDEXED BY events_at_ms
             JOIN sessions s ON s.id = e.session_id
             WHERE s.shared = 1 AND e.at_ms > ?1
             ORDER BY e.session_id, e.seq",
        )?;
        let rows = st.query_map([since_ms], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (session, at_ms, body) = row?;
            match serde_json::from_str(&body) {
                Ok(kind) => out.push((SessionId::new(session), at_ms, kind)),
                Err(e) => tracing::warn!(%session, "skipping an event that doesn't decode: {e}"),
            }
        }
        Ok(out)
    }
}

impl Store {
    pub fn insert_device(
        &mut self,
        id: &str,
        name: &str,
        secret_hash: &[u8],
        now: TimestampMs,
    ) -> Result<()> {
        self.insert_paired_device(id, name, secret_hash, now, None)
    }

    pub(crate) fn insert_paired_device(
        &self,
        id: &str,
        name: &str,
        secret_hash: &[u8],
        now: TimestampMs,
        person: Option<&str>,
    ) -> Result<()> {
        let inserted = self.conn.execute(
            "INSERT INTO devices (id, name, secret_hash, created_ms, person_id)
             SELECT ?1, ?2, ?3, ?4, ?5
             WHERE ?5 IS NULL OR EXISTS (SELECT 1 FROM people WHERE id = ?5 AND removed = 0)",
            params![id, name, secret_hash, now, person],
        )?;
        anyhow::ensure!(
            inserted == 1,
            "the pairing code's person is no longer active"
        );
        Ok(())
    }

    fn row_to_device(r: &rusqlite::Row<'_>) -> rusqlite::Result<DeviceRecord> {
        Ok(DeviceRecord {
            id: r.get("id")?,
            name: r.get("name")?,
            secret_hash: r.get("secret_hash")?,
            created_ms: r.get("created_ms")?,
            last_seen_ms: r.get("last_seen_ms")?,
            revoked: r.get::<_, i64>("revoked")? != 0,
            push_token: r.get("push_token")?,
            push_env: r.get("push_env")?,
            push_platform: if r.get::<_, String>("push_platform")? == "fcm" {
                styr_core::phone::PushPlatform::Fcm
            } else {
                styr_core::phone::PushPlatform::Apns
            },
            activity_token: r.get("activity_token")?,
            start_token: r.get("start_token")?,
            notify: r.get::<_, i64>("notify")? != 0,
            notify_finished: r.get::<_, i64>("notify_finished")? != 0,
            reminder_minutes: r.get("reminder_minutes")?,
            notify_checks: styr_core::phone::ChecksNotify::parse(
                r.get::<_, Option<String>>("notify_checks")?
                    .as_deref()
                    .unwrap_or_default(),
            ),
        })
    }

    pub fn device(&self, id: &str) -> Result<Option<DeviceRecord>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM devices WHERE id = ?1",
                [id],
                Self::row_to_device,
            )
            .optional()?)
    }

    pub fn devices(&self) -> Result<Vec<DeviceRecord>> {
        let mut st = self
            .conn
            .prepare("SELECT * FROM devices ORDER BY created_ms")?;
        let rows = st.query_map([], Self::row_to_device)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn touch_device(&mut self, id: &str, now: TimestampMs) -> Result<()> {
        self.conn.execute(
            "UPDATE devices SET last_seen_ms = ?2 WHERE id = ?1",
            params![id, now],
        )?;
        Ok(())
    }

    pub fn set_push_token(
        &mut self,
        id: &str,
        token: &str,
        env: &str,
        platform: styr_core::phone::PushPlatform,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE devices SET push_token = ?2, push_env = ?3, push_platform = ?4 WHERE id = ?1 AND NOT revoked",
            params![id, token, env, platform.as_str()],
        )?;
        Ok(())
    }

    pub fn forget_push_token(&mut self, device: &DeviceRecord) -> Result<()> {
        self.conn.execute(
            "UPDATE devices SET push_token = NULL, push_env = NULL
             WHERE id = ?1 AND push_token = ?2 AND push_env IS ?3 AND push_platform = ?4",
            params![
                device.id,
                device.push_token,
                device.push_env,
                device.push_platform.as_str()
            ],
        )?;
        Ok(())
    }

    /// Append before the prompt can be handed to any consumer or acknowledged.
    /// Claim the next-step buttons of `turn`: false when already claimed.
    pub(crate) fn claim_next_step(&self, session: &SessionId, turn: u64) -> Result<bool> {
        Ok(self.conn.execute(
            "INSERT OR IGNORE INTO next_step_claims (session, turn) VALUES (?1, ?2)",
            params![session.as_str(), turn as i64],
        )? == 1)
    }

    pub(crate) fn release_next_step(&self, session: &SessionId, turn: u64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM next_step_claims WHERE session = ?1 AND turn = ?2",
            params![session.as_str(), turn as i64],
        )?;
        Ok(())
    }

    /// Whether any prompt for `session` was accepted and not yet picked up.
    pub(crate) fn has_queued_prompts(&self, session: &SessionId) -> Result<bool> {
        Ok(self
            .conn
            .prepare("SELECT 1 FROM queued_prompts WHERE session = ?1 LIMIT 1")?
            .exists([session.as_str()])?)
    }

    pub(crate) fn enqueue_prompt(
        &self,
        session: &SessionId,
        queue: &str,
        prompt: &mut crate::prompts::QueuedPrompt,
    ) -> Result<()> {
        // Older callers omit the wire id. Give those rows a private key so the
        // pickup can remove them atomically while their events still omit the id.
        let anonymous = prompt.id.is_none();
        let id = prompt
            .id
            .clone()
            .unwrap_or_else(crate::prompts::new_prompt_id);
        let tx = self.conn.unchecked_transaction()?;
        let inserted = tx.execute(
            "INSERT INTO queued_prompts (session, queue, pos, text, device, prompt_id, anonymous, app)
             SELECT ?1, ?2,
                (SELECT COALESCE(MAX(pos) + 1, 0) FROM queued_prompts WHERE session = ?1 AND queue = ?2),
                ?3, ?4, ?5, ?6, ?7
             FROM sessions WHERE id = ?1 AND shared",
            params![session.as_str(), queue, prompt.text, prompt.device.as_str(), id, anonymous, prompt.app],
        ).context(crate::prompts::SAVE_ERROR)?;
        ensure!(inserted == 1, "unknown session");
        if let Some((lead, member, revision)) = crate::daemon::brief_delivery_id(&id)
            && &member == session
        {
            Self::write_brief_sent(&tx, &lead, &member, revision)?;
            // Different routes can drain independently. A later goal keeps its
            // place in its own FIFO and supersedes older undelivered goals on other routes.
            let mut candidates = tx.prepare(
                "SELECT prompt_id FROM queued_prompts WHERE session = ?1 AND queue != ?2
                 AND batch IS NULL AND NOT app AND prompt_id GLOB 'goal-brief:*'",
            )?;
            let ids = candidates
                .query_map(params![session.as_str(), queue], |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for candidate in ids {
                if crate::daemon::brief_delivery_id(&candidate)
                    .is_some_and(|(l, m, rev)| l == lead && m == member && rev < revision)
                {
                    tx.execute(
                        "DELETE FROM queued_prompts WHERE session = ?1 AND prompt_id = ?2 AND batch IS NULL",
                        params![session.as_str(), candidate],
                    )?;
                }
            }
        }
        if prompt.app {
            tx.execute(
                "INSERT INTO app_prompts (session, id, device, queued_at_ms) VALUES (?1, ?2, ?3, ?4)",
                params![session.as_str(), id, prompt.device.as_str(), styr_core::event::now_ms()],
            ).context(crate::prompts::SAVE_ERROR)?;
        }
        tx.commit().context(crate::prompts::SAVE_ERROR)?;
        prompt.key = Some(id);
        Ok(())
    }

    pub(crate) fn move_prompt_queue(
        &self,
        session: &SessionId,
        from: &str,
        to: &str,
        prompts: Option<&[crate::prompts::QueuedPrompt]>,
    ) -> Result<()> {
        let ids = prompts
            .map(|prompts| {
                serde_json::to_string(
                    &prompts
                        .iter()
                        .filter_map(|p| p.key.as_deref())
                        .collect::<Vec<_>>(),
                )
            })
            .transpose()?;
        self.conn.execute(
            "WITH tail(pos) AS MATERIALIZED (
                 SELECT COALESCE(MAX(pos) + 1, 0) FROM queued_prompts WHERE session = ?1 AND queue = ?3
             )
             UPDATE queued_prompts SET queue = ?3, pos = pos + (SELECT pos FROM tail)
             WHERE session = ?1 AND queue = ?2 AND batch IS NULL
             AND (?4 IS NULL OR prompt_id IN (SELECT value FROM json_each(?4)))",
            params![session.as_str(), from, to, ids],
        )?;
        Ok(())
    }

    fn clear_prompt_queues(conn: &Connection, session: &SessionId) -> Result<()> {
        conn.execute(
            "DELETE FROM queued_prompts WHERE session = ?1",
            [session.as_str()],
        )?;
        Ok(())
    }

    pub(crate) fn clear_queued_prompts(&self, session: &SessionId) -> Result<()> {
        Self::clear_prompt_queues(&self.conn, session)
    }

    pub(crate) fn clear_cache_prompts(&self, session: &SessionId) -> Result<()> {
        self.conn.execute(
            "DELETE FROM queued_prompts WHERE session = ?1 AND queue = 'cache' AND batch IS NULL",
            [session.as_str()],
        )?;
        Ok(())
    }

    pub(crate) fn cancel_prompt(&mut self, session: &SessionId, id: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM queued_prompts WHERE session = ?1 AND prompt_id = ?2 AND NOT anonymous AND batch IS NULL",
            params![session.as_str(), id],
        )?;
        // A cancelled offer can still echo. Keep its attribution, with no Retry
        // action or scheduling hold for the cancelled request.
        tx.execute(
            "UPDATE queued_prompts SET review_after_ms = NULL
             WHERE session = ?1 AND prompt_id = ?2 AND NOT anonymous AND batch IS NOT NULL",
            params![session.as_str(), id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Whether a prompt with this id is saved and not yet picked up.
    pub(crate) fn has_queued_prompt(&self, session: &SessionId, id: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT 1 FROM queued_prompts WHERE session = ?1 AND prompt_id = ?2")?
            .exists(params![session.as_str(), id])?)
    }

    pub(crate) fn app_prompt_owner(
        &self,
        session: &SessionId,
        id: &str,
    ) -> Result<Option<(String, bool)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT device, recalled FROM app_prompts WHERE session = ?1 AND id = ?2",
                params![session.as_str(), id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// A replay of the recall returns the same result, without reviving the send.
    pub(crate) fn recall_prompt(
        &mut self,
        session: &SessionId,
        id: &str,
        device: &str,
    ) -> Result<RecallResult> {
        match self.app_prompt_owner(session, id)? {
            None => return Ok(RecallResult::Unavailable),
            Some((owner, _)) if owner != device => return Ok(RecallResult::WrongDevice),
            Some((_, true)) => return Ok(RecallResult::Recalled),
            Some((_, false)) => {}
        }
        let tx = self.conn.transaction()?;
        let removed = tx.execute(
            "DELETE FROM queued_prompts
             WHERE session = ?1 AND prompt_id = ?2 AND device = ?3 AND app AND batch IS NULL AND NOT retried",
            params![session.as_str(), id, device],
        )?;
        if removed == 0 {
            drop(tx);
            return Ok(
                if self.prompt_pending(session, id)? || self.prompt_delivered(session, id)? {
                    RecallResult::Handed
                } else {
                    RecallResult::Unavailable
                },
            );
        }
        tx.execute(
            "UPDATE app_prompts SET recalled = 1 WHERE session = ?1 AND id = ?2 AND device = ?3",
            params![session.as_str(), id, device],
        )?;
        tx.commit()?;
        Ok(RecallResult::Recalled)
    }

    pub(crate) fn app_prompt_status(
        &self,
        session: &SessionId,
        id: &str,
        device: &str,
    ) -> Result<styr_core::phone::PromptStatus> {
        use styr_core::phone::PromptStatus;
        Ok(self.conn.query_row(
            "SELECT a.queued_at_ms, q.batch IS NOT NULL, q.handed_at_ms, q.app AND NOT q.retried,
                    (SELECT COUNT(*) FROM queued_prompts p
                     WHERE p.session = q.session AND p.queue = q.queue AND p.batch IS NULL
                       AND (p.pos, p.rowid) <= (q.pos, q.rowid))
             FROM queued_prompts q LEFT JOIN app_prompts a ON (a.session, a.id) = (q.session, q.prompt_id)
             WHERE q.session = ?1 AND q.prompt_id = ?2 AND q.device = ?3 AND NOT q.anonymous
               AND ((q.app AND a.device = ?3 AND NOT a.recalled)
                 OR (NOT q.app AND a.id IS NULL AND q.batch IS NULL))",
            params![session.as_str(), id, device],
            |r| {
                let queued_at = r.get::<_, Option<i64>>(0)?;
                Ok(if r.get(1)? {
                    PromptStatus::Handed { at_ms: r.get::<_, Option<i64>>(2)?.or(queued_at).unwrap_or_default() }
                } else {
                    PromptStatus::Queued { position: r.get(4)?, at_ms: queued_at, recallable: r.get(3)? }
                })
            },
        ).optional()?.unwrap_or(PromptStatus::Gone))
    }

    /// Commit the whole batch before exposing any of its text to a recipient.
    pub(crate) fn mark_prompt_dispatch(
        &mut self,
        session: &SessionId,
        route: &str,
        prompt: &QueuedPrompt,
    ) -> Result<Option<String>> {
        self.mark_prompt_batch(session, route, prompt.members())
    }

    pub(crate) fn mark_prompt_batch(
        &mut self,
        session: &SessionId,
        route: &str,
        members: &[QueuedPrompt],
    ) -> Result<Option<String>> {
        if members.iter().all(|p| p.key.is_none()) {
            return Ok(None);
        }
        let batch = crate::launcher::random_hex();
        let at = styr_core::event::now_ms();
        let deadline = (route != "replacement")
            .then_some(at + crate::prompts::PICKUP_GRACE.as_millis() as i64);
        for key in members.iter().filter_map(|m| m.key.as_deref()) {
            ensure!(
                crate::daemon::lead_wait::wake_allowed(self, key)?,
                "the Lead's wait was called off"
            );
        }
        let tx = self.conn.transaction()?;
        for (index, member) in members.iter().enumerate() {
            let count = tx.execute(
                "UPDATE queued_prompts SET batch = ?3, route = ?4, batch_pos = ?5, review_after_ms = ?6, recovered = 0, handed_at_ms = ?7,
                 text = CASE WHEN ?4 = 'terminal' THEN ?8 ELSE text END
                 WHERE session = ?1 AND prompt_id = ?2 AND batch IS NULL",
                params![session.as_str(), member.key, batch, route, index as i64, deadline, at, member.text],
            )?;
            ensure!(count == 1, "prompt is no longer waiting");
        }
        tx.commit()?;
        Ok(Some(batch))
    }

    pub(crate) fn goal_still_waiting(&self, session: &SessionId, prompt: &QueuedPrompt) -> bool {
        prompt.key.as_deref().is_none_or(|key| {
            !(key.starts_with(crate::daemon::BRIEF_DELIVERY_PREFIX)
                || key.starts_with(crate::daemon::lead_wait::WAKE_PREFIX))
                || self.waiting_key(session, key).unwrap_or(true)
        })
    }

    pub(crate) fn waiting_key(&self, session: &SessionId, key: &str) -> Result<bool> {
        Ok(self.conn.prepare_cached(
            "SELECT 1 FROM queued_prompts WHERE session = ?1 AND prompt_id = ?2 AND batch IS NULL",
        )?.exists(params![session.as_str(), key])?
            && crate::daemon::lead_wait::wake_allowed(self, key)?)
    }

    /// Where a prompt still on its way is: `None` if it isn't queued (any more),
    /// else whether it was handed over, and is still expected to be picked up.
    pub(crate) fn prompt_on_its_way(
        &self,
        session: &SessionId,
        id: &str,
    ) -> Result<Option<(bool, bool)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT batch IS NOT NULL, COALESCE(review_after_ms > ?3, 0) FROM queued_prompts
                 WHERE session = ?1 AND prompt_id = ?2 AND NOT anonymous
                 ORDER BY batch IS NULL LIMIT 1",
                params![session.as_str(), id, styr_core::event::now_ms()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Whether `device` has a prompt for `session` that it hasn't taken yet.
    pub(crate) fn has_prompt_from(&self, session: &SessionId, device: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT 1 FROM queued_prompts WHERE session = ?1 AND device = ?2")?
            .exists(params![session.as_str(), device])?)
    }

    pub(crate) fn replacement_prompt_claims(&self) -> Result<Vec<(SessionId, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT session, batch FROM queued_prompts WHERE route = 'replacement'",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((SessionId::new(r.get::<_, String>(0)?), r.get(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn review_replacement_prompts(
        &self,
        session: &SessionId,
        batch: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE queued_prompts SET review_after_ms = ?3, review_only = 1
             WHERE session = ?1 AND batch = ?2 AND route = 'replacement'",
            params![session.as_str(), batch, styr_core::event::now_ms()],
        )?;
        Ok(())
    }

    /// Clear the marker only after a channel send has definitively failed.
    pub(crate) fn undo_prompt_dispatch(&self, session: &SessionId, batch: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE queued_prompts SET batch = NULL, route = NULL, batch_pos = NULL, review_after_ms = NULL, recovered = 0
             WHERE session = ?1 AND batch = ?2",
            params![session.as_str(), batch],
        )?;
        Ok(())
    }

    pub(crate) fn retry_prompt_dispatch(
        &self,
        session: &SessionId,
        batch: &str,
        queue: &str,
    ) -> Result<()> {
        self.conn.execute(
            "WITH tail(pos) AS MATERIALIZED (
                 SELECT COALESCE(MAX(pos) + 1, 0) FROM queued_prompts WHERE session = ?1 AND queue = ?3
             )
             UPDATE queued_prompts SET queue = ?3, pos = batch_pos + (SELECT pos FROM tail),
                 batch = NULL, route = NULL, batch_pos = NULL, review_after_ms = NULL, recovered = 0, review_only = 0, retried = 1
             WHERE session = ?1 AND batch = ?2",
            params![session.as_str(), batch, queue],
        )?;
        Ok(())
    }

    /// A pickup confirms every member, including guidance later rendered as notices.
    pub(crate) fn finish_prompt_dispatch(
        &mut self,
        session: &SessionId,
        batch: &str,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO prompt_receipts(session, id)
             SELECT session, prompt_id FROM queued_prompts WHERE session = ?1 AND batch = ?2 AND NOT anonymous",
            params![session.as_str(), batch],
        )?;
        tx.execute(
            "DELETE FROM queued_prompts WHERE session = ?1 AND batch = ?2",
            params![session.as_str(), batch],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn dismiss_prompt_dispatch(&self, session: &SessionId, batch: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM queued_prompts WHERE session = ?1 AND batch = ?2",
            params![session.as_str(), batch],
        )?;
        Ok(())
    }

    pub(crate) fn active_prompt_dispatch(&self, session: &SessionId) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT 1 FROM queued_prompts WHERE session = ?1 AND review_after_ms > ?2",
            )?
            .exists(params![session.as_str(), styr_core::event::now_ms()])?)
    }

    pub(crate) fn waiting_or_active_prompt(&self, session: &SessionId) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT 1 FROM queued_prompts WHERE session = ?1
             AND ((batch IS NULL AND queue != 'cache') OR review_after_ms > ?2)",
            )?
            .exists(params![session.as_str(), styr_core::event::now_ms()])?)
    }

    /// A prompt for `session` that its agent hasn't taken up: queued, held for the
    /// owner's fresh-start choice, or handed over moments ago.
    pub(crate) fn has_untaken_prompt(&self, session: &SessionId) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT 1 FROM queued_prompts WHERE session = ?1
             AND (batch IS NULL OR review_after_ms > ?2)",
            )?
            .exists(params![session.as_str(), styr_core::event::now_ms()])?)
    }

    pub(crate) fn prompt_dispatches(&self, session: &SessionId) -> Result<Vec<PromptDispatch>> {
        let mut st = self.conn.prepare_cached(
            "SELECT batch, route, review_after_ms, recovered, review_only, text, device, prompt_id, anonymous, app
             FROM queued_prompts WHERE session = ?1 AND batch IS NOT NULL
             ORDER BY MIN(rowid) OVER (PARTITION BY batch), batch_pos",
        )?;
        let rows = st.query_map([session.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, bool>(3)?,
                row.get::<_, bool>(4)?,
                Self::decode_queued_prompt(row, 5)?,
            ))
        })?;
        let mut batches: Vec<PromptDispatch> = vec![];
        for row in rows {
            let (batch, route, review_after_ms, recovered, review_only, prompt) = row?;
            if let Some(last) = batches.last_mut().filter(|last| last.batch == batch) {
                last.prompt.parts.push(prompt);
            } else {
                let mut group = QueuedPrompt::new("", prompt.device.clone(), None);
                group.parts.push(prompt);
                batches.push(PromptDispatch {
                    batch,
                    route,
                    review_after_ms,
                    recovered,
                    review_only,
                    prompt: group,
                });
            }
        }
        for offer in &mut batches {
            offer.prompt = QueuedPrompt::combine(std::mem::take(&mut offer.prompt.parts));
        }
        Ok(batches)
    }

    pub(crate) fn prompt_pending(&self, session: &SessionId, id: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT 1 FROM queued_prompts WHERE session = ?1 AND prompt_id = ?2 AND NOT anonymous")?
            .exists(params![session.as_str(), id])?)
    }

    pub(crate) fn prompt_delivered(&self, session: &SessionId, id: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT 1 FROM events WHERE session_id = ?1 AND kind = 'user_message'
             AND (CASE WHEN json_valid(body) THEN json_extract(body, '$.prompt_id') END) = ?2
                 UNION ALL SELECT 1 FROM prompt_receipts WHERE session = ?1 AND id = ?2",
            )?
            .exists(params![session.as_str(), id])?)
    }

    /// Rebuild waiting queues after removing snapshots of work already recorded.
    /// A possibly dispatched copy takes precedence over a waiting copy.
    pub(crate) fn reconcile_prompt_queues(&self) -> Result<()> {
        self.conn.execute_batch(
            "UPDATE queued_prompts SET prompt_id = 'styr:' || lower(hex(randomblob(16))), anonymous = 1 WHERE prompt_id IS NULL;
             DELETE FROM queued_prompts WHERE rowid IN (
                 SELECT rowid FROM (
                     SELECT rowid, row_number() OVER (PARTITION BY session, prompt_id ORDER BY batch IS NULL, queue, pos, rowid) AS copy
                     FROM queued_prompts
                 ) WHERE copy > 1
             );
             DELETE FROM queued_prompts AS q WHERE batch IS NULL AND NOT anonymous AND (
                 EXISTS (SELECT 1 FROM prompt_receipts WHERE session = q.session AND id = q.prompt_id)
                 OR EXISTS (
                     SELECT 1 FROM events WHERE session_id = q.session AND kind = 'user_message'
                     AND (CASE WHEN json_valid(body) THEN json_extract(body, '$.prompt_id') END) = q.prompt_id
                 )
             );
             UPDATE queued_prompts SET recovered = 1 WHERE batch IS NOT NULL;",
        )?;
        let prefix = crate::daemon::notes::HANDOFF_PROMPT_PREFIX;
        self.conn.execute(
            "DELETE FROM queued_prompts WHERE batch IS NULL AND NOT anonymous AND device = 'cli'
             AND substr(text, 1, length(?1)) = ?1",
            [prefix],
        )?;
        self.conn.execute(
            "UPDATE queued_prompts SET review_after_ms = NULL WHERE batch IS NOT NULL AND NOT anonymous
             AND device = 'cli' AND substr(text, 1, length(?1)) = ?1",
            [prefix],
        )?;
        Ok(())
    }

    fn decode_queued_prompt(
        row: &rusqlite::Row<'_>,
        start: usize,
    ) -> rusqlite::Result<QueuedPrompt> {
        let key: Option<String> = row.get(start + 2)?;
        let anonymous: bool = row.get(start + 3)?;
        Ok(QueuedPrompt {
            text: row.get(start)?,
            device: row.get::<_, String>(start + 1)?.as_str().into(),
            id: if anonymous { None } else { key.clone() },
            app: row.get(start + 4)?,
            key,
            session_since: None,
            parts: vec![],
        })
    }

    pub(crate) fn waiting_app_prompt(
        &self,
        session: &SessionId,
        id: &str,
        device: &str,
    ) -> Result<Option<QueuedPrompt>> {
        Ok(self
            .conn
            .query_row(
                "SELECT text, device, prompt_id, anonymous, app FROM queued_prompts
             WHERE session = ?1 AND prompt_id = ?2 AND device = ?3 AND app AND batch IS NULL",
                params![session.as_str(), id, device],
                |row| Self::decode_queued_prompt(row, 0),
            )
            .optional()?)
    }

    /// Every queue of work still waiting for its first offer, in order.
    pub fn queued_prompts(&self) -> Result<Vec<(SessionId, String, QueuedPrompt)>> {
        let mut st = self.conn.prepare(
            "SELECT session, queue, text, device, prompt_id, anonymous, app FROM queued_prompts
             WHERE batch IS NULL ORDER BY session, queue, pos, rowid",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                SessionId::from(r.get::<_, String>(0)?.as_str()),
                r.get(1)?,
                Self::decode_queued_prompt(r, 2)?,
            ))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Which notifications a device wants.
    pub fn set_notify(&mut self, id: &str, on: bool, finished: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE devices SET notify = ?2, notify_finished = ?3 WHERE id = ?1",
            params![id, on, finished],
        )?;
        Ok(())
    }

    pub fn set_notify_checks(&mut self, id: &str, checks: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE devices SET notify_checks = ?2 WHERE id = ?1",
            params![id, checks],
        )?;
        Ok(())
    }

    pub fn set_reminder_minutes(&mut self, id: &str, minutes: u32) -> Result<()> {
        self.conn.execute(
            "UPDATE devices SET reminder_minutes = ?2 WHERE id = ?1",
            params![id, minutes],
        )?;
        Ok(())
    }

    /// Set (or clear) a device's Live Activity token; `start` is the push-to-start token.
    pub fn set_activity_token(&mut self, id: &str, start: bool, token: Option<&str>) -> Result<()> {
        let sql = if start {
            "UPDATE devices SET start_token = ?2 WHERE id = ?1"
        } else {
            "UPDATE devices SET activity_token = ?2 WHERE id = ?1"
        };
        self.conn.execute(sql, params![id, token])?;
        Ok(())
    }

    /// Returns whether a device was revoked.
    pub fn revoke_device(&mut self, id: &str) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let revoked = tx.execute(
            "UPDATE devices SET revoked = 1 WHERE id = ?1 AND revoked = 0",
            [id],
        )? > 0;
        if revoked {
            tx.execute("DELETE FROM changes_reviews WHERE device_id = ?1", [id])?;
        }
        tx.commit()?;
        Ok(revoked)
    }
}

impl Store {
    pub fn insert_audit(&self, entry: &AuditEntry) -> Result<()> {
        Self::write_audit(&self.conn, entry)
    }

    pub(crate) fn finish_closed_menu_answer(
        &mut self,
        key: &str,
        audit: Option<&AuditEntry>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        if let Some(audit) = audit {
            Self::write_audit(&tx, audit)?;
        }
        tx.execute("DELETE FROM meta WHERE key = ?1", [key])?;
        tx.commit()?;
        Ok(())
    }

    fn write_audit(conn: &Connection, entry: &AuditEntry) -> Result<()> {
        conn.execute(
            "INSERT INTO audit_log (at_ms, kind, device_id, person_id, session, detail, covering_for)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                entry.at_ms,
                enum_str(&entry.kind),
                entry.device_id,
                entry.person_id,
                entry.session,
                styr_core::audit::cap_detail(&entry.detail).as_ref(),
                entry.covering_for,
            ],
        )?;
        Ok(())
    }

    pub fn audit_entries(
        &self,
        since_ms: i64,
        limit: usize,
        person: Option<&str>,
    ) -> Result<Vec<AuditEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT at_ms, kind, device_id, person_id, session, detail, covering_for
             FROM audit_log WHERE at_ms >= ?1 AND (?2 IS NULL OR person_id = ?2)
             ORDER BY at_ms DESC, id DESC LIMIT ?3",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut rows = stmt.query(params![since_ms, person, limit])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            entries.push(AuditEntry {
                at_ms: row.get(0)?,
                kind: serde_json::from_value(serde_json::Value::String(row.get(1)?))?,
                device_id: row.get(2)?,
                person_id: row.get(3)?,
                session: row.get(4)?,
                detail: row.get(5)?,
                covering_for: row.get(6)?,
            });
        }
        Ok(entries)
    }

    pub fn prune_audit(&self, older_than_ms: i64) -> Result<usize> {
        Ok(self
            .conn
            .execute("DELETE FROM audit_log WHERE at_ms < ?1", [older_than_ms])?)
    }
}

const TEAM_MODE_META_KEY: &str = "team_mode";

impl Store {
    fn row_to_person(r: &rusqlite::Row<'_>) -> rusqlite::Result<Person> {
        let role_str: String = r.get(2)?;
        let role = role_str.parse::<Role>().map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
            )
        })?;
        Ok(Person {
            id: r.get(0)?,
            name: r.get(1)?,
            role,
        })
    }

    pub fn add_person(
        &mut self,
        id: &str,
        name: &str,
        role: Role,
        created_ms: TimestampMs,
    ) -> Result<Person> {
        self.conn.execute(
            "INSERT INTO people (id, name, role, created_ms, removed) VALUES (?1, ?2, ?3, ?4, 0)",
            params![id, name, role.as_str(), created_ms],
        )?;
        Ok(Person {
            id: id.to_owned(),
            name: name.to_owned(),
            role,
        })
    }

    pub fn person(&self, id: &str) -> Result<Option<Person>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, name, role FROM people WHERE id = ?1 AND removed = 0",
                [id],
                Self::row_to_person,
            )
            .optional()?)
    }

    pub fn people(&self) -> Result<Vec<Person>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, role FROM people WHERE removed = 0 ORDER BY created_ms, id",
        )?;
        let rows = stmt.query_map([], Self::row_to_person)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn remove_person(&mut self, id: &str) -> Result<bool> {
        let tx = self.conn.savepoint()?;
        let changed = tx.execute(
            "UPDATE people SET removed = 1 WHERE id = ?1 AND removed = 0",
            [id],
        )? > 0;
        if changed {
            tx.execute(
                "UPDATE devices SET person_id = NULL WHERE person_id = ?1",
                [id],
            )?;
            // Release their Inbox claims so teammates can pick the items up.
            tx.execute("DELETE FROM inbox_claims WHERE claimed_by = ?1", [id])?;
            tx.execute(
                "DELETE FROM claim_coverage WHERE claimer_id = ?1 OR cover_id = ?1",
                [id],
            )?;
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn set_person_role(&mut self, id: &str, role: Role) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE people SET role = ?2 WHERE id = ?1 AND removed = 0",
            params![id, role.as_str()],
        )? > 0)
    }

    pub fn link_device_to_person(
        &mut self,
        device_id: &str,
        person_id: Option<&str>,
    ) -> Result<bool> {
        if let Some(pid) = person_id
            && self.person(pid)?.is_none()
        {
            bail!("no person '{pid}'");
        }
        Ok(self.conn.execute(
            "UPDATE devices SET person_id = ?2 WHERE id = ?1",
            params![device_id, person_id],
        )? > 0)
    }

    pub fn person_for_device(&self, device_id: &str) -> Result<Option<Person>> {
        Ok(self.active_phone_person(device_id)?.flatten())
    }

    /// The outer option indicates an active device, the inner an active linked person.
    /// An app's device id (`app:<token id>`) answers for its token the same way.
    pub(crate) fn active_phone_person(&self, device_id: &str) -> Result<Option<Option<Person>>> {
        if let Some(app) = device_id.strip_prefix(crate::daemon::apps::APP_DEVICE_PREFIX) {
            return self.active_app_person(app);
        }
        Ok(self
            .conn
            .query_row(
                "SELECT p.id, p.name, p.role
                 FROM devices d
                 LEFT JOIN people p ON p.id = d.person_id AND p.removed = 0
                 WHERE d.id = ?1 AND d.revoked = 0",
                [device_id],
                |row| {
                    if row.get::<_, Option<String>>(0)?.is_some() {
                        Self::row_to_person(row).map(Some)
                    } else {
                        Ok(None)
                    }
                },
            )
            .optional()?)
    }

    /// Non-revoked devices linked to `person_id`, as `(id, name)` pairs.
    pub fn devices_for_person(&self, person_id: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name FROM devices WHERE person_id = ?1 AND revoked = 0 ORDER BY created_ms, id",
        )?;
        let rows = stmt.query_map([person_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn has_owner(&self) -> Result<bool> {
        Ok(self
            .conn
            .prepare("SELECT 1 FROM people WHERE role = 'owner' AND removed = 0 LIMIT 1")?
            .exists([])?)
    }

    pub fn team_mode(&self) -> Result<Mode> {
        match self.meta(TEAM_MODE_META_KEY)?.as_deref() {
            None | Some("personal") => Ok(Mode::Personal),
            Some("team") => Ok(Mode::Team),
            Some(other) => bail!("invalid team_mode value in store: {other:?}"),
        }
    }

    pub fn set_team_mode(&mut self, mode: Mode) -> Result<()> {
        self.set_meta(TEAM_MODE_META_KEY, mode.as_str())
    }

    pub fn set_session_started_by(
        &mut self,
        session: &SessionId,
        person_id: Option<&str>,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE sessions SET started_by = ?2 WHERE id = ?1",
            params![session.as_str(), person_id],
        )? > 0)
    }

    /// The session's own folder and, if different, the folder its agent is in now.
    pub fn session_folders(&self, session: &SessionId) -> Result<Vec<PathBuf>> {
        let row: Option<(Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT cwd, current_cwd FROM sessions WHERE id = ?1",
                [session.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let mut folders: Vec<PathBuf> = Vec::new();
        for folder in row.into_iter().flat_map(|(a, b)| [a, b]).flatten() {
            let folder = PathBuf::from(folder);
            if !folders.contains(&folder) {
                folders.push(folder);
            }
        }
        if let Some(branch) = self.session_branch(session)? {
            let repo = PathBuf::from(branch.info.repo);
            if !folders.contains(&repo) {
                folders.push(repo);
            }
        }
        Ok(folders)
    }

    pub fn session_started_by(&self, session: &SessionId) -> Result<Option<String>> {
        let row: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT started_by FROM sessions WHERE id = ?1",
                [session.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(row.flatten())
    }
}

#[path = "team_store.rs"]
mod team_store;

#[path = "workspace_store.rs"]
pub(crate) mod workspace_store;

#[path = "results_store.rs"]
pub(crate) mod results_store;

#[path = "checks_store.rs"]
pub(crate) mod checks_store;

#[path = "night_store.rs"]
pub(crate) mod night_store;

#[path = "night_explore_store.rs"]
pub(crate) mod night_explore_store;

#[path = "claim_store.rs"]
pub(crate) mod claim_store;

#[path = "learn_store.rs"]
pub(crate) mod learn_store;
#[path = "project_store.rs"]
mod project_store;

#[path = "notes_store.rs"]
pub(crate) mod notes_store;

#[path = "done_store.rs"]
pub(crate) mod done_store;

#[path = "sail_store.rs"]
pub(crate) mod sail_store;

#[path = "work_store.rs"]
pub(crate) mod work_store;

#[path = "goal_permit_store.rs"]
pub(crate) mod goal_permit_store;

#[path = "branch_store.rs"]
mod branch_store;

#[path = "size_store.rs"]
pub(crate) mod size_store;
#[path = "task_token_store.rs"]
mod task_token_store;
#[path = "app_store.rs"]
pub(crate) mod app_store;
#[path = "usage_store.rs"]
mod usage_store;
#[path = "roundup_store.rs"]
pub(crate) mod roundup_store;

#[path = "forms_store.rs"]
pub(crate) mod forms_store;

#[path = "jobs_store.rs"]
pub(crate) mod jobs_store;

#[path = "ship_store.rs"]
mod ship_store;

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::event::TurnEndReason;

    #[test]
    fn next_step_claims_are_stored_and_survive_a_reopen() {
        let store = Store::open_in_memory().unwrap();
        let session = SessionId::from("s");
        assert!(store.claim_next_step(&session, 7).unwrap());
        assert!(!store.claim_next_step(&session, 7).unwrap());
        // "Restart": the same database opened again keeps the claim.
        let store = Store::init(store.conn).unwrap();
        assert!(!store.claim_next_step(&session, 7).unwrap());
        store.release_next_step(&session, 7).unwrap();
        assert!(store.claim_next_step(&session, 7).unwrap());
        assert!(!store.has_queued_prompts(&session).unwrap());
    }

    #[test]
    fn push_platform_migrates_existing_registrations_and_guards_against_stale_rejection() {
        use styr_core::phone::PushPlatform;

        let mut store = Store::open_in_memory().unwrap();
        store.insert_device("phone", "Phone", &[], 0).unwrap();
        store
            .conn
            .execute_batch(
                "ALTER TABLE devices DROP COLUMN push_platform;
             UPDATE devices SET push_token = 'old', push_env = 'sandbox';
             PRAGMA user_version = 15;",
            )
            .unwrap();
        let mut store = Store::init(store.conn).unwrap();
        let old = store.device("phone").unwrap().unwrap();
        assert_eq!(old.push_platform, PushPlatform::Apns);
        assert_eq!(old.push_token.as_deref(), Some("old"));

        store
            .set_push_token("phone", "FCM:MixedCase", "production", PushPlatform::Fcm)
            .unwrap();
        store.forget_push_token(&old).unwrap();
        let new = store.device("phone").unwrap().unwrap();
        assert_eq!(new.push_platform, PushPlatform::Fcm);
        assert_eq!(new.push_token.as_deref(), Some("FCM:MixedCase"));
        store.forget_push_token(&new).unwrap();
        assert!(store.device("phone").unwrap().unwrap().push_token.is_none());
    }

    #[test]
    fn audit_filters_orders_limits_and_prunes() {
        use crate::daemon::audit::AuditKind;

        let store = Store::open_in_memory().unwrap();
        let mut old = AuditEntry::new(AuditKind::StartSession, "opened").device("phone");
        old.at_ms = 9;
        let mut first = AuditEntry::new(AuditKind::Prompt, "sent")
            .person("ada")
            .device("phone")
            .session("session-123");
        first.at_ms = 10;
        let mut second = AuditEntry::new(AuditKind::Denied, "denied").person("ada");
        second.at_ms = 10;
        for entry in [&old, &first, &second] {
            store.insert_audit(entry).unwrap();
        }
        assert_eq!(
            store.audit_entries(0, 3, None).unwrap(),
            vec![second.clone(), first.clone(), old]
        );
        assert_eq!(
            store.audit_entries(10, 1, None).unwrap(),
            vec![second.clone()]
        );
        assert_eq!(
            store.audit_entries(0, usize::MAX, Some("ada")).unwrap(),
            vec![second, first]
        );
        assert!(store.audit_entries(0, 3, Some("phone")).unwrap().is_empty());
        assert!(store.audit_entries(0, 0, None).unwrap().is_empty());
        assert_eq!(store.prune_audit(10).unwrap(), 1);
        assert_eq!(store.audit_entries(0, 3, None).unwrap().len(), 2);
    }

    #[test]
    fn audit_caps_details_from_builders_and_direct_fields() {
        use crate::daemon::audit::AuditKind;

        let store = Store::open_in_memory().unwrap();
        let long = "界".repeat(501);
        let capped = format!("{}…", "界".repeat(499));
        let mut entry = AuditEntry::new(AuditKind::Answer, &long);
        assert_eq!(entry.detail, capped);
        entry.detail = long;
        store.insert_audit(&entry).unwrap();
        assert_eq!(store.audit_entries(0, 1, None).unwrap()[0].detail, capped);
    }

    fn upd(native: &str) -> SessionUpdate {
        SessionUpdate {
            native: Some(NativeSessionRef::new(AgentKind::Claude, native)),
            cwd: Some("/repo".into()),
            ..Default::default()
        }
    }

    #[test]
    fn a_phone_keeps_its_notification_settings() {
        let mut s = Store::open_in_memory().unwrap();
        s.insert_device("d", "Phone", b"h", 1).unwrap();
        let d = s.device("d").unwrap().unwrap();
        assert!(
            d.notify && d.notify_finished,
            "everything, until the phone says otherwise"
        );
        s.set_notify("d", true, false).unwrap();
        let d = s.device("d").unwrap().unwrap();
        assert!(d.notify && !d.notify_finished);
    }

    #[test]
    fn a_stop_finds_only_the_unended_shell_of_its_own_session() {
        let mut s = Store::open_in_memory().unwrap();
        let (a, _) = s.upsert_session(&upd("x"), 1).unwrap();
        let (b, _) = s.upsert_session(&upd("y"), 1).unwrap();
        let started = |call: &str| EventKind::TaskStarted {
            call: ToolCallId(call.into()),
            shell: "bs9".into(),
        };
        s.append(&a.id, EventSource::Hook, started("c1"), 10).unwrap();
        s.append(&b.id, EventSource::Hook, started("other"), 10).unwrap();
        assert_eq!(
            s.unended_task_for_shell(&a.id, "bs9").unwrap(),
            Some(ToolCallId("c1".into()))
        );
        assert_eq!(s.unended_task_for_shell(&a.id, "nope").unwrap(), None);
        s.append(
            &a.id,
            EventSource::Hook,
            EventKind::TaskEnded {
                call: ToolCallId("c1".into()),
                status: "completed".into(),
                summary: None,
            },
            11,
        )
        .unwrap();
        assert_eq!(s.unended_task_for_shell(&a.id, "bs9").unwrap(), None);
    }

    #[test]
    fn upsert_is_idempotent_and_merges_fields() {
        let mut s = Store::open_in_memory().unwrap();
        let (a, created) = s.upsert_session(&upd("x"), 1).unwrap();
        assert!(created);
        let mut u = SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, "x"));
        u.model = Some("m".into());
        let (b, created) = s.upsert_session(&u, 2).unwrap();
        assert!(!created);
        assert_eq!(a.id, b.id);
        assert_eq!(
            b.cwd.as_deref(),
            Some(Path::new("/repo")),
            "None must not clear a stored field"
        );
        assert_eq!(b.model.as_deref(), Some("m"));
        // Same native id under another agent is a different session.
        let (c, _) = s
            .upsert_session(
                &SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Codex, "x")),
                3,
            )
            .unwrap();
        assert_ne!(a.id, c.id);
    }

    /// An agent's shell going into a subfolder (`cd ios`) doesn't rename the session.
    #[test]
    fn a_cd_into_a_subfolder_keeps_the_folder() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_session(&upd("x"), 1).unwrap();
        let mut u = upd("x");
        u.cwd = Some("/repo/ios".into());
        let (r, _) = s.upsert_session(&u, 2).unwrap();
        assert_eq!(r.cwd.as_deref(), Some(Path::new("/repo")));
        u.cwd = Some("/repo-two".into());
        let (r, _) = s.upsert_session(&u, 3).unwrap();
        assert_eq!(
            r.cwd.as_deref(),
            Some(Path::new("/repo-two")),
            "not a subfolder"
        );
    }

    #[test]
    fn an_undecodable_row_is_skipped() {
        let mut s = Store::open_in_memory().unwrap();
        let (rec, _) = s.upsert_session(&upd("x"), 1).unwrap();
        for i in 0..4 {
            s.append(
                &rec.id,
                EventSource::Hook,
                EventKind::SessionEnded { reason: None },
                10 + i,
            )
            .unwrap();
        }
        s.conn
            .execute(
                "UPDATE events SET body = '{\"type\":\"from_the_future\"}' WHERE seq = 2",
                [],
            )
            .unwrap();
        assert_eq!(s.event_kinds(&rec.id).unwrap().len(), 3);
        // A page that lost a row to skipping still fills up from later rows.
        let evs = s.events_since(&rec.id, 0, 2).unwrap();
        assert_eq!(evs.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 3]);
        let evs = s.events_since(&rec.id, 3, 10).unwrap();
        assert_eq!(evs.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![4]);
    }

    #[test]
    fn prompt_recall_receipt_migrates_existing_column_and_keeps_old_events() {
        use styr_core::event::Origin;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.sqlite");
        let mut store = Store::open(&db).unwrap();
        let (session, _) = store.upsert_session(&upd("read-receipt"), 1).unwrap();
        for id in ["old", "marked"] {
            store
                .append(
                    &session.id,
                    EventSource::Hook,
                    EventKind::UserMessage {
                        text: id.into(),
                        origin: Origin::Remote("phone".into()),
                        prompt_id: Some(id.into()),
                    },
                    2,
                )
                .unwrap();
        }
        store
            .conn
            .execute_batch(
                "ALTER TABLE events ADD COLUMN app_prompt_read INTEGER NOT NULL DEFAULT 0;
             UPDATE events SET app_prompt_read = 1 WHERE seq = 2;",
            )
            .unwrap();
        drop(store);

        for _ in 0..2 {
            let store = Store::open(&db).unwrap();
            let expected = [false, true];
            assert_eq!(
                store
                    .events_since(&session.id, 0, 10)
                    .unwrap()
                    .iter()
                    .map(|event| event.app_prompt_read)
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(
                store
                    .events_between(&session.id, 1, 2)
                    .unwrap()
                    .iter()
                    .map(|event| event.app_prompt_read)
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn append_assigns_sequential_seqs_and_reads_back() {
        let mut s = Store::open_in_memory().unwrap();
        let (rec, _) = s.upsert_session(&upd("x"), 1).unwrap();
        for i in 0..3 {
            let e = s
                .append(
                    &rec.id,
                    EventSource::Hook,
                    EventKind::TurnEnded {
                        turn: None,
                        reason: TurnEndReason::EndTurn,
                        last_message: Some(i.to_string()),
                    },
                    10 + i,
                )
                .unwrap();
            assert_eq!(e.seq, i as u64 + 1);
        }
        let evs = s.events_since(&rec.id, 1, 10).unwrap();
        assert_eq!(evs.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 3]);
        assert_eq!(s.session(&rec.id).unwrap().unwrap().last_seq, 3);
        assert!(
            s.append(
                &SessionId::from("nope"),
                EventSource::Hook,
                EventKind::SessionEnded { reason: None },
                1
            )
            .is_err()
        );
    }

    #[test]
    fn spoke_ms_moves_only_when_the_agent_answers_or_asks() {
        let mut s = Store::open_in_memory().unwrap();
        let (rec, _) = s.upsert_session(&upd("x"), 1).unwrap();
        let spoke = |s: &Store| s.session(&rec.id).unwrap().unwrap().spoke_ms;
        assert_eq!(spoke(&s), None);
        s.append(
            &rec.id,
            EventSource::Hook,
            EventKind::TurnStarted { turn: None },
            5,
        )
        .unwrap();
        assert_eq!(spoke(&s), None);
        let ended = EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: None,
        };
        s.append(&rec.id, EventSource::Hook, ended, 9).unwrap();
        assert_eq!(spoke(&s), Some(9));
        s.append(
            &rec.id,
            EventSource::Hook,
            EventKind::TurnStarted { turn: None },
            12,
        )
        .unwrap();
        assert_eq!(spoke(&s), Some(9));
    }

    #[test]
    fn a_terminal_copy_of_a_sent_prompt_keeps_its_sender() {
        use styr_core::event::Origin;
        let mut s = Store::open_in_memory().unwrap();
        let (rec, _) = s.upsert_session(&upd("helper"), 1).unwrap();
        let say = |s: &mut Store, text: &str, origin: Origin, at| {
            s.append(
                &rec.id,
                EventSource::Hook,
                EventKind::UserMessage {
                    text: text.into(),
                    origin,
                    prompt_id: None,
                },
                at,
            )
            .unwrap();
        };
        let asked = "Message from Claude, sent through Styrman:\n\nreview this";
        say(&mut s, asked, Origin::Remote("agent:lead".into()), 2);
        say(&mut s, asked, Origin::Terminal, 3);
        assert_eq!(
            s.last_prompt_device(&rec.id).unwrap().as_deref(),
            Some("agent:lead")
        );
        say(&mut s, "my own", Origin::Terminal, 4);
        assert_eq!(s.last_prompt_device(&rec.id).unwrap(), None);
    }

    #[test]
    fn people_roles_device_links_mode_and_session_owner() {
        let mut s = Store::open_in_memory().unwrap();
        assert_eq!(s.team_mode().unwrap(), Mode::Personal);
        assert!(!s.has_owner().unwrap());

        let alice = s.add_person("p1", "Alice", Role::Owner, 100).unwrap();
        let bob = s.add_person("p2", "Bob", Role::Member, 200).unwrap();
        assert!(s.has_owner().unwrap());
        assert_eq!(s.people().unwrap(), vec![alice.clone(), bob.clone()]);

        assert!(s.set_person_role("p2", Role::Approver).unwrap());
        assert_eq!(s.person("p2").unwrap().unwrap().role, Role::Approver);
        assert!(!s.set_person_role("missing", Role::Viewer).unwrap());

        s.insert_device("dev1", "Alice iPhone", b"h1", 100).unwrap();
        s.insert_device("dev2", "Bob iPhone", b"h2", 200).unwrap();
        assert_eq!(s.person_for_device("dev1").unwrap(), None);

        assert!(s.link_device_to_person("dev1", Some("p1")).unwrap());
        assert_eq!(s.person_for_device("dev1").unwrap(), Some(alice.clone()));
        assert_eq!(
            s.devices_for_person("p1").unwrap(),
            vec![("dev1".into(), "Alice iPhone".into())]
        );
        assert!(s.link_device_to_person("dev1", Some("missing")).is_err());

        // Revoking a device hides its person lookup.
        s.revoke_device("dev1").unwrap();
        assert_eq!(s.person_for_device("dev1").unwrap(), None);

        // Removing a person hides them and unlinks their devices.
        assert!(s.link_device_to_person("dev2", Some("p2")).unwrap());
        assert!(s.remove_person("p2").unwrap());
        assert!(!s.remove_person("p2").unwrap());
        assert_eq!(s.person("p2").unwrap(), None);
        assert_eq!(s.person_for_device("dev2").unwrap(), None);
        assert_eq!(s.people().unwrap(), vec![alice]);

        // Team mode persists in meta.
        s.set_team_mode(Mode::Team).unwrap();
        assert_eq!(s.team_mode().unwrap(), Mode::Team);
        s.set_team_mode(Mode::Personal).unwrap();
        assert_eq!(s.team_mode().unwrap(), Mode::Personal);

        // Session started_by round-trips.
        let (rec, _) = s.upsert_session(&upd("sess1"), 10).unwrap();
        assert_eq!(s.session_started_by(&rec.id).unwrap(), None);
        assert!(s.set_session_started_by(&rec.id, Some("p1")).unwrap());
        assert_eq!(
            s.session_started_by(&rec.id).unwrap().as_deref(),
            Some("p1")
        );
        assert!(s.set_session_started_by(&rec.id, None).unwrap());
        assert_eq!(s.session_started_by(&rec.id).unwrap(), None);
    }

    #[test]
    fn team_mode_parsing_rejects_invalid_values() {
        let mut s = Store::open_in_memory().unwrap();
        assert_eq!(s.team_mode().unwrap(), Mode::Personal);

        s.set_meta("team_mode", "personal").unwrap();
        assert_eq!(s.team_mode().unwrap(), Mode::Personal);

        s.set_meta("team_mode", "team").unwrap();
        assert_eq!(s.team_mode().unwrap(), Mode::Team);

        for bad in ["", "TEAM", "Personal", "bogus", "on"] {
            s.set_meta("team_mode", bad).unwrap();
            assert!(s.team_mode().is_err(), "expected error for {bad:?}");
        }
    }
}
