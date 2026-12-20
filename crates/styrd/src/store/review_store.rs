use super::*;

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
";

pub(crate) struct ReviewBookmark {
    pub root: PathBuf,
    pub ref_name: String,
    pub commit: Option<String>,
    pub tree: String,
    pub at_ms: TimestampMs,
}

impl Store {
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
