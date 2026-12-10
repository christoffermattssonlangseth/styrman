use super::Store;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use styr_core::forms::{Form, FormRef, FormRun, FormSubmission};
use styr_core::ids::SessionId;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS form_files (
    repo TEXT NOT NULL,
    slug TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    source TEXT NOT NULL,
    roots TEXT NOT NULL,
    accepted_by TEXT NOT NULL,
    accepted_ms INTEGER NOT NULL,
    PRIMARY KEY (repo, slug)
);
CREATE TABLE IF NOT EXISTS form_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session TEXT UNIQUE NOT NULL,
    repo TEXT NOT NULL,
    slug TEXT NOT NULL,
    title TEXT NOT NULL,
    data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS form_runs_form ON form_runs (repo, slug, id);
";

pub(crate) struct AcceptedForm {
    pub sha256: String,
    pub source: String,
    pub roots: String,
}

impl Store {
    pub(crate) fn form_repos(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT DISTINCT repo FROM form_files")?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn accepted_form(&self, form: &FormRef) -> Result<Option<AcceptedForm>> {
        Ok(self
            .conn
            .query_row(
                "SELECT sha256, source, roots FROM form_files WHERE repo = ?1 AND slug = ?2",
                params![form.repo, form.slug],
                |r| {
                    Ok(AcceptedForm {
                        sha256: r.get(0)?,
                        source: r.get(1)?,
                        roots: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn accept_form(
        &self,
        form: &Form,
        source: &str,
        roots: &str,
        by: &str,
        now: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO form_files (repo, slug, sha256, source, roots, accepted_by, accepted_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (repo, slug) DO UPDATE SET sha256 = excluded.sha256,
             source = excluded.source, roots = excluded.roots, accepted_by = excluded.accepted_by,
             accepted_ms = excluded.accepted_ms",
            params![
                form.reference.repo,
                form.reference.slug,
                form.reference.sha256,
                source,
                roots,
                by,
                now
            ],
        )?;
        Ok(())
    }

    pub(crate) fn insert_form_run(&self, session: &SessionId, run: &FormSubmission) -> Result<()> {
        self.conn.execute(
            "INSERT INTO form_runs (session, repo, slug, title, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session.as_str(),
                run.form.repo,
                run.form.slug,
                run.title,
                serde_json::to_string(run)?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn delete_form_run(&self, session: &SessionId) -> Result<()> {
        self.conn.execute(
            "DELETE FROM form_runs WHERE session = ?1",
            [session.as_str()],
        )?;
        Ok(())
    }

    pub(crate) fn session_form_title(&self, session: &SessionId) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT title FROM form_runs WHERE session = ?1",
                [session.as_str()],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub(crate) fn session_form_run(&self, session: &SessionId) -> Result<Option<FormRun>> {
        let data: Option<String> = self
            .conn
            .query_row(
                "SELECT data FROM form_runs WHERE session = ?1",
                [session.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        data.map(|data| {
            Ok(FormRun {
                session: session.clone(),
                submission: serde_json::from_str(&data)?,
            })
        })
        .transpose()
    }

    pub(crate) fn form_runs(
        &self,
        form: &FormRef,
        before: Option<u64>,
    ) -> Result<(Vec<FormRun>, Option<u64>)> {
        const PAGE: usize = 10;
        let mut stmt = self.conn.prepare(
            "SELECT id, session, data FROM form_runs WHERE repo = ?1 AND slug = ?2 AND id < ?3
             ORDER BY id DESC LIMIT ?4",
        )?;
        let mut rows = stmt.query(params![
            form.repo,
            form.slug,
            before
                .and_then(|id| i64::try_from(id).ok())
                .unwrap_or(i64::MAX),
            (PAGE + 1) as i64
        ])?;
        let mut runs = Vec::new();
        let mut last = None;
        while let Some(row) = rows.next()? {
            if runs.len() == PAGE {
                return Ok((runs, last));
            }
            last = Some(row.get::<_, i64>(0)? as u64);
            runs.push(FormRun {
                session: SessionId::from(row.get::<_, String>(1)?),
                submission: serde_json::from_str(&row.get::<_, String>(2)?)?,
            });
        }
        Ok((runs, None))
    }
}
