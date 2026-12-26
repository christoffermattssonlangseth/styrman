use super::{OptionalExtension, SessionRecord, Store, params};
use crate::daemon::usage_history::CostRecord;
use anyhow::Result;
use std::collections::{BTreeMap, HashMap, HashSet};
use styr_core::ids::SessionId;
use styr_core::size::TaskSize;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS session_usage (
    session TEXT PRIMARY KEY,
    ended_ms INTEGER,
    data TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS token_cursor (session TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE, data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS token_samples (
 session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, key TEXT NOT NULL, turn INTEGER NOT NULL, model TEXT, at INTEGER NOT NULL,
 input INTEGER NOT NULL, output INTEGER NOT NULL, cache_read INTEGER NOT NULL, cache_write INTEGER NOT NULL,
 PRIMARY KEY(session,key)
);
CREATE INDEX IF NOT EXISTS token_samples_period ON token_samples(session,at);
CREATE INDEX IF NOT EXISTS token_samples_turn ON token_samples(session,turn);
CREATE INDEX IF NOT EXISTS token_samples_totals ON token_samples(session,model,at,input,output,cache_read,cache_write);
";

/// Every session's totals: run after each burst of activity (`live`), so it must not sort.
/// Without the covering `token_samples_totals` index SQLite sorted the whole table through
/// a temp file each time (about 1 MB/s of disk writes while agents worked).
const ALL_TOKEN_TOTALS: &str =
    "SELECT session,model,SUM(input),SUM(output),SUM(cache_read),SUM(cache_write)
     FROM token_samples WHERE at>=?1 GROUP BY session,model";

impl Store {
    pub(crate) fn save_cost_record(&mut self, record: &CostRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO session_usage (session, ended_ms, data) VALUES (?1, ?2, ?3)
             ON CONFLICT(session) DO UPDATE SET ended_ms=excluded.ended_ms, data=excluded.data",
            params![
                record.session.as_str(),
                record.ended_ms,
                serde_json::to_string(record)?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn cost_record(&self, session: &SessionId) -> Result<Option<CostRecord>> {
        let row: Option<String> = self
            .conn
            .query_row(
                "SELECT data FROM session_usage WHERE session=?1",
                [session.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(row.map(|json| serde_json::from_str(&json)).transpose()?)
    }

    /// Include completed records with no transcript measurements, in the same
    /// grouped query as measured ones.
    pub(crate) fn completed_usage(&self) -> Result<Vec<(CostRecord, ModelTotals)>> {
        let sql = format!(
            "{TOTALS_CTE}
            SELECT u.session, u.data, t.session AS measured, t.model AS token_model,
                   t.input, t.output, t.cache_read, t.cache_write
            FROM session_usage u LEFT JOIN totals t ON t.session=u.session
            WHERE u.ended_ms IS NOT NULL ORDER BY u.session, t.model"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query([i64::MIN])?;
        let mut results = BTreeMap::<SessionId, (CostRecord, ModelTotals)>::new();
        while let Some(r) = rows.next()? {
            let id = SessionId::from(r.get::<_, String>("session")?);
            let entry = match results.entry(id) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => {
                    let data: String = r.get("data")?;
                    let Ok(record) = serde_json::from_str(&data) else {
                        continue;
                    };
                    e.insert((record, vec![]))
                }
            };
            if r.get::<_, Option<String>>("measured")?.is_some() {
                entry.1.push(model_total(r)?);
            }
        }
        Ok(results.into_values().collect())
    }
}

use crate::daemon::tokens::{Cursor, Sample};
use styr_core::usage::Tokens;
type ModelTotals = Vec<(Option<String>, Tokens)>;
#[derive(Default)]
pub(super) struct SummaryTokenTotals {
    pub(super) sessions: HashMap<SessionId, HashMap<i64, ModelTotals>>,
    warmed: bool,
}
const TOTALS_CTE: &str = "WITH totals AS (
    SELECT session,model,SUM(input) AS input,SUM(output) AS output,
           SUM(cache_read) AS cache_read,SUM(cache_write) AS cache_write
    FROM token_samples WHERE at>=?1 GROUP BY session,model
)";

fn model_total(r: &rusqlite::Row<'_>) -> rusqlite::Result<(Option<String>, Tokens)> {
    Ok((
        r.get("token_model")?,
        Tokens {
            input: r.get::<_, i64>("input")? as u64,
            output: r.get::<_, i64>("output")? as u64,
            cache_read: r.get::<_, i64>("cache_read")? as u64,
            cache_write: r.get::<_, i64>("cache_write")? as u64,
        },
    ))
}

impl Store {
    pub(crate) fn token_cursor(&self, id: &SessionId) -> Result<Option<Cursor>> {
        let data: Option<String> = self
            .conn
            .query_row(
                "SELECT data FROM token_cursor WHERE session=?1",
                [id.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(data.map(|s| serde_json::from_str(&s)).transpose()?)
    }
    pub(crate) fn save_token_samples(
        &mut self,
        id: &SessionId,
        c: &Cursor,
        samples: &[Sample],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            // Prepare just once per batch; large historical transcripts may
            // contain thousands of samples to commit under the daemon lock.
            let mut insert = tx.prepare_cached("INSERT INTO token_samples(session,key,turn,model,at,input,output,cache_read,cache_write) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
              ON CONFLICT(session,key) DO UPDATE SET input=MAX(input,excluded.input), output=MAX(output,excluded.output), cache_read=MAX(cache_read,excluded.cache_read), cache_write=MAX(cache_write,excluded.cache_write)")?;
            for s in samples {
                insert.execute(params![
                    id.as_str(),
                    s.key,
                    i64::try_from(s.turn)?,
                    s.model,
                    s.at,
                    i64::try_from(s.tokens.input)?,
                    i64::try_from(s.tokens.output)?,
                    i64::try_from(s.tokens.cache_read)?,
                    i64::try_from(s.tokens.cache_write)?
                ])?;
            }
        }
        tx.execute("INSERT INTO token_cursor(session,data) VALUES(?1,?2) ON CONFLICT(session) DO UPDATE SET data=excluded.data",params![id.as_str(),serde_json::to_string(c)?])?;
        tx.commit()?;
        if !samples.is_empty() {
            self.summary_token_totals.sessions.remove(id);
        }
        Ok(())
    }

    /// Each sample since `since` with its time, oldest first.
    pub(crate) fn token_samples_since(
        &self,
        id: &SessionId,
        since: i64,
    ) -> Result<Vec<(i64, Option<String>, Tokens)>> {
        let mut stmt = self.conn.prepare("SELECT at,model,input,output,cache_read,cache_write FROM token_samples WHERE session=?1 AND at>=?2 ORDER BY at")?;
        Ok(stmt
            .query_map(params![id.as_str(), since], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    Tokens {
                        input: r.get::<_, i64>(2)? as u64,
                        output: r.get::<_, i64>(3)? as u64,
                        cache_read: r.get::<_, i64>(4)? as u64,
                        cache_write: r.get::<_, i64>(5)? as u64,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Lifetime counts (i64::MAX) or the counts at a finished ladder step.
    /// Keep raw counts so changes to model prices still apply on every read.
    pub(crate) fn summary_token_totals(
        &mut self,
        id: &SessionId,
        through: i64,
    ) -> Result<ModelTotals> {
        if let Some(counts) = self
            .summary_token_totals
            .sessions
            .get(id)
            .and_then(|cutoffs| cutoffs.get(&through))
        {
            return Ok(counts.clone());
        }
        let counts = self.token_totals_through(id, i64::MIN, through)?;
        self.summary_token_totals
            .sessions
            .entry(id.clone())
            .or_default()
            .insert(through, counts.clone());
        Ok(counts)
    }

    pub(crate) fn warm_summary_token_totals(
        &mut self,
        cutoffs: &HashSet<(SessionId, i64)>,
    ) -> Result<()> {
        if !self.summary_token_totals.warmed && !cutoffs.is_empty() {
            // Keep the covering-index scan for the first full list. Later
            // lists need to aggregate only sessions invalidated by new samples.
            let mut lifetime = self.all_token_totals(i64::MIN)?;
            for (id, at) in cutoffs.iter().filter(|(_, at)| *at == i64::MAX) {
                self.summary_token_totals
                    .sessions
                    .entry(id.clone())
                    .or_default()
                    .insert(*at, lifetime.remove(id).unwrap_or_default());
            }
            self.summary_token_totals.warmed = true;
        }
        let missing: Vec<_> = cutoffs
            .iter()
            .filter(|(id, at)| {
                !self
                    .summary_token_totals
                    .sessions
                    .get(id)
                    .is_some_and(|cached| cached.contains_key(at))
            })
            .cloned()
            .collect();
        let mut loaded = self.batch_token_totals_through(&missing)?;
        for (id, at) in missing {
            let counts = loaded.remove(&(id.clone(), at)).unwrap_or_default();
            self.summary_token_totals
                .sessions
                .entry(id)
                .or_default()
                .insert(at, counts);
        }
        Ok(())
    }
    /// Token totals per local day and model since `since` (`offset_ms` east of UTC).
    /// The day is the number of days since 1970-01-01 in that offset.
    pub(crate) fn daily_token_totals(
        &self,
        since: i64,
        offset_ms: i64,
    ) -> Result<Vec<(i64, Option<String>, Tokens)>> {
        let mut stmt = self.conn.prepare(
            "SELECT (at+?2)/86400000 AS day,model,SUM(input),SUM(output),SUM(cache_read),SUM(cache_write)
             FROM token_samples WHERE at>=?1 GROUP BY day,model ORDER BY day,model",
        )?;
        let mut rows = stmt.query(params![since, offset_ms])?;
        let mut out = vec![];
        while let Some(r) = rows.next()? {
            out.push((
                r.get(0)?,
                r.get(1)?,
                Tokens {
                    input: r.get::<_, i64>(2)? as u64,
                    output: r.get::<_, i64>(3)? as u64,
                    cache_read: r.get::<_, i64>(4)? as u64,
                    cache_write: r.get::<_, i64>(5)? as u64,
                },
            ));
        }
        Ok(out)
    }
    /// One grouped scan for list/history requests, rather than a query per session.
    pub(crate) fn all_token_totals(
        &self,
        since: i64,
    ) -> Result<std::collections::HashMap<SessionId, Vec<(Option<String>, Tokens)>>> {
        let mut stmt = self.conn.prepare(ALL_TOKEN_TOTALS)?;
        let mut totals = std::collections::HashMap::<_, Vec<_>>::new();
        let mut rows = stmt.query([since])?;
        while let Some(r) = rows.next()? {
            totals
                .entry(SessionId::from(r.get::<_, String>(0)?))
                .or_default()
                .push((
                    r.get(1)?,
                    Tokens {
                        input: r.get::<_, i64>(2)? as u64,
                        output: r.get::<_, i64>(3)? as u64,
                        cache_read: r.get::<_, i64>(4)? as u64,
                        cache_write: r.get::<_, i64>(5)? as u64,
                    },
                ));
        }
        Ok(totals)
    }

    pub(crate) fn measured_sessions(
        &self,
        since: i64,
    ) -> Result<Vec<(SessionRecord, Option<TaskSize>, ModelTotals)>> {
        let sql = format!(
            "{TOTALS_CTE}
            SELECT s.*, sz.data AS sizing, t.model AS token_model,
                   t.input, t.output, t.cache_read, t.cache_write
            FROM totals t JOIN sessions s ON s.id=t.session
            LEFT JOIN session_sizes sz ON sz.session=s.id ORDER BY s.id, t.model"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query([since])?;
        let mut results =
            BTreeMap::<SessionId, (SessionRecord, Option<TaskSize>, ModelTotals)>::new();
        while let Some(r) = rows.next()? {
            let id = SessionId::from(r.get::<_, String>("id")?);
            let entry = match results.entry(id) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => {
                    let rec = Self::row_to_session(r)?;
                    let size = r
                        .get::<_, Option<String>>("sizing")?
                        .and_then(|s| {
                            serde_json::from_str::<super::size_store::SizeRecord>(&s).ok()
                        })
                        .and_then(|s| s.choice.size);
                    e.insert((rec, size, vec![]))
                }
            };
            entry.2.push(model_total(r)?);
        }
        Ok(results.into_values().collect())
    }

    /// Last measured turn, not lifetime totals. Context is the latest individual
    /// request (summing repeated tool-call contexts overstates it).
    pub(crate) fn latest_turn_usage(
        &self,
        id: &SessionId,
    ) -> Result<(Option<(Option<String>, u64)>, Vec<(Option<String>, Tokens)>)> {
        let latest = "SELECT MAX(turn) FROM token_samples WHERE session=?1";
        let latest_turn: Option<i64> = self.conn.query_row(latest, [id.as_str()], |r| r.get(0))?;
        let context =
            if let Some(reading) = self.token_cursor(id)?.and_then(|c| c.latest_context)
                && i64::try_from(reading.turn).ok() == latest_turn
            {
                Some((reading.model, reading.tokens))
            } else {
                // Older cursors only retained billing samples. Fall back to the
                // peak request rather than summing repeated contexts across a turn.
                self.conn.query_row(
                &format!("SELECT model,input+cache_read+cache_write AS context FROM token_samples
                  WHERE session=?1 AND turn=({latest}) ORDER BY context DESC,at DESC LIMIT 1"),
                [id.as_str()], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)),
            ).optional()?
            };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT model,SUM(input),SUM(output),SUM(cache_read),SUM(cache_write)
             FROM token_samples WHERE session=?1 AND turn=({latest}) GROUP BY model"
        ))?;
        let totals = stmt
            .query_map([id.as_str()], |r| {
                Ok((
                    r.get(0)?,
                    Tokens {
                        input: r.get::<_, i64>(1)? as u64,
                        output: r.get::<_, i64>(2)? as u64,
                        cache_read: r.get::<_, i64>(3)? as u64,
                        cache_write: r.get::<_, i64>(4)? as u64,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok((context, totals))
    }

    pub(crate) fn token_totals(
        &self,
        id: &SessionId,
        since: i64,
    ) -> Result<Vec<(Option<String>, Tokens)>> {
        self.token_totals_through(id, since, i64::MAX)
    }

    /// Aggregate lifetime samples through each distinct (session, cutoff) pair.
    pub(crate) fn batch_token_totals_through(
        &self,
        cutoffs: &[(SessionId, i64)],
    ) -> Result<HashMap<(SessionId, i64), ModelTotals>> {
        let mut totals = HashMap::<_, ModelTotals>::new();
        // Two parameters per pair, below even SQLite's older 999-variable limit.
        for batch in cutoffs.chunks(400) {
            let values = vec!["(?, ?)"; batch.len()].join(", ");
            let sql = format!(
                "WITH cutoffs(session, cutoff) AS (VALUES {values})
                 SELECT c.session, c.cutoff, t.model AS token_model,
                        SUM(t.input) AS input, SUM(t.output) AS output,
                        SUM(t.cache_read) AS cache_read, SUM(t.cache_write) AS cache_write
                 FROM cutoffs c JOIN token_samples t ON t.session=c.session AND t.at<=c.cutoff
                 GROUP BY c.session, c.cutoff, t.model
                 ORDER BY c.session, c.cutoff, t.model"
            );
            let parameters = batch.iter().flat_map(|(id, at)| {
                use rusqlite::types::{ToSqlOutput, ValueRef};
                [
                    ToSqlOutput::Borrowed(ValueRef::Text(id.as_str().as_bytes())),
                    ToSqlOutput::Borrowed(ValueRef::Integer(*at)),
                ]
            });
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(parameters))?;
            while let Some(row) = rows.next()? {
                let session = SessionId::from(row.get::<_, String>("session")?);
                totals
                    .entry((session, row.get("cutoff")?))
                    .or_default()
                    .push(model_total(row)?);
            }
        }
        Ok(totals)
    }

    pub(crate) fn token_totals_through(
        &self,
        id: &SessionId,
        since: i64,
        through: i64,
    ) -> Result<Vec<(Option<String>, Tokens)>> {
        let mut stmt=self.conn.prepare("SELECT model,SUM(input),SUM(output),SUM(cache_read),SUM(cache_write) FROM token_samples WHERE session=?1 AND at>=?2 AND at<=?3 GROUP BY model")?;
        Ok(stmt
            .query_map(params![id.as_str(), since, through], |r| {
                Ok((
                    r.get(0)?,
                    Tokens {
                        input: r.get::<_, i64>(1)? as u64,
                        output: r.get::<_, i64>(2)? as u64,
                        cache_read: r.get::<_, i64>(3)? as u64,
                        cache_write: r.get::<_, i64>(4)? as u64,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_token_totals_uses_the_covering_index_without_a_sort() {
        let store = Store::open_in_memory().unwrap();
        let mut stmt = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {ALL_TOKEN_TOTALS}"))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map([i64::MIN], |r| r.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let plan = plan.join(" | ");
        assert!(
            plan.contains("COVERING INDEX token_samples_totals"),
            "{plan}"
        );
        assert!(!plan.contains("TEMP B-TREE"), "{plan}");
    }
}
