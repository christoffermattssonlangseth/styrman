//! Result packages in SQLite (schema v13): one row per result (a file path in a
//! folder), one per version (each different set of bytes shown), and the
//! approvals. The bytes themselves live content-addressed in `results/` (see
//! `daemon/results.rs`).

use super::*;
use styr_core::results::{
    CodeVersion, ResultApproval, ResultDetail, ResultInput, ResultSummary, ResultVersion,
};

pub(super) const SCHEMA_V13: &str = "
CREATE TABLE IF NOT EXISTS results (
    id         TEXT PRIMARY KEY NOT NULL,
    folder     TEXT NOT NULL,
    path       TEXT NOT NULL,
    name       TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    UNIQUE (folder, path)
);
CREATE TABLE IF NOT EXISTS result_versions (
    result_id     TEXT NOT NULL REFERENCES results(id) ON DELETE CASCADE,
    version       INTEGER NOT NULL,
    sha256        TEXT NOT NULL,
    bytes         INTEGER NOT NULL,
    mime          TEXT NOT NULL,
    session_id    TEXT NOT NULL,
    agent         TEXT NOT NULL,
    session_title TEXT,
    machine       TEXT NOT NULL,
    created_ms    INTEGER NOT NULL,
    caption       TEXT,
    command       TEXT,
    guessed       INTEGER NOT NULL DEFAULT 0,
    inputs        TEXT NOT NULL DEFAULT '[]',
    code          TEXT,
    PRIMARY KEY (result_id, version)
);
CREATE INDEX IF NOT EXISTS result_versions_session ON result_versions(session_id);
CREATE INDEX IF NOT EXISTS result_versions_sha ON result_versions(sha256);
CREATE TABLE IF NOT EXISTS result_approvals (
    result_id TEXT NOT NULL REFERENCES results(id) ON DELETE CASCADE,
    version   INTEGER NOT NULL,
    by_name   TEXT NOT NULL,
    person_id TEXT,
    at_ms     INTEGER NOT NULL,
    UNIQUE (result_id, version, by_name)
);
";

const VERSION_COLS: &str = "version, sha256, bytes, mime, session_id, agent, session_title, \
     machine, created_ms, caption, command, guessed, inputs, code";

fn version_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ResultVersion> {
    let inputs: String = r.get(12)?;
    let code: Option<String> = r.get(13)?;
    Ok(ResultVersion {
        version: r.get(0)?,
        sha256: r.get(1)?,
        bytes: r.get::<_, i64>(2)? as u64,
        mime: r.get(3)?,
        session: r.get(4)?,
        agent: r.get(5)?,
        session_title: r.get(6)?,
        machine: r.get(7)?,
        created_ms: r.get(8)?,
        caption: r.get(9)?,
        command: r.get(10)?,
        guessed: r.get(11)?,
        inputs: serde_json::from_str::<Vec<ResultInput>>(&inputs).unwrap_or_default(),
        code: code.and_then(|c| serde_json::from_str::<CodeVersion>(&c).ok()),
    })
}

fn approval_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ResultApproval> {
    Ok(ResultApproval {
        version: r.get(0)?,
        by: r.get(1)?,
        person_id: r.get(2)?,
        at_ms: r.get(3)?,
    })
}

/// What `add_result_version` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recorded {
    pub id: String,
    pub version: u32,
    /// False: the latest version already had these bytes; nothing new was saved.
    pub new: bool,
}

impl Store {
    /// Save `v` as the next version of the result at `path` in `folder` (made if
    /// new). Showing the same bytes as the latest version again adds nothing.
    /// `v.version` is ignored.
    pub(crate) fn add_result_version(
        &self,
        folder: &str,
        path: &str,
        name: &str,
        v: &ResultVersion,
    ) -> Result<Recorded> {
        let tx = self.conn.unchecked_transaction()?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT id FROM results WHERE folder = ?1 AND path = ?2",
                params![folder, path],
                |r| r.get(0),
            )
            .optional()?;
        let id = match existing {
            Some(id) => id,
            None => {
                let id = format!("r{}", styr_core::ids::SessionId::generate().as_str());
                tx.execute(
                    "INSERT INTO results (id, folder, path, name, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![id, folder, path, name, v.created_ms],
                )?;
                id
            }
        };
        let latest: Option<(u32, String)> = tx
            .query_row(
                "SELECT version, sha256 FROM result_versions WHERE result_id = ?1
                 ORDER BY version DESC LIMIT 1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((version, sha)) = &latest
            && *sha == v.sha256
        {
            return Ok(Recorded {
                id,
                version: *version,
                new: false,
            });
        }
        let version = latest.map_or(1, |(n, _)| n + 1);
        tx.execute(
            &format!(
                "INSERT INTO result_versions (result_id, {VERSION_COLS})
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)"
            ),
            params![
                id,
                version,
                v.sha256,
                v.bytes as i64,
                v.mime,
                v.session,
                v.agent,
                v.session_title,
                v.machine,
                v.created_ms,
                v.caption,
                v.command,
                v.guessed,
                serde_json::to_string(&v.inputs)?,
                v.code.as_ref().map(serde_json::to_string).transpose()?,
            ],
        )?;
        tx.execute(
            "UPDATE results SET updated_ms = MAX(updated_ms, ?2), name = ?3 WHERE id = ?1",
            params![id, v.created_ms, name],
        )?;
        tx.commit()?;
        Ok(Recorded {
            id,
            version,
            new: true,
        })
    }

    /// Results, newest first: in `folder` (or a folder inside it) and/or with a
    /// version from `session`.
    pub(crate) fn results(
        &self,
        folder: Option<&str>,
        session: Option<&str>,
    ) -> Result<Vec<ResultSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, folder, path, name, updated_ms,
                    (SELECT COUNT(*) FROM result_versions v WHERE v.result_id = r.id)
             FROM results r
             WHERE (?1 IS NULL OR folder = ?1 OR folder LIKE ?1 || '/%')
               AND (?2 IS NULL OR EXISTS (SELECT 1 FROM result_versions v
                                          WHERE v.result_id = r.id AND v.session_id = ?2))
             ORDER BY updated_ms DESC, id",
        )?;
        let folder = folder.map(|f| f.trim_end_matches('/').to_owned());
        let rows = stmt
            .query_map(params![folder, session], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, u32>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, folder, path, name, updated_ms, versions) in rows {
            let Some(latest) = self.result_version(&id, None)? else {
                continue;
            };
            let approved = self
                .conn
                .query_row(
                    "SELECT version, by_name, person_id, at_ms FROM result_approvals
                     WHERE result_id = ?1 ORDER BY at_ms DESC, rowid DESC LIMIT 1",
                    [&id],
                    approval_row,
                )
                .optional()?;
            out.push(ResultSummary {
                id,
                folder,
                path,
                name,
                versions,
                latest,
                approved,
                updated_ms,
            });
        }
        Ok(out)
    }

    /// Version `version` of a result, or its latest.
    pub(crate) fn result_version(
        &self,
        id: &str,
        version: Option<u32>,
    ) -> Result<Option<ResultVersion>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {VERSION_COLS} FROM result_versions
                     WHERE result_id = ?1 AND (?2 IS NULL OR version = ?2)
                     ORDER BY version DESC LIMIT 1"
                ),
                params![id, version],
                version_row,
            )
            .optional()?)
    }

    /// A result with all its versions and approvals, newest first.
    pub(crate) fn result(&self, id: &str) -> Result<Option<ResultDetail>> {
        let head: Option<(String, String, String)> = self
            .conn
            .query_row(
                "SELECT folder, path, name FROM results WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((folder, path, name)) = head else {
            return Ok(None);
        };
        let versions = self
            .conn
            .prepare(&format!(
                "SELECT {VERSION_COLS} FROM result_versions WHERE result_id = ?1
                 ORDER BY version DESC"
            ))?
            .query_map([id], version_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let approvals = self
            .conn
            .prepare(
                "SELECT version, by_name, person_id, at_ms FROM result_approvals
                 WHERE result_id = ?1 ORDER BY at_ms DESC, rowid DESC",
            )?
            .query_map([id], approval_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Some(ResultDetail {
            id: id.to_owned(),
            folder,
            path,
            name,
            versions,
            approvals,
        }))
    }

    /// Record that `by` approved `version`. False: they already had.
    pub(crate) fn approve_result(
        &self,
        id: &str,
        version: u32,
        by: &str,
        person_id: Option<&str>,
        at_ms: i64,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "INSERT OR IGNORE INTO result_approvals (result_id, version, by_name, person_id, at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, version, by, person_id, at_ms],
        )? != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(sha: &str, session: &str, at: i64) -> ResultVersion {
        ResultVersion {
            version: 0,
            sha256: sha.into(),
            bytes: 10,
            mime: "image/png".into(),
            session: session.into(),
            agent: "claude".into(),
            session_title: Some("Plots".into()),
            machine: "mac".into(),
            created_ms: at,
            caption: None,
            command: Some("python plot.py data.csv".into()),
            guessed: true,
            inputs: vec![ResultInput {
                path: "data.csv".into(),
                sha256: Some("cafe".into()),
                bytes: Some(4),
            }],
            code: Some(CodeVersion {
                commit: "abc".into(),
                branch: Some("main".into()),
                dirty: true,
                diff_sha256: Some("d1".into()),
            }),
        }
    }

    #[test]
    fn migration_is_v13_and_reopening_keeps_results() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("styr.db");
        let store = Store::open(&db).unwrap();
        let v: i64 = store
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert!(v >= 13, "{v}");
        store
            .add_result_version("/repo", "out/umap.png", "umap.png", &version("a", "s1", 1))
            .unwrap();
        drop(store);
        let store = Store::open(&db).unwrap();
        assert_eq!(store.results(None, None).unwrap().len(), 1);
    }

    #[test]
    fn same_path_makes_versions_and_same_bytes_add_nothing() {
        let s = Store::open_in_memory().unwrap();
        let first = s
            .add_result_version("/repo", "out/umap.png", "umap.png", &version("a", "s1", 1))
            .unwrap();
        assert_eq!((first.version, first.new), (1, true));
        let again = s
            .add_result_version("/repo", "out/umap.png", "umap.png", &version("a", "s2", 2))
            .unwrap();
        assert_eq!(
            again,
            Recorded {
                new: false,
                ..first.clone()
            }
        );
        let second = s
            .add_result_version("/repo", "out/umap.png", "umap.png", &version("b", "s2", 3))
            .unwrap();
        assert_eq!((second.id.as_str(), second.version), (first.id.as_str(), 2));
        // Showing the first bytes again later is a new version (the file changed back).
        let third = s
            .add_result_version("/repo", "out/umap.png", "umap.png", &version("a", "s2", 4))
            .unwrap();
        assert_eq!(third.version, 3);
        // Another path, or the same path in another folder, is another result.
        let other = s
            .add_result_version("/repo", "out/qc.pdf", "qc.pdf", &version("c", "s1", 5))
            .unwrap();
        let elsewhere = s
            .add_result_version("/other", "out/umap.png", "umap.png", &version("a", "s3", 6))
            .unwrap();
        assert_ne!(other.id, first.id);
        assert_ne!(elsewhere.id, first.id);

        let detail = s.result(&first.id).unwrap().unwrap();
        assert_eq!(
            detail
                .versions
                .iter()
                .map(|v| v.version)
                .collect::<Vec<_>>(),
            [3, 2, 1]
        );
        assert_eq!(
            detail.versions[2],
            ResultVersion {
                version: 1,
                ..version("a", "s1", 1)
            }
        );
        assert_eq!(
            s.result_version(&first.id, Some(2))
                .unwrap()
                .unwrap()
                .sha256,
            "b"
        );
        assert_eq!(
            s.result_version(&first.id, None).unwrap().unwrap().version,
            3
        );
        assert!(s.result_version(&first.id, Some(9)).unwrap().is_none());
    }

    #[test]
    fn list_filters_by_folder_and_session_newest_first() {
        let s = Store::open_in_memory().unwrap();
        let a = s
            .add_result_version("/repo", "a.png", "a.png", &version("a", "s1", 1))
            .unwrap();
        let b = s
            .add_result_version("/repo/sub", "b.png", "b.png", &version("b", "s2", 2))
            .unwrap();
        let c = s
            .add_result_version("/repo-other", "c.png", "c.png", &version("c", "s1", 3))
            .unwrap();
        let ids = |l: Vec<ResultSummary>| l.into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(
            ids(s.results(None, None).unwrap()),
            [c.id.clone(), b.id.clone(), a.id.clone()]
        );
        assert_eq!(
            ids(s.results(Some("/repo/"), None).unwrap()),
            [b.id.clone(), a.id.clone()]
        );
        assert_eq!(
            ids(s.results(None, Some("s1")).unwrap()),
            [c.id.clone(), a.id.clone()]
        );
        assert_eq!(
            ids(s.results(Some("/repo"), Some("s1")).unwrap()),
            std::slice::from_ref(&a.id)
        );
        // A new version moves its result to the top.
        s.add_result_version("/repo", "a.png", "a.png", &version("a2", "s1", 9))
            .unwrap();
        let all = s.results(None, None).unwrap();
        assert_eq!(all[0].id, a.id);
        assert_eq!((all[0].versions, all[0].latest.version), (2, 2));
    }

    #[test]
    fn approvals_record_who_and_when_once_per_person_and_version() {
        let s = Store::open_in_memory().unwrap();
        let r = s
            .add_result_version("/repo", "a.png", "a.png", &version("a", "s1", 1))
            .unwrap();
        s.add_result_version("/repo", "a.png", "a.png", &version("b", "s1", 2))
            .unwrap();
        assert!(s.approve_result(&r.id, 1, "Ada", Some("p1"), 10).unwrap());
        assert!(!s.approve_result(&r.id, 1, "Ada", Some("p1"), 11).unwrap());
        assert!(s.approve_result(&r.id, 2, "Grace", None, 12).unwrap());
        let summary = &s.results(None, None).unwrap()[0];
        assert_eq!(
            summary.approved,
            Some(ResultApproval {
                version: 2,
                by: "Grace".into(),
                person_id: None,
                at_ms: 12
            })
        );
        let detail = s.result(&r.id).unwrap().unwrap();
        assert_eq!(
            detail
                .approvals
                .iter()
                .map(|a| (a.version, a.by.as_str(), a.at_ms))
                .collect::<Vec<_>>(),
            [(2, "Grace", 12), (1, "Ada", 10)]
        );
    }
}
