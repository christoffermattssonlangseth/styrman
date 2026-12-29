//! Incremental read-only transcript accounting. Only paths supplied by adapters
//! for known sessions are opened; no agent-directory discovery.
use super::Daemon;
use crate::store::SessionRecord;
#[cfg(test)]
use crate::store::Store;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::sync::Arc;
use styr_core::ids::{AgentKind, SessionId};
use styr_core::usage::{
    DayUsage, ModelUsage, RepoSpend, SessionCost, SessionUsage, TokenUsage, Tokens, UsageReport,
};

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Cursor {
    pub path: String,
    pub offset: u64,
    pub device: u64,
    pub inode: u64,
    pub turn: u64,
    pub model: Option<String>,
    pub cumulative: Tokens,
    #[serde(default)]
    pub latest_context: Option<ContextReading>,
    #[serde(default)]
    pub first_line_hash: Option<String>,
    #[serde(default)]
    pub first_count_hash: Option<String>,
    /// The initial file retains legacy offset keys. New Codex rollouts use a
    /// file-content namespace so their offsets cannot overwrite earlier usage.
    #[serde(default)]
    pub key_prefix: String,
    #[serde(default)]
    pub rollout_baseline: Tokens,
    #[serde(default)]
    pub rollout_turn_baseline: u64,
    #[serde(default)]
    pub modified: Option<std::time::SystemTime>,
    /// Claude only: who the session's newest request route bills.
    #[serde(default)]
    pub billing: Option<Billing>,
    /// Claude only: the newest request this session billed to a subscription.
    #[serde(default)]
    pub login_seen_ms: Option<i64>,
    /// Claude only: the newest line timestamp read, for lines that have none.
    #[serde(default)]
    pub last_line_ms: Option<i64>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Billing {
    /// Claude Console (pay per token) instead of the subscription.
    pub console: bool,
    /// When this state began. A replay finds the same time again.
    pub since_ms: i64,
    /// The newest sign of it.
    pub at_ms: i64,
}
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ContextReading {
    pub model: Option<String>,
    pub turn: u64,
    pub tokens: u64,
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
                let total = |t: Tokens| t.input as u128 + t.cache_read as u128 + t.output as u128;
                let delta = if total(current) * 2 < total(c.cumulative) {
                    c.cumulative = current;
                    current // a new counter epoch after a substantial reset
                } else {
                    let delta = current.delta(c.cumulative);
                    // Saturating deltas also give us the per-counter high water mark.
                    c.cumulative.accumulate(delta);
                    delta
                };
                delta
            } else {
                return None;
            }; // Rate-limit-only and duplicate snapshots are not usage.
            if tokens == Tokens::default() {
                return None;
            }
            (format!("{}{offset}", c.key_prefix), tokens)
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
    // Codex reports cumulative billing totals, but last_token_usage is
    // the actual latest request. Use it rather than a multi-request delta
    // when estimating the occupied context window.
    let context = if agent == AgentKind::Codex {
        let last = &v["payload"]["info"]["last_token_usage"];
        if last["input_tokens"].is_number() {
            codex_counts(last)
        } else {
            tokens
        }
    } else {
        tokens
    };
    c.latest_context = Some(ContextReading {
        model: c.model.clone(),
        turn: c.turn,
        tokens: context
            .input
            .saturating_add(context.cache_read)
            .saturating_add(context.cache_write),
    });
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

/// Whether a Claude transcript line says who pays: `true` for Claude Console,
/// `false` for the subscription (or another provider), `None` if it says nothing.
fn console_billing(v: &Value) -> Option<bool> {
    match v["type"].as_str()? {
        "api-request-route" => {
            let credential = v["credential"].as_str()?;
            Some(v["provider"].as_str() == Some("anthropic") && credential != "login")
        }
        "system" if v["subtype"] == "informational" => v["content"]
            .as_str()
            .is_some_and(|c| c.contains("billed to") && c.contains("(Claude Console)"))
            .then_some(true),
        _ => None,
    }
}

fn is_codex_snapshot(v: &Value) -> bool {
    v["type"] == "event_msg"
        && v["payload"]["type"] == "token_count"
        && v["payload"]["info"]["total_token_usage"]["input_tokens"].is_number()
}

/// A copied session header alone does not identify a Codex rollout. Check its
/// first accounting record on path/inode changes, not on every normal append.
fn first_codex_count(reader: &mut (impl BufRead + Seek)) -> Result<Option<String>> {
    reader.seek(SeekFrom::Start(0))?;
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 || line.last() != Some(&b'\n') {
            return Ok(None);
        }
        if serde_json::from_slice::<Value>(&line).is_ok_and(|v| is_codex_snapshot(&v)) {
            return Ok(Some(hex::encode(Sha256::digest(&line))));
        }
    }
}

/// Read/parse without holding the store or daemon lock. The caller serializes
/// refreshes and commits the cursor and samples in one transaction.
fn parse_incremental(
    rec: &SessionRecord,
    mut c: Cursor,
    ended: bool,
) -> Result<Option<(Cursor, Vec<Sample>)>> {
    use std::os::unix::fs::MetadataExt;
    let Some(mut path) = rec.transcript_path.clone() else {
        return Ok(None);
    };
    if rec.native.agent == AgentKind::Antigravity && !path.exists() {
        path = path.with_file_name("transcript.jsonl");
    }
    // Stat first, both to avoid opening non-files and to avoid reopening
    // fully consumed ended transcripts. A rewrite of the same length still
    // needs the first-line check if the modification time changed.
    let Ok(meta) = std::fs::metadata(&path) else {
        return Ok(None);
    };
    if !meta.is_file()
        || (ended
            && c.path == path.to_string_lossy()
            && c.device == meta.dev()
            && c.inode == meta.ino()
            && c.offset == meta.len()
            && c.first_line_hash.is_some()
            && c.modified == meta.modified().ok())
    {
        return Ok(None);
    }
    let Ok(file) = std::fs::File::open(&path) else {
        return Ok(None);
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Ok(None);
    }
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line)?;
    let hash = (line.last() == Some(&b'\n')).then(|| hex::encode(Sha256::digest(&line)));
    // A writer may be between truncate and regrow. Do not lose the previous
    // identity/baseline while the first line is incomplete.
    if hash.is_none() {
        return Ok(None);
    }
    let different_first = c.first_line_hash.is_some() && c.first_line_hash != hash;
    let changed = c.path != path.to_string_lossy()
        || c.device != meta.dev()
        || c.inode != meta.ino()
        || c.offset > meta.len()
        || different_first;
    let hash_changed = c.first_line_hash != hash;
    let mut replay = c.first_line_hash.is_some() && !different_first;
    if rec.native.agent == AgentKind::Codex {
        if changed && (c.first_count_hash.is_some() || c.offset > 0) {
            let Some(first_count) = first_codex_count(&mut reader)? else {
                // A resumed rollout may exist before its first counter arrives.
                // Keep the previous baseline/identity until we can tell.
                return Ok(None);
            };
            if different_first || c.first_count_hash.as_ref() != Some(&first_count) {
                // A new rollout may begin with the previous cumulative snapshot.
                // Preserve the baseline, but use distinct sample keys, even
                // if its header was copied from the original rollout.
                c.key_prefix = format!("{}:{first_count}:", hash.as_deref().unwrap_or_default());
                c.rollout_baseline = c.cumulative;
                replay = false;
            } else {
                // Replaying the same rollout: reconstruct deltas for the same keys.
                c.cumulative = c.rollout_baseline;
            }
            c.first_count_hash = Some(first_count);
        } else if !changed && c.first_line_hash.is_none() && c.offset > 0 {
            // Upgrade a persisted pre-hash cursor without recounting its samples.
            c.first_count_hash = first_codex_count(&mut reader)?;
        }
    }
    if changed {
        // A fresh rollout continues turn numbering; a copied/replayed rollout
        // starts at its saved baseline so its existing sample keys still agree.
        if replay {
            c.turn = c.rollout_turn_baseline;
        } else {
            c.rollout_turn_baseline = c.turn;
        }
        c.offset = 0;
        c.path = path.to_string_lossy().into_owned();
        c.device = meta.dev();
        c.inode = meta.ino();
    }
    c.first_line_hash = hash;
    let modified = meta.modified().ok();
    let mtime_changed = c.modified != modified;
    c.modified = modified;
    if c.offset == meta.len() && !changed && !hash_changed && !mtime_changed {
        return Ok(None);
    }
    if c.model.is_none() {
        c.model = rec.model.clone();
    }
    reader.seek(SeekFrom::Start(c.offset))?;
    let mut samples = Vec::new();
    let mut billed_console = false;
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 || line.last() != Some(&b'\n') {
            break;
        }
        let offset = c.offset;
        c.offset += n as u64;
        if let Ok(v) = serde_json::from_slice::<Value>(&line) {
            if rec.native.agent == AgentKind::Codex
                && c.first_count_hash.is_none()
                && is_codex_snapshot(&v)
            {
                c.first_count_hash = Some(hex::encode(Sha256::digest(&line)));
            }
            if rec.native.agent == AgentKind::Claude {
                let at = v["timestamp"]
                    .as_str()
                    .and_then(styr_core::budget::parse_rfc3339_utc);
                c.last_line_ms = at.or(c.last_line_ms);
                if let Some(console) = console_billing(&v) {
                    // Route lines have no timestamp of their own.
                    let at_ms = c.last_line_ms.unwrap_or_else(|| epoch_ms(modified));
                    let since_ms = match c.billing {
                        Some(b) if b.console == console => b.since_ms,
                        _ => at_ms,
                    };
                    c.billing = Some(Billing {
                        console,
                        since_ms,
                        at_ms,
                    });
                    billed_console |= console;
                    if v["credential"] == "login" {
                        c.login_seen_ms = c.login_seen_ms.max(Some(at_ms));
                    }
                }
            }
            if let Some(s) = sample(&v, rec.native.agent, &mut c, offset, rec.updated_ms) {
                samples.push(s);
            }
        }
    }
    // Lines written after the sign show how recent it is.
    if billed_console
        && let (Some(b), Some(last)) = (c.billing.as_mut(), c.last_line_ms)
        && b.console
    {
        b.at_ms = b.at_ms.max(last);
    }
    Ok(Some((c, samples)))
}

fn epoch_ms(t: Option<std::time::SystemTime>) -> i64 {
    t.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// Older signs of Console billing (history read at startup) don't notify.
const BILLING_FRESH_MS: i64 = 10 * 60_000;
/// Newest subscription request seen in any session. Without a recent one, billing
/// an API account is taken to be on purpose.
pub(super) const LOGIN_SEEN_KEY: &str = "claude_login_seen_ms";
pub(super) const LOGIN_RECENT_MS: i64 = 30 * 86_400_000;

#[cfg(test)]
fn read_incremental(store: &mut Store, rec: &SessionRecord) -> Result<bool> {
    let c = store.token_cursor(&rec.id)?.unwrap_or_default();
    let Some((c, samples)) = parse_incremental(rec, c, false)? else {
        return Ok(false);
    };
    store.save_token_samples(&rec.id, &c, &samples)?;
    Ok(true)
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub(super) struct Price {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}
pub(super) type Prices = BTreeMap<String, Price>;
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

#[derive(Default)]
pub(super) struct PriceCache {
    source: Option<(std::path::PathBuf, std::time::SystemTime)>,
    prices: Option<Arc<Prices>>,
}

impl PriceCache {
    fn load(&mut self, dir: Option<&std::path::Path>) -> Arc<Prices> {
        let source = dir.and_then(|dir| {
            let path = dir.join("token-prices.toml");
            let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
            Some((path, modified))
        });
        if let Some(prices) = &self.prices
            && self.source == source
        {
            return prices.clone();
        }
        let mut prices: Prices = toml::from_str(DEFAULT_PRICES).expect("valid bundled prices");
        if let Some((path, _)) = &source
            && let Ok(text) = std::fs::read_to_string(path)
        {
            match toml::from_str::<Prices>(&text) {
                Ok(overrides) => prices.extend(overrides),
                Err(e) => tracing::warn!(%e, "invalid token-prices.toml; using defaults"),
            }
        }
        let prices = Arc::new(prices);
        self.source = source;
        self.prices = Some(prices.clone());
        prices
    }
}

impl Daemon {
    pub(super) fn token_prices(&self) -> Arc<Prices> {
        let dir = self.data_dir();
        self.token_prices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .load(dir.as_deref())
    }
}
pub(super) fn cost(prices: &Prices, model: Option<&str>, t: Tokens) -> Option<f64> {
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
pub(super) fn breakdown(
    prices: &Prices,
    rows: Vec<(Option<String>, Tokens)>,
) -> (Option<TokenUsage>, Vec<ModelUsage>) {
    let mut models = vec![];
    let mut usage = TokenUsage::default();
    for (model, tokens) in rows {
        if tokens == Tokens::default() {
            continue;
        }
        let estimated_usd = cost(prices, model.as_deref(), tokens);
        usage.tokens.accumulate(tokens);
        if let Some(usd) = estimated_usd {
            *usage.estimated_usd.get_or_insert(0.) += usd;
        } else {
            usage.has_unpriced_models = true;
        }
        models.push(ModelUsage {
            model,
            usage: TokenUsage {
                tokens,
                estimated_usd,
                has_unpriced_models: estimated_usd.is_none(),
            },
        });
    }
    ((!models.is_empty()).then_some(usage), models)
}
/// At most one parse per session. A concurrent hook or poll may skip a refresh;
/// the next poll catches any further appended data. No blocking workers queue
/// behind a long historical transcript.
struct RefreshGuard<'a> {
    daemon: &'a Daemon,
    id: &'a SessionId,
}

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        self.daemon
            .token_refresh
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(self.id);
    }
}

impl Daemon {
    /// Called only on blocking workers. Serialize cursor updates independently
    /// of the daemon lock, including hook-triggered and timer-triggered reads.
    pub(super) fn refresh_tokens(&self, id: &SessionId) {
        self.refresh_tokens_with(id, parse_incremental);
    }

    pub(super) fn refresh_tokens_with(
        &self,
        id: &SessionId,
        parse: impl FnOnce(&SessionRecord, Cursor, bool) -> Result<Option<(Cursor, Vec<Sample>)>>,
    ) {
        if !self
            .token_refresh
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.clone())
        {
            return;
        }
        let _guard = RefreshGuard { daemon: self, id };
        let mut billing = None;
        let result = (|| -> Result<bool> {
            let (rec, cursor, ended) = {
                let g = self.lock();
                let Some(rec) = g.store.session(id)? else {
                    return Ok(false);
                };
                let cursor = g.store.token_cursor(id)?.unwrap_or_default();
                let ended = g
                    .trackers
                    .get(id)
                    .is_some_and(|t| t.status() == styr_core::SessionStatus::Done);
                (rec, cursor, ended)
            };
            let Some((cursor, samples)) = parse(&rec, cursor, ended)? else {
                return Ok(false);
            };
            let mut g = self.lock();
            // The session can be forgotten or its path changed during parsing.
            let Some(current) = g.store.session(id)? else {
                return Ok(false);
            };
            if current.transcript_path != rec.transcript_path || current.native != rec.native {
                return Ok(false);
            }
            g.store.save_token_samples(id, &cursor, &samples)?;
            billing = cursor.billing;
            if let Some(seen) = cursor.login_seen_ms {
                let known = g.store.meta(LOGIN_SEEN_KEY)?;
                if known
                    .and_then(|v| v.parse().ok())
                    .is_none_or(|k: i64| seen > k)
                {
                    g.store.set_meta(LOGIN_SEEN_KEY, &seen.to_string())?;
                }
            }
            Ok(current.shared && !samples.is_empty())
        })();
        match result {
            Ok(true) => {
                self.notify_session_progress(id);
                self.circles_tokens_read(id);
                if let Some(history) = self.ladder_history(id) {
                    for step in history.steps.iter().filter(|step| step.session != *id) {
                        self.notify_session_progress(&step.session);
                    }
                }
            }
            Err(e) => tracing::warn!(session=%id, %e, "accounting transcript"),
            _ => {}
        }
        if let Some(billing) = billing
            && let Err(e) = self.notify_console_billing(id, billing)
        {
            tracing::warn!(session=%id, %e, "Console billing warning");
        }
        self.assess_long_session(id);
    }

    /// One push for each time a shared Claude session starts billing Claude
    /// Console; going back to the subscription re-arms it. Quiet unless this
    /// daemon has seen a subscription request in the last 30 days.
    fn notify_console_billing(&self, id: &SessionId, billing: Billing) -> Result<()> {
        let key = format!("console_billing.{id}");
        if !billing.console {
            let mut g = self.lock();
            if g.store.meta(&key)?.is_some() {
                g.store.delete_meta(&key)?;
            }
            return Ok(());
        }
        if styr_core::event::now_ms() - billing.at_ms > BILLING_FRESH_MS {
            return Ok(());
        }
        let Some(s) = self.summary(id)?.filter(|s| s.shared) else {
            return Ok(());
        };
        {
            let mut g = self.lock();
            let login = g.store.meta(LOGIN_SEEN_KEY)?;
            if login
                .and_then(|v| v.parse::<i64>().ok())
                .is_none_or(|seen| styr_core::event::now_ms() - seen > LOGIN_RECENT_MS)
            {
                return Ok(());
            }
            let since = billing.since_ms.to_string();
            if g.store.meta(&key)?.as_deref() == Some(since.as_str()) {
                return Ok(());
            }
            g.store.set_meta(&key, &since)?;
        }
        let title = s
            .name
            .or(s.title)
            .or_else(|| {
                let dir = s.cwd.as_ref()?.file_name()?;
                Some(dir.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "A Claude session".into());
        let n = crate::push::Notification {
            title: "Claude is billing your API account".into(),
            body: format!(
                "{title}: usage goes to Claude Console, not your subscription. \
                 Run /login in that session on {}.",
                Self::host_name()
            ),
            session: Some(id.clone()),
            category: Some("BILLING"),
            collapse_id: Some(format!("billing-{id}")),
            request: None,
        };
        if let Some(daemon) = self.weak_self.upgrade()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                daemon.push_to_devices(&n, true).await;
            });
        }
        Ok(())
    }

    pub(crate) fn usage_sessions(&self, days: u32) -> Result<Vec<SessionUsage>> {
        let now = styr_core::event::now_ms();
        let since = if days == 1 {
            now.div_euclid(86_400_000) * 86_400_000
        } else {
            now - 7 * 86_400_000
        };
        let prices = self.token_prices();
        let records = self.lock().store.measured_sessions(since)?;
        let mut rows = vec![];
        for (rec, size, counts) in records {
            let (usage, models) = breakdown(&prices, counts);
            if let Some(usage) = usage {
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

    /// Per-day, per-model and top-session estimates for the app's Usage screen.
    /// Days follow the phone's clock (`tz_offset_minutes` east of UTC).
    pub(crate) fn usage_report_at(&self, now: i64, tz_offset_minutes: i32) -> Result<UsageReport> {
        self.usage_report_scoped(now, tz_offset_minutes, &None)
    }

    /// As `usage_report_at`, with the per-repo rows (paths, remotes, session titles) limited to
    /// the repos `scope` allows (`None`: all, for personal mode and owners).
    pub(crate) fn usage_report_scoped(
        &self,
        now: i64,
        tz_offset_minutes: i32,
        scope: &Option<Vec<std::path::PathBuf>>,
    ) -> Result<UsageReport> {
        const DAY: i64 = 86_400_000;
        const TOP: usize = 10;
        let offset = i64::from(tz_offset_minutes.clamp(-14 * 60, 14 * 60)) * 60_000;
        let today = (now + offset).div_euclid(DAY);
        let first = today - 13;
        let since = first * DAY - offset;
        let prices = self.token_prices();
        let (totals, week, day) = {
            let g = self.lock();
            (
                g.store.daily_token_totals(since, offset)?,
                g.store.measured_sessions((today - 6) * DAY - offset)?,
                g.store.measured_sessions(today * DAY - offset)?,
            )
        };
        let mut per_day: BTreeMap<i64, Vec<(Option<String>, Tokens)>> = BTreeMap::new();
        let mut per_model: BTreeMap<Option<String>, Tokens> = BTreeMap::new();
        for (d, model, tokens) in totals {
            if !(first..=today).contains(&d) {
                continue;
            }
            per_model
                .entry(model.clone())
                .or_default()
                .accumulate(tokens);
            per_day.entry(d).or_default().push((model, tokens));
        }
        let days = (first..=today)
            .map(|d| DayUsage {
                date: civil_date(d),
                usage: breakdown(&prices, per_day.remove(&d).unwrap_or_default())
                    .0
                    .unwrap_or_default(),
            })
            .collect();
        let mut models = breakdown(&prices, per_model.into_iter().collect()).1;
        models.sort_by(|a, b| {
            b.usage
                .estimated_usd
                .unwrap_or(-1.)
                .total_cmp(&a.usage.estimated_usd.unwrap_or(-1.))
        });
        let folders = self.resolve_repos(week.iter().chain(day.iter()));
        let (repos_week, repos_today) = (
            repo_spend(&week, &prices, &folders, scope),
            repo_spend(&day, &prices, &folders, scope),
        );
        let top = |records: Vec<(
            SessionRecord,
            Option<styr_core::size::TaskSize>,
            Vec<(Option<String>, Tokens)>,
        )>| {
            let mut rows = vec![];
            for (rec, _, counts) in records {
                let (usage, models) = breakdown(&prices, counts);
                if let Some(usage) = usage {
                    let model = if models.len() == 1 {
                        models[0].model.clone().or(rec.model.clone())
                    } else {
                        Some("multiple models".into())
                    };
                    rows.push(SessionCost {
                        session: rec.id,
                        agent: rec.native.agent,
                        model,
                        title: rec.title,
                        usage,
                        routing_reason: None,
                    });
                }
            }
            rows.sort_by(|a, b| {
                b.usage
                    .estimated_usd
                    .unwrap_or(-1.)
                    .total_cmp(&a.usage.estimated_usd.unwrap_or(-1.))
            });
            rows.truncate(TOP);
            rows
        };
        let (mut week, mut today_rows) = (top(week), top(day));
        let g = self.lock();
        for row in week.iter_mut().chain(today_rows.iter_mut()) {
            row.routing_reason = g
                .store
                .size_record(&row.session)
                .ok()
                .flatten()
                .and_then(|r| r.choice.routing_reason);
        }
        Ok(UsageReport {
            days,
            models,
            today: today_rows,
            week,
            repos_reported: true,
            repos_today,
            repos_week,
        })
    }

    /// The report for a viewer: per-repo detail only for the repos they may see.
    pub(crate) fn usage_report_for(
        &self,
        tz_offset_minutes: i32,
        person: Option<&crate::policy::Person>,
    ) -> Result<UsageReport> {
        let scope = self.jobs_scope(person)?;
        self.usage_report_scoped(styr_core::event::now_ms(), tz_offset_minutes, &scope)
    }
}

type MeasuredRow = (
    SessionRecord,
    Option<styr_core::size::TaskSize>,
    Vec<(Option<String>, Tokens)>,
);

/// A normalised `origin` URL from a main checkout's `.git/config`, so `git@host:a/b.git`
/// and `https://host/a/b` compare equal. None without a remote (or when `.git` is a file).
pub(crate) fn repo_identity(main: &std::path::Path) -> Option<String> {
    let config = std::fs::read_to_string(main.join(".git").join("config")).ok()?;
    let mut in_origin = false;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            in_origin = line.replace(' ', "").eq_ignore_ascii_case("[remote\"origin\"]");
        } else if in_origin && let Some((key, value)) = line.split_once('=') {
            if key.trim().eq_ignore_ascii_case("url") {
                return normalize_remote(value.trim());
            }
        }
    }
    None
}

fn normalize_remote(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let url = url.split_once("://").map_or(url, |(_, rest)| rest);
    let url = url.split_once('@').map_or(url, |(_, rest)| rest);
    let url = url.replacen(':', "/", 1).to_lowercase();
    // Only `host/owner/repo` with a real host name is an identity. A local path or a
    // host-less `repos/tool.git` may name unrelated repos on two machines.
    let (host, path) = url.split_once('/')?;
    let host = host.split(':').next().unwrap_or(host);
    (host.contains('.') && !host.starts_with('.') && path.contains(|c: char| c.is_alphanumeric()))
        .then_some(url)
}

/// The main checkout a session's folder belongs to: a linked worktree maps to the repo it
/// was made from, so worktrees group under their repo.
pub(crate) fn main_checkout(cwd: &std::path::Path) -> std::path::PathBuf {
    let root = super::learn::repo_root(cwd);
    super::learn::linked_worktree_of(&root).map_or(root, |(main, _)| main)
}

type Folders = BTreeMap<std::path::PathBuf, (std::path::PathBuf, Option<String>)>;

impl Daemon {
    /// Each session folder's main checkout and remote. A folder that still exists is resolved
    /// from Git and remembered; one that is gone (a removed worktree) keeps its remembered
    /// repo, so its spend stays with the repo it was made for.
    fn resolve_repos<'a>(&self, records: impl Iterator<Item = &'a MeasuredRow>) -> Folders {
        const PREFIX: &str = "usage_repo:";
        let mut cwds: std::collections::BTreeSet<std::path::PathBuf> = Default::default();
        for (rec, _, _) in records {
            cwds.extend(rec.cwd.clone().or_else(|| rec.current_cwd.clone()));
        }
        let known: BTreeMap<String, String> = self
            .lock()
            .store
            .meta_with_prefix(PREFIX)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let (mut out, mut learned) = (Folders::new(), vec![]);
        for cwd in cwds {
            let key = format!("{PREFIX}{}", cwd.to_string_lossy());
            let remembered = known
                .get(&key)
                .and_then(|v| serde_json::from_str::<(String, Option<String>)>(v).ok());
            if cwd.exists() {
                let main = main_checkout(&cwd);
                let identity = repo_identity(&main).or(remembered.as_ref().and_then(|r| r.1.clone()));
                let value = (main.to_string_lossy().into_owned(), identity.clone());
                if remembered.as_ref() != Some(&value) {
                    learned.push((key, serde_json::to_string(&value).unwrap_or_default()));
                }
                out.insert(cwd, (main, identity));
            } else if let Some((main, identity)) = remembered {
                out.insert(cwd, (main.into(), identity));
            }
        }
        if !learned.is_empty() {
            let mut g = self.lock();
            for (k, v) in learned {
                let _ = g.store.set_meta(&k, &v);
            }
        }
        out
    }
}

/// Group measured sessions by repo: separate Claude/Codex totals and the costliest sessions.
fn repo_spend(
    records: &[MeasuredRow],
    prices: &Prices,
    folders: &Folders,
    scope: &Option<Vec<std::path::PathBuf>>,
) -> Vec<RepoSpend> {
    const TOP: usize = 5;
    struct Acc {
        spend: RepoSpend,
        counts: [Vec<(Option<String>, Tokens)>; 3],
        folders: std::collections::BTreeSet<std::path::PathBuf>,
    }
    let mut repos: BTreeMap<String, Acc> = BTreeMap::new();
    for (rec, _, counts) in records {
        let (usage, models) = breakdown(prices, counts.clone());
        let Some(usage) = usage else { continue };
        let (key, name, folder) = match rec.cwd.as_ref().or(rec.current_cwd.as_ref()) {
            Some(cwd) => {
                let main = folders
                    .get(cwd)
                    .map_or_else(|| cwd.clone(), |f| f.0.clone());
                if !super::jobs::in_scope(scope, &main.to_string_lossy()) {
                    continue;
                }
                (
                    main.to_string_lossy().into_owned(),
                    super::learn::repo_name(&main.to_string_lossy()),
                    Some(cwd.canonicalize().unwrap_or_else(|_| cwd.clone())),
                )
            }
            // Folderless sessions belong to no repo a person could be scoped to.
            None if scope.is_some() => continue,
            None => (String::new(), "No folder".to_owned(), None),
        };
        let acc = repos.entry(key.clone()).or_insert_with(|| Acc {
            spend: RepoSpend {
                name,
                path: key.clone(),
                identity: rec
                    .cwd
                    .as_ref()
                    .or(rec.current_cwd.as_ref())
                    .and_then(|c| folders.get(c))
                    .and_then(|f| f.1.clone()),
                ..Default::default()
            },
            counts: Default::default(),
            folders: Default::default(),
        });
        acc.folders.extend(folder);
        let slot = match rec.native.agent {
            AgentKind::Claude => 0,
            AgentKind::Codex => 1,
            _ => 2,
        };
        acc.counts[slot].extend(counts.iter().cloned());
        let model = if models.len() == 1 {
            models[0].model.clone().or(rec.model.clone())
        } else {
            Some("multiple models".into())
        };
        acc.spend.sessions.push(SessionCost {
            session: rec.id.clone(),
            agent: rec.native.agent,
            model,
            title: rec.title.clone(),
            usage,
            routing_reason: None,
        });
    }
    let dollars = |u: &TokenUsage| u.estimated_usd.unwrap_or(-1.);
    let mut out: Vec<RepoSpend> = repos
        .into_values()
        .map(|mut a| {
            let [claude, codex, other] = a.counts.map(|c| breakdown(prices, c).0.unwrap_or_default());
            a.spend.claude = claude;
            a.spend.codex = codex;
            a.spend.other = other;
            a.spend.checkouts = a.folders.len() as u32;
            a.spend
                .sessions
                .sort_by(|x, y| dollars(&y.usage).total_cmp(&dollars(&x.usage)));
            a.spend.sessions.truncate(TOP);
            a.spend
        })
        .collect();
    let total = |r: &RepoSpend| {
        [&r.claude, &r.codex, &r.other]
            .iter()
            .map(|u| u.estimated_usd.unwrap_or(0.))
            .sum::<f64>()
    };
    out.sort_by(|a, b| total(b).total_cmp(&total(a)).then(a.name.cmp(&b.name)));
    out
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

    fn session(store: &mut Store, agent: AgentKind, path: &std::path::Path) -> SessionRecord {
        let mut update = SessionUpdate::for_native(NativeSessionRef::new(agent, "fixture"));
        update.transcript_path = Some(path.to_owned());
        store.upsert_session(&update, 1).unwrap().0
    }

    /// A daemon with one phone whose pushes go to a fake relay.
    async fn phone(
        dir: &std::path::Path,
    ) -> (Arc<Daemon>, tokio::sync::mpsc::UnboundedReceiver<Value>) {
        use axum::{Json, Router, routing::post};
        use serde_json::json;
        let (tx, pushes) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new()
            .route(
                "/v1/register",
                post(|| async { Json(json!({"install_id": "i", "secret": "s"})) }),
            )
            .route(
                "/v1/push",
                post(move |Json(v): Json<Value>| {
                    tx.send(v).unwrap();
                    async { Json(json!({"result": "sent"})) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        crate::push::register_relay(dir, &url).await.unwrap();
        let store = Store::open_in_memory().unwrap();
        let daemon = Daemon::open(store, vec![]).unwrap();
        daemon.reload_push(Some(dir)).unwrap();
        daemon
            .lock()
            .store
            .insert_device("d", "Phone", b"h", 1)
            .unwrap();
        daemon
            .set_push_token(
                "d",
                "phone",
                "production",
                styr_core::phone::PushPlatform::Apns,
            )
            .unwrap();
        (daemon, pushes)
    }

    fn shared(daemon: &Daemon, agent: AgentKind, path: &std::path::Path) -> SessionId {
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let native = NativeSessionRef::new(agent, name);
        let id = daemon.set_sharing(&native, true).unwrap();
        let mut update = SessionUpdate::for_native(native);
        update.transcript_path = Some(path.to_owned());
        daemon.lock().store.upsert_session(&update, 1).unwrap();
        id
    }

    fn append(path: &std::path::Path, lines: &[String]) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }

    fn stamped(ms_ago: i64) -> String {
        let ms = styr_core::event::now_ms() - ms_ago;
        let secs = ms.div_euclid(1000);
        let day = secs.div_euclid(86_400);
        let s = secs.rem_euclid(86_400);
        format!(
            r#"{{"type":"user","timestamp":"{}T{:02}:{:02}:{:02}Z","message":{{"content":"go"}}}}"#,
            civil_date(day),
            s / 3600,
            s / 60 % 60,
            s % 60
        )
    }

    fn route(credential: &str) -> String {
        format!(
            r#"{{"type":"api-request-route","provider":"anthropic","credential":"{credential}","sessionId":"s"}}"#
        )
    }

    const SIGNED_IN: &str = r#"{"type":"system","subtype":"informational","content":"Signed in with ant auth login · usage billed to “Example Org” (Claude Console) · /login to use a Claude subscription"}"#;

    async fn next_push(pushes: &mut tokio::sync::mpsc::UnboundedReceiver<Value>) -> Value {
        tokio::time::timeout(std::time::Duration::from_secs(5), pushes.recv())
            .await
            .expect("a push")
            .unwrap()
    }

    async fn no_push(pushes: &mut tokio::sync::mpsc::UnboundedReceiver<Value>) {
        let wait = std::time::Duration::from_millis(300);
        assert!(tokio::time::timeout(wait, pushes.recv()).await.is_err());
    }

    #[tokio::test]
    async fn console_billing_pushes_once_per_switch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let (d, mut pushes) = phone(dir.path()).await;
        let id = shared(&d, AgentKind::Claude, &path);

        append(&path, &[stamped(0), route("login")]);
        d.refresh_tokens(&id);
        no_push(&mut pushes).await;

        append(&path, &[stamped(0), route("token")]);
        d.refresh_tokens(&id);
        let push = next_push(&mut pushes).await;
        assert_eq!(push["category"], "BILLING");
        assert_eq!(push["title"], "Claude is billing your API account");
        assert!(push["body"].as_str().unwrap().contains("Run /login"));

        append(&path, &[stamped(0), route("token"), SIGNED_IN.into()]);
        d.refresh_tokens(&id);
        no_push(&mut pushes).await;

        let key = format!("console_billing.{id}");
        append(&path, &[stamped(0), route("login")]);
        d.refresh_tokens(&id);
        assert!(d.lock().store.meta(&key).unwrap().is_none());

        // The system line alone is enough.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        append(&path, &[stamped(0), SIGNED_IN.into()]);
        d.refresh_tokens(&id);
        assert_eq!(next_push(&mut pushes).await["category"], "BILLING");

        // Back and forth within one read is a new switch too.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        append(&path, &[route("login"), stamped(0), route("api_key")]);
        d.refresh_tokens(&id);
        assert_eq!(next_push(&mut pushes).await["category"], "BILLING");
        no_push(&mut pushes).await;
    }

    #[tokio::test]
    async fn console_billing_needs_a_recent_subscription_login() {
        let dir = tempfile::tempdir().unwrap();
        let (d, mut pushes) = phone(dir.path()).await;
        let path = dir.path().join("api.jsonl");
        let api = shared(&d, AgentKind::Claude, &path);
        append(&path, &[stamped(0), route("token"), SIGNED_IN.into()]);
        d.refresh_tokens(&api);
        no_push(&mut pushes).await;

        // A login older than 30 days doesn't count.
        let old = dir.path().join("old.jsonl");
        let id = shared(&d, AgentKind::Claude, &old);
        append(&old, &[stamped(31 * 86_400_000), route("login")]);
        d.refresh_tokens(&id);
        append(&path, &[stamped(0), route("token")]);
        d.refresh_tokens(&api);
        no_push(&mut pushes).await;

        let sub = dir.path().join("sub.jsonl");
        let id = shared(&d, AgentKind::Claude, &sub);
        append(&sub, &[stamped(0), route("login")]);
        d.refresh_tokens(&id);
        append(&path, &[stamped(0), route("token")]);
        d.refresh_tokens(&api);
        assert_eq!(next_push(&mut pushes).await["category"], "BILLING");
        no_push(&mut pushes).await;
    }

    #[tokio::test]
    async fn console_billing_history_and_other_agents_stay_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let (d, mut pushes) = phone(dir.path()).await;
        let id = shared(&d, AgentKind::Claude, &path);
        d.lock()
            .store
            .set_meta(LOGIN_SEEN_KEY, &styr_core::event::now_ms().to_string())
            .unwrap();
        append(
            &path,
            &[stamped(3_600_000), route("token"), SIGNED_IN.into()],
        );
        d.refresh_tokens(&id);
        no_push(&mut pushes).await;
        // Still billing when the session goes on: now it's news.
        append(&path, &[stamped(0), route("token")]);
        d.refresh_tokens(&id);
        next_push(&mut pushes).await;

        for agent in [AgentKind::Codex, AgentKind::Antigravity] {
            let path = dir.path().join(format!("{agent:?}.jsonl"));
            let id = shared(&d, agent, &path);
            append(&path, &[stamped(0), route("token"), SIGNED_IN.into()]);
            d.refresh_tokens(&id);
        }
        no_push(&mut pushes).await;
    }

    #[test]
    fn parsing_does_not_hold_daemon_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let mut store = Store::open_in_memory().unwrap();
        let rec = session(&mut store, AgentKind::Claude, &path);
        let daemon = Daemon::open(store, vec![]).unwrap();
        let d = daemon.clone();
        let id = rec.id.clone();
        let (entered, waiting) = std::sync::mpsc::channel();
        let (resume, release) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            d.refresh_tokens_with(&id, |_, _, _| {
                entered.send(()).unwrap();
                release.recv().unwrap();
                Ok(None)
            });
        });
        waiting
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let daemon_lock_available = daemon.inner.try_lock().is_ok();
        resume.send(()).unwrap();
        worker.join().unwrap();
        assert!(daemon_lock_available);
    }

    #[test]
    fn preserves_samples_on_inode_path_and_first_line_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let mut store = Store::open_in_memory().unwrap();
        let mut rec = session(&mut store, AgentKind::Claude, &path);
        let bytes = include_bytes!("../tests/fixtures/claude-token-usage.jsonl");
        std::fs::write(&path, bytes).unwrap();
        read_incremental(&mut store, &rec).unwrap();
        let original = store.token_totals(&rec.id, i64::MIN).unwrap();

        let copy = dir.path().join("copy.jsonl");
        std::fs::write(&copy, bytes).unwrap();
        rec.transcript_path = Some(copy.clone());
        read_incremental(&mut store, &rec).unwrap();
        assert_eq!(store.token_totals(&rec.id, i64::MIN).unwrap(), original);

        // Same inode, truncated then regrown beyond the old cursor.
        let mut next = br#"{"type":"assistant","message":{"id":"new","model":"claude-sonnet-4-6","usage":{"input_tokens":17}}}"#.to_vec();
        next.push(b'\n');
        next.extend(std::iter::repeat_n(b' ', bytes.len()));
        next.push(b'\n');
        std::fs::write(&copy, next).unwrap();
        read_incremental(&mut store, &rec).unwrap();
        let totals = store.token_totals(&rec.id, i64::MIN).unwrap();
        assert_eq!(
            totals.iter().map(|r| r.1.input).sum::<u64>(),
            original.iter().map(|r| r.1.input).sum::<u64>() + 17
        );
        assert_eq!(store.all_token_totals(i64::MIN).unwrap()[&rec.id], totals);
        let measured = store.measured_sessions(i64::MIN).unwrap();
        assert_eq!(measured.len(), 1);
        assert_eq!(measured[0].0.id, rec.id);
        assert_eq!(measured[0].2, totals);
        assert!(store.measured_sessions(i64::MAX).unwrap().is_empty());
        let cursor = store.token_cursor(&rec.id).unwrap().unwrap();
        assert!(parse_incremental(&rec, cursor, true).unwrap().is_none());
    }

    fn codex_line(input: u64) -> String {
        format!(
            "{}\n",
            serde_json::json!({
                "type": "event_msg",
                "payload": {"type": "token_count", "info": {"total_token_usage": {"input_tokens": input}}}
            })
        )
    }

    #[test]
    fn codex_context_uses_last_request_not_cumulative_billing() {
        let mut c = Cursor::default();
        let line = serde_json::json!({
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {
                "total_token_usage": {"input_tokens": 300000, "cached_input_tokens": 200000},
                "last_token_usage": {"input_tokens": 60000, "cached_input_tokens": 50000}
            }}
        });
        let s = sample(&line, AgentKind::Codex, &mut c, 0, 1).unwrap();
        assert_eq!(s.tokens.input + s.tokens.cache_read, 300_000);
        assert_eq!(c.latest_context.unwrap().tokens, 60_000);
    }

    #[test]
    fn codex_resume_uses_old_baseline_and_small_decreases_are_not_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("first.jsonl");
        let mut store = Store::open_in_memory().unwrap();
        let mut rec = session(&mut store, AgentKind::Codex, &path);
        std::fs::write(&path, format!("{}{}", codex_line(100), codex_line(200))).unwrap();
        read_incremental(&mut store, &rec).unwrap();

        let resumed = dir.path().join("resumed.jsonl");
        rec.transcript_path = Some(resumed.clone());
        std::fs::write(
            &resumed,
            format!(
                "{}{}{}{}",
                codex_line(200),
                codex_line(180),
                codex_line(220),
                codex_line(50)
            ),
        )
        .unwrap();
        read_incremental(&mut store, &rec).unwrap();
        // Repeated 200 adds nothing, small decrease adds nothing, 220 adds
        // only the new 20 tokens, and 50 marks a new counter epoch.
        let expected = 270;
        assert_eq!(
            store.token_totals(&rec.id, i64::MIN).unwrap()[0].1.input,
            expected
        );
        let replacement = dir.path().join("replacement.jsonl");
        std::fs::copy(&resumed, &replacement).unwrap();
        rec.transcript_path = Some(replacement);
        read_incremental(&mut store, &rec).unwrap();
        assert_eq!(
            store.token_totals(&rec.id, i64::MIN).unwrap()[0].1.input,
            expected
        );
    }

    #[test]
    fn codex_resume_with_same_header_waits_for_new_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("first.jsonl");
        let mut store = Store::open_in_memory().unwrap();
        let mut rec = session(&mut store, AgentKind::Codex, &path);
        let header = "{\"type\":\"session_meta\"}\n";
        std::fs::write(
            &path,
            format!("{header}{}{}", codex_line(100), codex_line(200)),
        )
        .unwrap();
        read_incremental(&mut store, &rec).unwrap();

        // Different rollout, identical metadata, initially no token snapshots.
        let next = dir.path().join("next.jsonl");
        rec.transcript_path = Some(next.clone());
        std::fs::write(&next, header).unwrap();
        assert!(!read_incremental(&mut store, &rec).unwrap());
        std::fs::write(
            &next,
            format!("{header}{}{}", codex_line(200), codex_line(230)),
        )
        .unwrap();
        read_incremental(&mut store, &rec).unwrap();
        assert_eq!(
            store.token_totals(&rec.id, i64::MIN).unwrap()[0].1.input,
            230
        );
    }

    #[test]
    fn only_live_or_recent_sessions_are_polled_after_initial_backfill() {
        let mut store = Store::open_in_memory().unwrap();
        let mut rec = session(
            &mut store,
            AgentKind::Codex,
            std::path::Path::new("fixture.jsonl"),
        );
        assert!(should_poll(&rec, true, true, 10));
        assert!(!should_poll(&rec, true, false, 10));
        assert!(should_poll(&rec, false, false, 10));
        rec.updated_ms = 10;
        assert!(should_poll(&rec, true, false, 10));
        rec.transcript_path = None;
        assert!(!should_poll(&rec, false, true, 10));
    }

    #[test]
    fn polling_without_tracker_uses_persisted_lifecycle() {
        use styr_core::event::{EventKind, EventSource};
        let mut store = Store::open_in_memory().unwrap();
        let rec = session(
            &mut store,
            AgentKind::Codex,
            std::path::Path::new("fixture.jsonl"),
        );
        assert!(!poll_session(&store, &rec, None, false, 10));
        assert!(poll_session(&store, &rec, None, false, 1));
        store
            .append(
                &rec.id,
                EventSource::Hook,
                EventKind::SessionEnded { reason: None },
                2,
            )
            .unwrap();
        let rec = store.sessions().unwrap().pop().unwrap();
        assert!(poll_session(&store, &rec, None, true, 10));
        assert!(!poll_session(&store, &rec, None, false, 10));
        assert!(poll_session(&store, &rec, None, false, 2));
        // An existing tracker is authoritative, e.g. a resumed live session.
        assert!(poll_session(
            &store,
            &rec,
            Some(&Default::default()),
            false,
            10
        ));
        store
            .append(
                &rec.id,
                EventSource::Hook,
                EventKind::SessionStarted {
                    agent: rec.native.agent,
                    native: rec.native.clone(),
                    cwd: None,
                    workspace_roots: vec![],
                    model: None,
                    title: None,
                    start: styr_core::event::StartKind::Resume,
                },
                3,
            )
            .unwrap();
        let rec = store.sessions().unwrap().pop().unwrap();
        assert!(poll_session(&store, &rec, None, false, 10));
    }

    #[test]
    fn cache_reloads_on_price_file_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = PriceCache::default();
        let p = cache.load(Some(dir.path()));
        assert!(Arc::ptr_eq(&p, &cache.load(Some(dir.path()))));
        let path = dir.path().join("token-prices.toml");
        let write = |rate: u64| {
            std::fs::write(
                &path,
                format!("[custom]\ninput={rate}.0\noutput=0.0\ncache_read=0.0\ncache_write=0.0\n"),
            )
            .unwrap()
        };
        let tokens = Tokens {
            input: 1_000_000,
            ..Default::default()
        };
        write(1);
        let p = cache.load(Some(dir.path()));
        assert_eq!(cost(&p, Some("custom"), tokens), Some(1.));
        assert!(Arc::ptr_eq(&p, &cache.load(Some(dir.path()))));
        write(2);
        // Explicitly set a different mtime, including on coarse filesystems.
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            cost(&cache.load(Some(dir.path())), Some("custom"), tokens),
            Some(2.)
        );
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            cost(&cache.load(Some(dir.path())), Some("custom"), tokens),
            None
        );
    }

    #[test]
    fn cost_keeps_priced_portion_and_ignores_zero_token_models() {
        let prices: Prices = toml::from_str(DEFAULT_PRICES).unwrap();
        let tokens = Tokens {
            input: 1_000_000,
            ..Default::default()
        };
        let rows = vec![
            (Some("claude-sonnet".into()), tokens),
            (Some("<synthetic>".into()), Tokens::default()),
        ];
        let (usage, models) = breakdown(&prices, rows.clone());
        let usage = usage.unwrap();
        assert_eq!(usage.estimated_usd, Some(3.));
        assert!(!usage.has_unpriced_models);
        assert_eq!(models.len(), 1);
        let mut rows = rows;
        rows.push((None, tokens));
        let (usage, _) = breakdown(&prices, rows);
        let usage = usage.unwrap();
        assert_eq!(usage.estimated_usd, Some(3.));
        assert!(usage.has_unpriced_models);
        assert_eq!(usage.tokens.input, 2_000_000);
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

fn should_poll(rec: &SessionRecord, ended: bool, initial: bool, cutoff: i64) -> bool {
    rec.transcript_path.is_some() && (initial || !ended || rec.updated_ms >= cutoff)
}

fn poll_session(
    store: &crate::store::Store,
    rec: &SessionRecord,
    tracker: Option<&styr_core::status::StatusTracker>,
    initial: bool,
    cutoff: i64,
) -> bool {
    if rec.transcript_path.is_none() {
        return false;
    }
    if initial || rec.updated_ms >= cutoff {
        return true;
    }
    let ended = tracker.map_or_else(
        || match store.last_session_ended(&rec.id) {
            Ok(Some(ended)) => ended,
            // With no lifecycle event or tracker, only recent activity is
            // evidence that this session is still live.
            Ok(None) => true,
            Err(error) => {
                tracing::warn!(session=%rec.id, %error, "reading stored session lifecycle");
                false
            }
        },
        |t| t.status() == styr_core::SessionStatus::Done,
    );
    should_poll(rec, ended, initial, cutoff)
}

/// Refresh only known transcript paths, including ended sessions whose final
/// counters may have arrived after the stop hook. SQLite cursors survive restarts.
pub(crate) async fn run(
    daemon: std::sync::Arc<Daemon>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut initial = true;
    loop {
        let d = daemon.clone();
        let stopped = stop.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let ids = {
                let g = d.lock();
                let cutoff = styr_core::event::now_ms() - 5 * 60_000;
                g.store
                    .sessions()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|r| poll_session(&g.store, r, g.trackers.get(&r.id), initial, cutoff))
                    .map(|r| r.id)
                    .collect::<Vec<_>>()
            };
            for id in ids {
                if *stopped.borrow() {
                    break;
                }
                d.refresh_tokens(&id);
            }
        })
        .await;
        initial = false;
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => {}
        }
    }
}

/// `YYYY-MM-DD` for a day count since 1970-01-01 (proleptic Gregorian).
fn civil_date(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod report_tests {
    use super::*;
    use crate::store::Store;
    use styr_core::ids::NativeSessionRef;
    use styr_core::ipc::SessionUpdate;

    #[test]
    fn civil_dates() {
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(11_016), "2000-02-29");
        assert_eq!(civil_date(20_798), "2026-12-11");
    }

    #[test]
    fn report_groups_by_local_day_model_and_session() {
        const DAY: i64 = 86_400_000;
        let now = 20_798 * DAY + 12 * 3_600_000; // 2026-12-11 12:00 UTC
        let mut store = Store::open_in_memory().unwrap();
        let mut ids = vec![];
        for name in ["cheap", "dear"] {
            let update = SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, name));
            ids.push(store.upsert_session(&update, 1).unwrap().0.id);
        }
        let sample = |key: &str, model: &str, at: i64, input: u64| Sample {
            key: key.into(),
            turn: 1,
            model: Some(model.into()),
            at,
            tokens: Tokens {
                input,
                ..Default::default()
            },
        };
        store
            .save_token_samples(
                &ids[0],
                &Cursor::default(),
                &[sample("a", "claude-sonnet", now, 1_000_000)],
            )
            .unwrap();
        store
            .save_token_samples(
                &ids[1],
                &Cursor::default(),
                &[
                    sample("a", "claude-opus", now - 3 * DAY, 1_000_000),
                    sample("b", "claude-opus", now, 2_000_000),
                    sample("old", "claude-opus", now - 20 * DAY, 9_000_000),
                ],
            )
            .unwrap();
        let mut routed = styr_core::size::SizeChoice::explicit(AgentKind::Claude, None, None);
        routed.routing_reason = Some("design work".into());
        store
            .save_size_record(&crate::store::size_store::SizeRecord {
                session: ids[1].clone(),
                agent: AgentKind::Claude,
                choice: routed,
                reported_model: None,
                repo: "/r".into(),
                started_ms: 1,
                asker: None,
                resized_up: false,
            })
            .unwrap();
        let d = Daemon::open(store, vec![]).unwrap();
        let r = d.usage_report_at(now, 0).unwrap();
        assert_eq!(r.days.len(), 14);
        assert_eq!(r.days[13].date, "2026-12-11");
        assert_eq!(r.days[0].date, "2026-11-28");
        assert_eq!(r.days[13].usage.tokens.input, 3_000_000);
        assert_eq!(r.days[10].usage.tokens.input, 1_000_000);
        assert_eq!(r.days[12].usage.tokens.input, 0);
        // The 20-day-old sample is outside the window.
        assert_eq!(
            r.models.iter().map(|m| m.usage.tokens.input).sum::<u64>(),
            4_000_000
        );
        // Today: both sessions; the week also has nothing older than 6 days.
        assert_eq!(r.today.len(), 2);
        assert_eq!(r.week.len(), 2);
        let dear = r.week.iter().find(|s| s.session == ids[1]).unwrap();
        assert_eq!(dear.usage.tokens.input, 3_000_000);
        assert_eq!(dear.routing_reason.as_deref(), Some("design work"));
        assert!(
            r.week
                .iter()
                .find(|s| s.session == ids[0])
                .unwrap()
                .routing_reason
                .is_none()
        );
        // A phone two hours ahead is already on the next day.
        let ahead = d.usage_report_at(now + 11 * 3_600_000, 120).unwrap();
        assert_eq!(ahead.days[13].date, "2026-12-12");
        assert_eq!(ahead.days[12].usage.tokens.input, 3_000_000);
    }

    #[test]
    fn remote_urls_normalise_and_local_paths_are_not_identities() {
        assert_eq!(
            normalize_remote("git@github.com:Acme/Tool.git").as_deref(),
            Some("github.com/acme/tool")
        );
        assert_eq!(
            normalize_remote("https://user@github.com/acme/tool/").as_deref(),
            Some("github.com/acme/tool")
        );
        assert_eq!(normalize_remote("/Users/me/tool"), None);
        // No host name: two machines can use that relative path for unrelated repos.
        assert_eq!(normalize_remote("repos/tool.git"), None);
        assert_eq!(normalize_remote("server:repos/tool.git"), None);
        assert_eq!(normalize_remote("../tool.git"), None);
    }

    #[test]
    fn repos_group_worktrees_and_split_providers() {
        let git = |dir: &std::path::Path, args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=T", "-c", "user.email=t@example.test"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let main = base.join("tool");
        let other = base.join("plain");
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        git(&main, &["init", "-q"]);
        git(&main, &["remote", "add", "origin", "git@github.com:Acme/Tool.git"]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "x"]);
        let linked = base.join("tool-wt");
        git(&main, &["worktree", "add", "-q", linked.to_str().unwrap(), "-b", "wt"]);
        git(&other, &["init", "-q"]);

        const DAY: i64 = 86_400_000;
        let now = 20_798 * DAY + 12 * 3_600_000;
        let mut store = Store::open_in_memory().unwrap();
        let mut add = |agent, name: &str, cwd: Option<&std::path::Path>, input: u64| {
            let mut update = SessionUpdate::for_native(NativeSessionRef::new(agent, name));
            update.cwd = cwd.map(Into::into);
            update.title = Some(name.into());
            let id = store.upsert_session(&update, 1).unwrap().0.id;
            store
                .save_token_samples(
                    &id,
                    &Cursor::default(),
                    &[Sample {
                        key: "a".into(),
                        turn: 1,
                        model: Some("claude-sonnet".into()),
                        at: now,
                        tokens: Tokens { input, ..Default::default() },
                    }],
                )
                .unwrap();
        };
        add(AgentKind::Claude, "main-claude", Some(&main), 1_000_000);
        add(AgentKind::Claude, "wt-claude", Some(&linked), 3_000_000);
        add(AgentKind::Codex, "wt-codex", Some(&linked), 2_000_000);
        add(AgentKind::Claude, "plain", Some(&other), 500_000);
        add(AgentKind::Claude, "nowhere", None, 100_000);
        let d = Daemon::open(store, vec![]).unwrap();
        let r = d.usage_report_at(now, 0).unwrap();
        assert_eq!(r.repos_today.len(), 3);
        let tool = &r.repos_today[0];
        assert_eq!(tool.name, "tool");
        assert_eq!(tool.path, main.to_string_lossy());
        assert_eq!(tool.identity.as_deref(), Some("github.com/acme/tool"));
        assert_eq!(tool.checkouts, 2);
        assert_eq!(tool.claude.tokens.input, 4_000_000);
        assert_eq!(tool.codex.tokens.input, 2_000_000);
        assert_eq!(tool.other.tokens.input, 0);
        assert_eq!(tool.sessions[0].title.as_deref(), Some("wt-claude"));
        assert_eq!(tool.sessions.len(), 3);
        // No remote: never combined across Macs.
        assert_eq!(r.repos_today[1].name, "plain");
        assert_eq!(r.repos_today[1].identity, None);
        assert_eq!(r.repos_today[2].name, "No folder");
        assert_eq!(r.repos_week.len(), 3);
        assert!(r.repos_reported);

        // A viewer scoped to one repo sees neither the other repos' paths nor session titles.
        let scoped = d
            .usage_report_scoped(now, 0, &Some(vec![main.clone()]))
            .unwrap();
        assert_eq!(scoped.repos_today.len(), 1);
        assert_eq!(scoped.repos_week.len(), 1);
        assert_eq!(scoped.repos_today[0].name, "tool");
        let json = serde_json::to_string(&scoped.repos_today).unwrap();
        assert!(!json.contains("plain") && !json.contains("nowhere"));
        let nothing = d.usage_report_scoped(now, 0, &Some(vec![])).unwrap();
        assert!(nothing.repos_today.is_empty() && nothing.repos_week.is_empty());

        // Removing the worktree later must not split its spend off into a row of its own.
        git(&main, &["worktree", "remove", "--force", linked.to_str().unwrap()]);
        assert!(!linked.exists());
        let after = d.usage_report_at(now, 0).unwrap();
        assert_eq!(after.repos_today.len(), 3);
        assert_eq!(after.repos_today[0].name, "tool");
        assert_eq!(after.repos_today[0].claude.tokens.input, 4_000_000);
        assert_eq!(after.repos_today[0].identity.as_deref(), Some("github.com/acme/tool"));
        assert!(after.repos_today.iter().all(|r| r.path != linked.to_string_lossy()));
    }

}
