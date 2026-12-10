//! Incremental read-only transcript accounting. Only paths supplied by adapters
//! for known sessions are opened; no agent-directory discovery.
use super::Daemon;
use crate::store::{SessionRecord, Store};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use styr_core::ids::{AgentKind, SessionId};
use styr_core::usage::{ModelUsage, SessionUsage, TokenUsage, Tokens};

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Cursor {
    pub path: String,
    pub offset: u64,
    pub device: u64,
    pub inode: u64,
    pub turn: u64,
    pub model: Option<String>,
    pub cumulative: Tokens,
}
#[derive(Debug)]
pub(crate) struct Sample {
    pub key: String,
    pub turn: u64,
    pub model: Option<String>,
    pub at: i64,
    pub tokens: Tokens,
}

fn num(v: &Value, key: &str) -> u64 {
    v[key].as_u64().unwrap_or(0)
}
fn string(v: &Value, key: &str) -> Option<String> {
    v[key].as_str().map(str::to_owned)
}
fn codex_counts(v: &Value) -> Tokens {
    let cached = num(v, "cached_input_tokens");
    Tokens {
        input: num(v, "input_tokens").saturating_sub(cached),
        output: num(v, "output_tokens"),
        cache_read: cached,
        cache_write: 0,
    }
}
fn sample(
    v: &Value,
    agent: AgentKind,
    c: &mut Cursor,
    offset: u64,
    fallback: i64,
) -> Option<Sample> {
    let kind = v["type"].as_str()?;
    let (key, tokens) = match agent {
        AgentKind::Claude => {
            if kind == "user"
                && !v["message"]["content"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|b| b["type"] == "tool_result"))
            {
                c.turn += 1;
            }
            if kind != "assistant" {
                return None;
            }
            let m = &v["message"];
            let u = &m["usage"];
            u["input_tokens"].as_u64()?;
            c.model = string(m, "model").or(c.model.take());
            (
                string(m, "id")
                    .or_else(|| string(v, "uuid"))
                    .unwrap_or_else(|| offset.to_string()),
                Tokens {
                    input: num(u, "input_tokens"),
                    output: num(u, "output_tokens"),
                    cache_read: num(u, "cache_read_input_tokens"),
                    cache_write: num(u, "cache_creation_input_tokens"),
                },
            )
        }
        AgentKind::Codex => {
            let p = &v["payload"];
            if kind == "turn_context" || kind == "session_meta" {
                c.model = string(p, "model").or(c.model.take());
            }
            if kind == "event_msg"
                && matches!(p["type"].as_str(), Some("task_started" | "turn_started"))
            {
                c.turn += 1;
            }
            if kind != "event_msg" || p["type"] != "token_count" {
                return None;
            }
            let info = &p["info"];
            let total = &info["total_token_usage"];
            let tokens = if total["input_tokens"].is_number() {
                let current = codex_counts(total);
                let delta = if current.input + current.cache_read
                    < c.cumulative.input + c.cumulative.cache_read
                    || current.output < c.cumulative.output
                {
                    current // a new counter epoch after a restart
                } else {
                    current.delta(c.cumulative)
                };
                c.cumulative = current;
                delta
            } else {
                return None;
            }; // Rate-limit-only and duplicate snapshots are not usage.
            if tokens == Tokens::default() {
                return None;
            }
            (offset.to_string(), tokens)
        }
        AgentKind::Antigravity => {
            if kind == "USER_INPUT" {
                c.turn += 1;
            }
            if kind != "PLANNER_RESPONSE" || v["status"] != "DONE" {
                return None;
            }
            v["input_tokens"].as_u64()?;
            c.model = string(v, "model").or(c.model.take());
            (
                v["step_index"].as_u64().unwrap_or(offset).to_string(),
                Tokens {
                    input: num(v, "input_tokens"),
                    output: num(v, "output_tokens"),
                    cache_read: num(v, "cache_read_tokens"),
                    cache_write: 0,
                },
            )
        }
        _ => return None,
    };
    Some(Sample {
        key,
        turn: c.turn,
        model: c.model.clone(),
        at: v["timestamp"]
            .as_str()
            .or_else(|| v["created_at"].as_str())
            .and_then(styr_core::budget::parse_rfc3339_utc)
            .unwrap_or(fallback),
        tokens,
    })
}

pub(crate) fn read_incremental(store: &mut Store, rec: &SessionRecord) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let Some(mut path) = rec.transcript_path.clone() else {
        return Ok(false);
    };
    if rec.native.agent == AgentKind::Antigravity && !path.exists() {
        path = path.with_file_name("transcript.jsonl");
    }
    let Ok(mut file) = std::fs::File::open(&path) else {
        return Ok(false);
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Ok(false);
    }
    let mut c = store.token_cursor(&rec.id)?.unwrap_or_default();
    let changed = c.path != path.to_string_lossy()
        || c.device != meta.dev()
        || c.inode != meta.ino()
        || c.offset > meta.len();
    if changed {
        c = Cursor {
            path: path.to_string_lossy().into_owned(),
            device: meta.dev(),
            inode: meta.ino(),
            model: rec.model.clone(),
            ..Default::default()
        };
    }
    if c.offset == meta.len() && !changed {
        return Ok(false);
    }
    if c.model.is_none() {
        c.model = rec.model.clone();
    }
    file.seek(SeekFrom::Start(c.offset))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut samples = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 || line.last() != Some(&b'\n') {
            break;
        }
        let offset = c.offset;
        c.offset += n as u64;
        if let Ok(v) = serde_json::from_slice::<Value>(&line) {
            if let Some(s) = sample(&v, rec.native.agent, &mut c, offset, rec.updated_ms) {
                samples.push(s);
            }
        }
    }
    store.save_token_samples(&rec.id, &c, &samples, changed)?;
    Ok(changed || !samples.is_empty())
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct Price {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}
type Prices = BTreeMap<String, Price>;
const DEFAULT_PRICES: &str = include_str!("token_prices.toml");

pub(crate) fn ensure_price_config(dir: &std::path::Path) -> Result<()> {
    use std::io::Write;
    let path = dir.join("token-prices.toml");
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut f) => f.write_all(DEFAULT_PRICES.as_bytes())?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn prices(daemon: &Daemon) -> Prices {
    let mut prices: Prices = toml::from_str(DEFAULT_PRICES).expect("valid bundled prices");
    if let Some(dir) = daemon.data_dir() {
        let path = dir.join("token-prices.toml");
        if let Ok(text) = std::fs::read_to_string(&path) {
            match toml::from_str::<Prices>(&text) {
                Ok(overrides) => prices.extend(overrides),
                Err(e) => tracing::warn!(%e, "invalid token-prices.toml; using defaults"),
            }
        }
    }
    prices
}
fn cost(prices: &Prices, model: Option<&str>, t: Tokens) -> Option<f64> {
    let m = model?;
    let p = prices.get(m).or_else(|| {
        prices
            .iter()
            .filter(|(prefix, _)| m.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(_, p)| p)
    })?;
    let rates = [p.input, p.output, p.cache_read, p.cache_write];
    if rates.iter().any(|r| !r.is_finite() || *r < 0.0) {
        return None;
    }
    Some(
        (t.input as f64 * p.input
            + t.output as f64 * p.output
            + t.cache_read as f64 * p.cache_read
            + t.cache_write as f64 * p.cache_write)
            / 1_000_000.0,
    )
}
pub(crate) fn total(daemon: &Daemon, id: &SessionId, since: i64) -> Result<Option<TokenUsage>> {
    let (usage, _) = breakdown(daemon, id, since)?;
    Ok(usage)
}

fn breakdown(
    daemon: &Daemon,
    id: &SessionId,
    since: i64,
) -> Result<(Option<TokenUsage>, Vec<ModelUsage>)> {
    let rows = daemon.lock().store.token_totals(id, since)?;
    if rows.is_empty() {
        return Ok((None, vec![]));
    }
    let prices = prices(daemon);
    let mut models = vec![];
    let mut usage = TokenUsage {
        tokens: Tokens::default(),
        estimated_usd: Some(0.),
    };
    for (model, tokens) in rows {
        let estimated_usd = cost(&prices, model.as_deref(), tokens);
        usage.tokens.accumulate(tokens);
        usage.estimated_usd = usage.estimated_usd.zip(estimated_usd).map(|(a, b)| a + b);
        models.push(ModelUsage {
            model,
            usage: TokenUsage {
                tokens,
                estimated_usd,
            },
        });
    }
    Ok((Some(usage), models))
}
impl Daemon {
    pub(crate) fn refresh_tokens(&self, rec: &SessionRecord) {
        let result = read_incremental(&mut self.lock().store, rec);
        match result {
            Ok(true) if rec.shared => self.notify_session_changed(&rec.id),
            Err(e) => tracing::warn!(session=%rec.id, %e, "accounting transcript"),
            _ => {}
        }
    }
    pub(crate) fn session_token_usage(&self, id: &SessionId) -> Option<TokenUsage> {
        total(self, id, i64::MIN).ok().flatten()
    }
    pub(crate) fn usage_sessions(&self, days: u32) -> Result<Vec<SessionUsage>> {
        let now = styr_core::event::now_ms();
        let since = if days == 1 {
            now.div_euclid(86_400_000) * 86_400_000
        } else {
            now - 7 * 86_400_000
        };
        let records = self.lock().store.sessions()?;
        let mut rows = vec![];
        for rec in records {
            self.refresh_tokens(&rec);
            let (usage, models) = breakdown(self, &rec.id, since)?;
            if let Some(usage) = usage {
                let size = self
                    .lock()
                    .store
                    .size_record(&rec.id)?
                    .and_then(|s| s.choice.size);
                rows.push(SessionUsage {
                    session: rec.id,
                    agent: rec.native.agent,
                    model: if models.len() == 1 {
                        models[0].model.clone().or(rec.model)
                    } else {
                        Some("multiple models".into())
                    },
                    title: rec.title,
                    size,
                    usage,
                    models,
                });
            }
        }
        rows.sort_by(|a, b| {
            b.usage
                .estimated_usd
                .unwrap_or(-1.)
                .total_cmp(&a.usage.estimated_usd.unwrap_or(-1.))
        });
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use styr_core::ids::NativeSessionRef;
    use styr_core::ipc::SessionUpdate;

    fn fixture(agent: AgentKind, bytes: &[u8], expected: Tokens) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        // Split a write mid-line, then reopen the SQLite store before the next read.
        let split = bytes.len() - 10;
        file.write_all(&bytes[..split]).unwrap();
        let db = dir.path().join("db.sqlite");
        let mut store = Store::open(&db).unwrap();
        let mut update = SessionUpdate::for_native(NativeSessionRef::new(agent, "fixture"));
        update.transcript_path = Some(path.clone());
        let (rec, _) = store.upsert_session(&update, 1).unwrap();
        read_incremental(&mut store, &rec).unwrap();
        let before = store.token_cursor(&rec.id).unwrap().unwrap().offset;
        assert!(before < split as u64);
        drop(store);
        file.write_all(&bytes[split..]).unwrap();
        let mut store = Store::open(&db).unwrap();
        read_incremental(&mut store, &rec).unwrap();
        read_incremental(&mut store, &rec).unwrap();
        let totals = store.token_totals(&rec.id, i64::MIN).unwrap();
        assert_eq!(totals.len(), 1);
        assert_eq!(totals[0].1, expected);
        assert_eq!(
            store.token_cursor(&rec.id).unwrap().unwrap().offset,
            bytes.len() as u64
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn transcript_cursors_survive_restarts_and_deduplicate() {
        fixture(
            AgentKind::Claude,
            include_bytes!("../tests/fixtures/claude-token-usage.jsonl"),
            Tokens {
                input: 300,
                output: 50,
                cache_read: 4500,
                cache_write: 500,
            },
        );
        fixture(
            AgentKind::Codex,
            include_bytes!("../tests/fixtures/codex-token-usage.jsonl"),
            Tokens {
                input: 400,
                output: 90,
                cache_read: 1700,
                cache_write: 0,
            },
        );
        fixture(
            AgentKind::Antigravity,
            include_bytes!(
                "../../adapters/styr-adapter-agy/tests/fixtures/transcript_sample.jsonl"
            ),
            Tokens {
                input: 12532,
                output: 81,
                cache_read: 8290,
                cache_write: 0,
            },
        );
    }

    #[test]
    fn prices_separate_cache_and_unpriced_models() {
        let prices: Prices = toml::from_str(DEFAULT_PRICES).unwrap();
        let t = Tokens {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write: 1_000_000,
        };
        assert!((cost(&prices, Some("claude-sonnet-4-6"), t).unwrap() - 22.05).abs() < 0.00001);
        assert_eq!(cost(&prices, Some("unknown"), t), None);
    }
}

/// Refresh only known transcript paths, including ended sessions whose final
/// counters may have arrived after the stop hook. SQLite cursors survive restarts.
pub(crate) async fn run(
    daemon: std::sync::Arc<Daemon>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        let d = daemon.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let records = d.lock().store.sessions();
            if let Ok(records) = records {
                for rec in records {
                    d.refresh_tokens(&rec);
                }
            }
        })
        .await;
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => {}
        }
    }
}
