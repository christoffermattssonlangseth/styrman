use super::*;
use std::collections::HashSet;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS changes_reviews (
    device_id   TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    root        TEXT NOT NULL,
    ref_name    TEXT NOT NULL,
    commit_id   TEXT,
    tree        TEXT NOT NULL,
    reviewed_ms INTEGER NOT NULL,
    PRIMARY KEY (device_id, session_id)
);
CREATE TABLE IF NOT EXISTS changes_review_git_dirs (
    root    TEXT NOT NULL,
    git_dir TEXT NOT NULL,
    PRIMARY KEY (root, git_dir)
);
";

pub(crate) struct ReviewBookmark {
    pub root: PathBuf,
    pub ref_name: String,
    pub commit: Option<String>,
    pub tree: String,
    pub at_ms: TimestampMs,
}

impl Store {
    pub(crate) fn review_roots(
        &self,
        device: Option<&str>,
        session: Option<&SessionId>,
    ) -> Result<Vec<PathBuf>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT root FROM changes_reviews
             WHERE (?1 IS NULL OR device_id = ?1) AND (?2 IS NULL OR session_id = ?2)",
        )?;
        Ok(stmt
            .query_map(params![device, session.map(SessionId::as_str)], |row| {
                row.get::<_, String>(0).map(PathBuf::from)
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn review_startup_folders(&self) -> Result<Vec<PathBuf>> {
        // Session folders also help find pre-upgrade refs without a bookmark.
        let mut stmt = self.conn.prepare(
            "SELECT root FROM changes_review_git_dirs
             UNION SELECT root FROM changes_reviews
             UNION SELECT cwd FROM sessions WHERE shared = 1 AND cwd IS NOT NULL",
        )?;
        Ok(stmt
            .query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn remember_review_git_dir(&self, root: &Path, git_dir: &Path) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO changes_review_git_dirs (root, git_dir) VALUES (?1, ?2)",
            params![root.to_string_lossy(), git_dir.to_string_lossy()],
        )?;
        Ok(())
    }

    pub(crate) fn review_git_dirs(&self) -> Result<HashSet<(PathBuf, PathBuf)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT root, git_dir FROM changes_review_git_dirs")?;
        Ok(stmt
            .query_map([], |row| {
                Ok((
                    PathBuf::from(row.get::<_, String>(0)?),
                    PathBuf::from(row.get::<_, String>(1)?),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn live_review_refs(&self) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare("SELECT ref_name FROM changes_reviews")?;
        Ok(stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn delete_revoked_reviews(&mut self) -> Result<()> {
        self.conn.execute(
            "DELETE FROM changes_reviews WHERE device_id IN (SELECT id FROM devices WHERE revoked = 1)",
            [],
        )?;
        Ok(())
    }

    pub(crate) fn changes_review(
        &self,
        device: &str,
        session: &SessionId,
    ) -> Result<Option<ReviewBookmark>> {
        Ok(self
            .conn
            .query_row(
                "SELECT root, ref_name, commit_id, tree, reviewed_ms
             FROM changes_reviews WHERE device_id = ?1 AND session_id = ?2",
                params![device, session.as_str()],
                |r| {
                    Ok(ReviewBookmark {
                        root: PathBuf::from(r.get::<_, String>(0)?),
                        ref_name: r.get(1)?,
                        commit: r.get(2)?,
                        tree: r.get(3)?,
                        at_ms: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn save_changes_review(
        &mut self,
        device: &str,
        session: &SessionId,
        review: &ReviewBookmark,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO changes_reviews (device_id, session_id, root, ref_name, commit_id,
                tree, reviewed_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(device_id, session_id) DO UPDATE SET root = excluded.root,
                ref_name = excluded.ref_name, commit_id = excluded.commit_id, tree = excluded.tree,
                reviewed_ms = excluded.reviewed_ms",
            params![
                device,
                session.as_str(),
                review.root.to_string_lossy(),
                review.ref_name,
                review.commit,
                review.tree,
                review.at_ms
            ],
        )?;
        Ok(())
    }
}
